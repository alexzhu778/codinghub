//! 1:1 port of `server/claude-store.test.ts` (Part 1: Darwin start, process detection,
//! PID records, `claude attach`, `claudeProjectDir`, `claudeProjectDirName`, `claudeResumeArgv`).

mod common;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use common::MockRuntime;
use ovis_claude_store::{
    AttachSession, ClaudeAttach, ClaudeStore, PaneProcess, ProcessCandidate, claude_attach_args,
    claude_project_dir, claude_project_dir_name, claude_resume_argv, proc_start_time,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const SESSION: &str = "0b8e6f0e-8d3f-4c1a-9a53-6c2b7a1d9e42";
const JOB: &str = "dc5643bd";
const CREATED: &str = "2020-01-01T00:00:00.000Z";
const STARTED: i64 = 1_578_614_400_000; // 2020-01-10T00:00:00.000Z

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn write_pid_record(home: &Path, pid: i64, proc_start: &str, patch: Value) {
    let dir = home.join(".claude").join("sessions");
    fs::create_dir_all(&dir).unwrap();
    let mut obj = json!({
        "pid": pid,
        "sessionId": SESSION,
        "procStart": proc_start,
        "kind": "interactive",
    });
    if let (Some(base), Some(extra)) = (obj.as_object_mut(), patch.as_object()) {
        for (k, v) in extra {
            base.insert(k.clone(), v.clone());
        }
    }
    fs::write(dir.join(format!("{pid}.json")), obj.to_string()).unwrap();
}

fn write_job_raw(dir: &Path, id: &str, raw: &str) {
    let job_dir = dir.join("jobs").join(id);
    fs::create_dir_all(&job_dir).unwrap();
    fs::write(job_dir.join("state.json"), raw).unwrap();
}

fn write_job(dir: &Path, id: &str, patch: Value) {
    let mut obj = json!({
        "state": "working",
        "detail": "",
        "template": "bg",
        "intent": format!("task of {id}"),
        "sessionId": format!("{id}-6228-4376-a66c-ad9820b26f37"),
        "cwd": "/work",
        "createdAt": CREATED,
        "updatedAt": CREATED,
    });
    if let (Some(base), Some(extra)) = (obj.as_object_mut(), patch.as_object()) {
        for (k, v) in extra {
            if v.is_string() && v.as_str() == Some("__REMOVE__") {
                base.remove(k);
            } else {
                base.insert(k.clone(), v.clone());
            }
        }
    }
    write_job_raw(dir, id, &obj.to_string());
}

// --- macOS kernel process start ---

/// Original: "keeps microseconds from the leading 64-bit Darwin timeval, not its padding"
#[test]
fn darwin_proc_start_time_keeps_microseconds_not_padding() {
    let mut answer = [0xffu8; 32];
    answer[8..16].copy_from_slice(&1_792_929_600i64.to_le_bytes());
    answer[16..20].copy_from_slice(&1i32.to_le_bytes());
    assert_eq!(proc_start_time(&answer[8..24]), Some(1_792_929_600_000_001));
    answer[16..20].copy_from_slice(&2i32.to_le_bytes());
    assert_eq!(proc_start_time(&answer[8..24]), Some(1_792_929_600_000_002));
    assert_eq!(proc_start_time(&answer[8..23]), None);
    for micros in [-1i32, 1_000_000] {
        answer[16..20].copy_from_slice(&micros.to_le_bytes());
        assert_eq!(proc_start_time(&answer[8..24]), None);
    }
    answer[16..20].copy_from_slice(&0i32.to_le_bytes());
    answer[8..16].copy_from_slice(&0i64.to_le_bytes());
    assert_eq!(proc_start_time(&answer[8..24]), None);
}

/// Original: "reads a stable birth time for the live process from kern.proc.pid"
#[test]
fn darwin_proc_start_time_stable_birth_time_validation() {
    let mut buf = [0u8; 16];
    buf[0..8].copy_from_slice(&1_700_000_000i64.to_le_bytes());
    buf[8..12].copy_from_slice(&123_456i32.to_le_bytes());
    let started = proc_start_time(&buf);
    assert_eq!(started, Some(1_700_000_000_123_456));
    assert_eq!(proc_start_time(&buf), started);
    assert_eq!(proc_start_time(&[]), None);
}

// --- isClaudeProcess ---

/// Original: "knows the native build, whose process is titled Claude"
#[test]
fn is_claude_process_knows_native_build_titled_claude() {
    assert!(ovis_claude_store::is_claude_process(&ProcessCandidate {
        name: Some("2.1.302".into()),
        argv0: Some("Claude".into()),
        argv: Some(svec(&["Claude"])),
    }));
    assert!(!ovis_claude_store::is_claude_process(&ProcessCandidate {
        name: Some("Claude Helper".into()),
        argv0: None,
        argv: Some(svec(&[
            "/Applications/Claude.app/Contents/MacOS/Claude Helper"
        ])),
    }));
    assert!(!ovis_claude_store::is_claude_process(&ProcessCandidate {
        name: Some("2.1.302".into()),
        argv0: Some("Claude".into()),
        argv: Some(svec(&["Other"])),
    }));
    assert!(!ovis_claude_store::is_claude_process(&ProcessCandidate {
        name: Some("2.1.302".into()),
        argv0: Some("Other".into()),
        argv: Some(svec(&["Claude"])),
    }));
    assert!(ovis_claude_store::is_claude_process(&ProcessCandidate {
        name: Some("2.1.306".into()),
        argv0: Some("claude".into()),
        argv: Some(svec(&["claude"])),
    }));
}

/// Original: "knows the native build typed as Claude on a case-insensitive Mac disk"
#[test]
fn is_claude_process_knows_native_build_typed_as_claude_on_apfs() {
    assert!(ovis_claude_store::is_claude_process(&ProcessCandidate {
        name: Some("2.1.999".into()),
        argv0: Some("Claude".into()),
        argv: Some(svec(&["Claude", "42"])),
    }));
}

// --- claudeProcessSession ---

/// Original: "reads an exact live PID's session without a cwd guess"
#[test]
fn claude_process_session_reads_exact_live_pid() {
    let tmp = TempDir::new().unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_stat(1234, "987654");
    write_pid_record(tmp.path(), 1234, "987654", json!({}));
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store
            .claude_process_session(tmp.path().to_str().unwrap(), 1234, None)
            .unwrap()
            .as_deref(),
        Some(SESSION)
    );
}

/// Original: "reads the session a pane's one Claude process records, which /clear rewrites (#540)"
#[test]
fn claude_foreground_session_rewritten_by_clear_540() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().to_str().unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_stat(1234, "987654");
    rt.set_proc_environ(1234, &format!("HOME={home}\0"));
    write_pid_record(tmp.path(), 1234, "987654", json!({}));
    let store = ClaudeStore::new(rt);
    let claude = PaneProcess {
        pid: 1234,
        name: Some("claude".into()),
        ..Default::default()
    };
    assert_eq!(
        store
            .claude_foreground_session(std::slice::from_ref(&claude), Some(home))
            .as_deref(),
        Some(SESSION)
    );
    let cleared = "1c9e7f0e-8d3f-4c1a-9a53-6c2b7a1d9e43";
    write_pid_record(tmp.path(), 1234, "987654", json!({ "sessionId": cleared }));
    assert_eq!(
        store
            .claude_foreground_session(std::slice::from_ref(&claude), Some(home))
            .as_deref(),
        Some(cleared)
    );
    assert_eq!(store.claude_foreground_session(&[], Some(home)), None);
    let mut second = claude.clone();
    second.pid = 1235;
    assert_eq!(
        store.claude_foreground_session(&[claude.clone(), second], Some(home)),
        None
    );
    let mut bash = claude;
    bash.name = Some("bash".into());
    assert_eq!(store.claude_foreground_session(&[bash], Some(home)), None);
}

/// Original: "reads it on a Mac whose locale puts the day first"
#[test]
fn claude_process_session_darwin_c_locale_lstart() {
    let tmp = TempDir::new().unwrap();
    let rt = MockRuntime::new("darwin");
    rt.darwin_starts
        .lock()
        .unwrap()
        .insert(1234, "Fri Oct 9 14:53:14 2026".into());
    write_pid_record(tmp.path(), 1234, "Fri Oct  9 14:53:14 2026", json!({}));
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store
            .claude_process_session(tmp.path().to_str().unwrap(), 1234, None)
            .unwrap()
            .as_deref(),
        Some(SESSION)
    );
}

fn assert_rejects_pid_patch(patch: Value) {
    let tmp = TempDir::new().unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_stat(1234, "987654");
    write_pid_record(tmp.path(), 1234, "987654", patch);
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store
            .claude_process_session(tmp.path().to_str().unwrap(), 1234, None)
            .unwrap(),
        None
    );
}

/// Original: "rejects another PID"
#[test]
fn claude_process_session_rejects_another_pid() {
    assert_rejects_pid_patch(json!({ "pid": 1235 }));
}

/// Original: "rejects a reused PID"
#[test]
fn claude_process_session_rejects_reused_pid() {
    assert_rejects_pid_patch(json!({ "procStart": "1" }));
}

/// Original: "rejects an older record without start ticks"
#[test]
fn claude_process_session_rejects_older_record_without_start_ticks() {
    assert_rejects_pid_patch(json!({ "procStart": null }));
}

/// Original: "rejects a noninteractive SDK session"
#[test]
fn claude_process_session_rejects_noninteractive_sdk_session() {
    assert_rejects_pid_patch(json!({ "kind": "sdk" }));
}

/// Original: "rejects a path in place of a UUID"
#[test]
fn claude_process_session_rejects_path_in_place_of_uuid() {
    assert_rejects_pid_patch(json!({ "sessionId": "../../other" }));
}

/// Original: "rejects a missing session ID"
#[test]
fn claude_process_session_rejects_missing_session_id() {
    assert_rejects_pid_patch(json!({ "sessionId": null }));
}

/// Original: "returns no identity for absent, torn or oversized records"
#[test]
fn claude_process_session_absent_torn_oversized() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().to_str().unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_stat(1234, "987654");
    write_pid_record(tmp.path(), 1234, "987654", json!({}));
    let path = tmp
        .path()
        .join(".claude")
        .join("sessions")
        .join("1234.json");
    let store = ClaudeStore::new(rt);
    fs::remove_file(&path).unwrap();
    assert_eq!(
        store.claude_process_session(home, 1234, None).unwrap(),
        None
    );
    fs::write(&path, "{").unwrap();
    assert_eq!(
        store.claude_process_session(home, 1234, None).unwrap(),
        None
    );
    let oversized = json!({ "padding": "x".repeat(16 * 1024) }).to_string();
    fs::write(&path, oversized).unwrap();
    assert_eq!(
        store.claude_process_session(home, 1234, None).unwrap(),
        None
    );
    assert_eq!(store.claude_process_session(home, -1, None).unwrap(), None);
}

/// Original: "does not wait on a FIFO or follow a link in the record's place"
#[test]
fn claude_process_session_no_fifo_or_symlink() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().to_str().unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_stat(1234, "987654");
    write_pid_record(tmp.path(), 1234, "987654", json!({}));
    let path = tmp
        .path()
        .join(".claude")
        .join("sessions")
        .join("1234.json");
    let target = tmp.path().join("elsewhere.json");
    fs::rename(&path, &target).unwrap();
    symlink(&target, &path).unwrap();
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store.claude_process_session(home, 1234, None).unwrap(),
        None
    );

    fs::remove_file(&path).unwrap();
    fs::write(&path, "{}").unwrap();
    store.runtime().set_fifo_path(path.to_str().unwrap(), true);
    assert_eq!(
        store.claude_process_session(home, 1234, None).unwrap(),
        None
    );
}

// --- a claude attach pane's job (#1645) ---

/// Original: "reads `attach` as Claude does: its first operand, and behind root options only with a whole id"
#[test]
fn claude_attach_args_parses_as_claude_does_1645() {
    let first = |r: &str, by_name: bool| {
        Some(ClaudeAttach {
            r#ref: r.to_string(),
            behind_options: false,
            by_name,
        })
    };
    let behind = Some(ClaudeAttach {
        r#ref: JOB.to_string(),
        behind_options: true,
        by_name: false,
    });
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "attach", JOB]))),
        first(JOB, true)
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["/home/me/.local/bin/claude", "attach", JOB]))),
        first(JOB, true)
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&[
            "node",
            "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
            "attach",
            JOB
        ]))),
        first(JOB, true)
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&[
            r"C:\Program Files\nodejs\node.exe",
            r"C:\npm\cli.js",
            "attach",
            JOB
        ]))),
        first(JOB, true)
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "attach", "dc56"]))),
        first("dc56", true)
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "attach", "release notes"]))),
        first("release notes", true)
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "attach", "release", "notes"]))),
        first("release", false)
    );

    for after in [
        &["--debug"][..],
        &["-d"][..],
        &["--debug=api"][..],
        &["-d2e"][..],
        &["--debug-to-stderr", "--setting-sources", "user,project"][..],
        &["--setting-sources=user"][..],
    ] {
        let mut argv = svec(&["claude", "attach", "release"]);
        argv.extend(svec(after));
        assert_eq!(claude_attach_args(Some(&argv)), first("release", true));
    }

    for after in [
        &["--verbose"][..],
        &["--setting-sources"][..],
        &["-d", "api,hooks"][..],
        &["--debug", "api"][..],
        &["--debug", "api", "notes"][..],
        &["-d", "--verbose"][..],
        &["--model", "opus"][..],
    ] {
        let mut argv = svec(&["claude", "attach", "release"]);
        argv.extend(svec(after));
        assert_eq!(claude_attach_args(Some(&argv)), first("release", false));
    }

    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "--model", "opus", "attach", JOB]))),
        behind
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&[
            "claude",
            "--model=opus",
            "--dangerously-skip-permissions",
            "attach",
            JOB
        ]))),
        behind
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&[
            "claude",
            "--add-dir",
            "a",
            "b",
            "--verbose",
            "attach",
            JOB
        ]))),
        behind
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&[
            "claude",
            "--debug",
            "--verbose",
            "attach",
            JOB
        ]))),
        behind
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&[
            "claude",
            "-r",
            "./resumed.js",
            "attach",
            JOB
        ]))),
        behind
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "--add-dir", "a", "attach", JOB]))),
        None
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "--debug", "attach", JOB]))),
        None
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "-r", "attach", JOB]))),
        None
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&[
            "claude",
            "--append-system-prompt",
            "attach",
            "deadbeef"
        ]))),
        None
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&[
            "claude", "--model", "opus", "attach", "dc56"
        ]))),
        None
    );
    for opt in [
        "-p",
        "--bg",
        "--routine=nightly",
        "-cp",
        "--version",
        "--unknown-option",
    ] {
        assert_eq!(
            claude_attach_args(Some(&svec(&["claude", opt, "attach", JOB]))),
            None
        );
    }
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "--exec", "x", "attach", JOB]))),
        None
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "--", "attach", JOB]))),
        None
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "prompt", "attach", JOB]))),
        None
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "attach", "--help"]))),
        None
    );
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "attach", ""]))),
        None
    );
    assert_eq!(claude_attach_args(Some(&svec(&["claude", "attach"]))), None);
    assert_eq!(
        claude_attach_args(Some(&svec(&["claude", "--resume", SESSION]))),
        None
    );
    assert_eq!(claude_attach_args(Some(&[])), None);
    assert_eq!(claude_attach_args(None), None);
}

fn open_attached(
    store: &ClaudeStore<MockRuntime>,
    dir: &Path,
    pid: i64,
    r: &str,
    by_name: bool,
    started: Option<i64>,
) -> Option<String> {
    let attach = ClaudeAttach {
        r#ref: r.to_string(),
        behind_options: false,
        by_name,
    };
    store
        .claude_attached_job_with(
            dir.to_str().unwrap(),
            pid,
            &attach,
            |p| {
                if p == pid {
                    started
                } else {
                    Some(STARTED + 60_000)
                }
            },
            |_| false,
        )
        .unwrap()
}

/// Original: "opens the one job whose id starts with the argument"
#[test]
fn claude_attached_job_opens_unique_id_prefix() {
    let tmp = TempDir::new().unwrap();
    write_job(tmp.path(), JOB, json!({}));
    write_job(tmp.path(), "dc5fffff", json!({}));
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        open_attached(&store, tmp.path(), 1, "dc56", true, Some(STARTED)).as_deref(),
        Some(JOB)
    );
    assert_eq!(
        open_attached(&store, tmp.path(), 2, "dc5", true, Some(STARTED)),
        None
    );
    assert_eq!(
        open_attached(&store, tmp.path(), 3, "0bad", true, Some(STARTED)),
        None
    );
    assert_eq!(
        open_attached(&store, tmp.path(), 4, "0badc0de", true, Some(STARTED)).as_deref(),
        Some("0badc0de")
    );
    assert_eq!(
        open_attached(
            &store,
            &tmp.path().join("missing"),
            5,
            "dc56",
            true,
            Some(STARTED)
        ),
        None
    );
}

/// Original: "opens the one job a name names, where another's task text counts against it unless that job is over"
#[test]
fn claude_attached_job_opens_by_name_and_respects_job_over() {
    let tmp = TempDir::new().unwrap();
    write_job(tmp.path(), JOB, json!({ "name": "Release notes draft" }));
    write_job(
        tmp.path(),
        "aaaa2222",
        json!({ "name": "Fix login page", "intent": "fix the page" }),
    );
    fs::create_dir_all(tmp.path().join("jobs").join("bbbb3333")).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let mut pid = 100;
    let mut next = |r: &str, by_name: bool| {
        pid += 1;
        open_attached(&store, tmp.path(), pid, r, by_name, Some(STARTED))
    };
    assert_eq!(next("release", true).as_deref(), Some(JOB));
    assert_eq!(next("  Release Notes Draft ", true).as_deref(), Some(JOB));
    assert_eq!(next("login page", true).as_deref(), Some("aaaa2222"));
    assert_eq!(next("the page", true), None);
    assert_eq!(next("release", false), None);
    write_job(tmp.path(), "cccc4444", json!({ "name": "cafe" }));
    assert_eq!(next("cafe", true), None);
    write_job(tmp.path(), "dddd5555", json!({ "name": "Release v2" }));
    assert_eq!(next("release", true), None);
    fs::remove_dir_all(tmp.path().join("jobs").join("dddd5555")).unwrap();

    let cases: &[(Value, Option<&str>)] = &[
        (json!({ "state": "working" }), None),
        (json!({ "state": "done", "tempo": "idle" }), Some(JOB)),
        (json!({ "state": "failed", "tempo": "idle" }), Some(JOB)),
        (json!({ "state": "stopped", "tempo": "active" }), None),
        (
            json!({ "state": "done", "tempo": "idle", "routine": "nightly" }),
            None,
        ),
        (
            json!({ "state": "done", "tempo": "idle", "selfWake": true }),
            None,
        ),
        (
            json!({ "state": "done", "tempo": "idle", "inFlight": { "tasks": 0, "queued": 0, "kinds": ["session_cron"] } }),
            None,
        ),
        (
            json!({ "state": "done", "tempo": "idle", "initialPrompt": " /loop check the release" }),
            None,
        ),
    ];
    for (patch, expected) in cases {
        let mut obj = json!({ "name": "Blog", "intent": "write the release blog" });
        for (k, v) in patch.as_object().unwrap() {
            obj.as_object_mut().unwrap().insert(k.clone(), v.clone());
        }
        write_job(tmp.path(), "eeee6666", obj);
        assert_eq!(next("release", true).as_deref(), *expected);
    }
}

/// Original: "leaves out a job whose state Claude would not load, as Claude does"
#[test]
fn claude_attached_job_skips_invalid_job_schema() {
    let tmp = TempDir::new().unwrap();
    write_job(
        tmp.path(),
        JOB,
        json!({ "name": "Release notes", "intent": 23 }),
    );
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        open_attached(&store, tmp.path(), 1, "release", true, Some(STARTED)),
        None
    );
    write_job(tmp.path(), "aaaa2222", json!({ "name": "Release v2" }));
    assert_eq!(
        open_attached(&store, tmp.path(), 2, "release", true, Some(STARTED)).as_deref(),
        Some("aaaa2222")
    );

    let brokens = [
        json!({ "sessionId": "__REMOVE__" }),
        json!({ "template": "__REMOVE__" }),
        json!({ "createdAt": 1 }),
        json!({ "name": ["release"] }),
        json!({ "detail": null }),
        json!({ "displayIntent": 5 }),
        json!({ "routine": 5 }),
        json!({ "inFlight": { "tasks": 0, "queued": 0 } }),
        json!({ "inFlight": { "tasks": "0", "queued": 0, "kinds": [] } }),
    ];
    for (i, broken) in brokens.into_iter().enumerate() {
        let mut obj = json!({ "name": "Release notes" });
        for (k, v) in broken.as_object().unwrap() {
            obj.as_object_mut().unwrap().insert(k.clone(), v.clone());
        }
        write_job(tmp.path(), JOB, obj);
        assert_eq!(
            open_attached(
                &store,
                tmp.path(),
                10 + i as i64,
                "release",
                true,
                Some(STARTED)
            )
            .as_deref(),
            Some("aaaa2222")
        );
    }
}

/// Original: "leaves out jobs made after the client started, and opens none by part of an id or name when its start is unknown"
#[test]
fn claude_attached_job_filters_jobs_made_after_start() {
    let tmp = TempDir::new().unwrap();
    let later = "2020-01-20T00:00:00.000Z";
    write_job(tmp.path(), JOB, json!({ "name": "Release notes" }));
    write_job(
        tmp.path(),
        "aaaa2222",
        json!({ "name": "Release v2", "createdAt": later }),
    );
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        open_attached(&store, tmp.path(), 1, "release", true, Some(STARTED)).as_deref(),
        Some(JOB)
    );
    write_job(tmp.path(), "dc56ffff", json!({ "createdAt": later }));
    assert_eq!(
        open_attached(&store, tmp.path(), 2, "dc56", true, Some(STARTED)).as_deref(),
        Some(JOB)
    );
    fs::remove_dir_all(tmp.path().join("jobs").join(JOB)).unwrap();
    assert_eq!(
        open_attached(&store, tmp.path(), 3, "release", true, Some(STARTED)),
        None
    );
    assert_eq!(
        open_attached(&store, tmp.path(), 4, "dc56", true, Some(STARTED)),
        None
    );
    write_job(tmp.path(), JOB, json!({ "name": "Release notes" }));
    assert_eq!(
        open_attached(&store, tmp.path(), 5, "release", true, Some(STARTED)).as_deref(),
        Some(JOB)
    );
    assert_eq!(
        open_attached(&store, tmp.path(), 6, "release", true, None),
        None
    );
    assert_eq!(
        open_attached(&store, tmp.path(), 7, "dc5643", true, None),
        None
    );
    assert_eq!(
        open_attached(&store, tmp.path(), 8, JOB, true, None).as_deref(),
        Some(JOB)
    );
    write_job_raw(tmp.path(), "dc56ffff", "{");
    assert_eq!(
        open_attached(&store, tmp.path(), 9, "dc56", true, Some(STARTED)),
        None
    );
}

/// Original: "opens no job by name while a job's state cannot be read"
#[test]
fn claude_attached_job_refuses_name_when_any_state_unreadable() {
    let tmp = TempDir::new().unwrap();
    write_job(tmp.path(), JOB, json!({ "name": "Release notes draft" }));
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        open_attached(&store, tmp.path(), 1, "release", true, Some(STARTED)).as_deref(),
        Some(JOB)
    );
    write_job_raw(tmp.path(), "aaaa2222", "{");
    assert_eq!(
        open_attached(&store, tmp.path(), 2, "release", true, Some(STARTED)),
        None
    );
    write_job_raw(
        tmp.path(),
        "aaaa2222",
        &json!({ "name": "Other", "output": "x".repeat(256 * 1024) }).to_string(),
    );
    assert_eq!(
        open_attached(&store, tmp.path(), 3, "release", true, Some(STARTED)),
        None
    );
    assert_eq!(
        open_attached(&store, tmp.path(), 4, "dc56", true, Some(STARTED)).as_deref(),
        Some(JOB)
    );
}

/// Original: "opens no job by name while another job's state is a link, a folder or a FIFO"
#[test]
fn claude_attached_job_refuses_name_when_other_state_is_link_dir_or_fifo() {
    let tmp = TempDir::new().unwrap();
    write_job(tmp.path(), JOB, json!({ "name": "Release notes draft" }));
    write_job(tmp.path(), "aaaa2222", json!({ "name": "Other" }));
    let other = tmp.path().join("jobs").join("aaaa2222").join("state.json");
    let elsewhere = tmp.path().join("elsewhere.json");
    fs::rename(&other, &elsewhere).unwrap();
    symlink(&elsewhere, &other).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        open_attached(&store, tmp.path(), 1, "release", true, Some(STARTED)),
        None
    );
    fs::remove_file(&other).unwrap();
    fs::create_dir(&other).unwrap();
    assert_eq!(
        open_attached(&store, tmp.path(), 2, "release", true, Some(STARTED)),
        None
    );
    fs::remove_dir(&other).unwrap();
    fs::write(&other, "{}").unwrap();
    store.runtime().set_fifo_path(other.to_str().unwrap(), true);
    assert_eq!(
        open_attached(&store, tmp.path(), 3, "release", true, Some(STARTED)),
        None
    );
}

/// Original: "keeps the job a client opened when jobs are renamed or added later"
#[test]
fn claude_attached_job_caches_per_pid_and_start() {
    let tmp = TempDir::new().unwrap();
    write_job(tmp.path(), JOB, json!({ "name": "Release notes draft" }));
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let client = ClaudeAttach {
        r#ref: "release".into(),
        behind_options: false,
        by_name: true,
    };
    let dir = tmp.path().to_str().unwrap();
    assert_eq!(
        store
            .claude_attached_job_with(dir, 4_242_424, &client, |_| Some(STARTED), |_| true)
            .unwrap()
            .as_deref(),
        Some(JOB)
    );
    write_job(tmp.path(), JOB, json!({ "name": "Changelog" }));
    write_job(tmp.path(), "aaaa2222", json!({ "name": "Release v2" }));
    assert_eq!(
        store
            .claude_attached_job_with(dir, 4_242_424, &client, |_| Some(STARTED), |_| true)
            .unwrap()
            .as_deref(),
        Some(JOB)
    );
    assert_eq!(
        store
            .claude_attached_job_with(dir, 4_242_425, &client, |_| Some(STARTED), |_| true)
            .unwrap()
            .as_deref(),
        Some("aaaa2222")
    );
    assert_eq!(
        store
            .claude_attached_job_with(
                dir,
                4_242_424,
                &client,
                |_| Some(STARTED + 60_000),
                |_| true
            )
            .unwrap()
            .as_deref(),
        Some("aaaa2222")
    );
    store.forget_claude_sessions();
    assert_eq!(
        store
            .claude_attached_job_with(dir, 4_242_424, &client, |_| Some(STARTED), |_| true)
            .unwrap()
            .as_deref(),
        Some("aaaa2222")
    );
}

/// Original: "keeps a live client's job however many other clients come and go"
#[test]
fn claude_attached_job_keeps_live_client_across_300_others() {
    let tmp = TempDir::new().unwrap();
    write_job(tmp.path(), JOB, json!({ "name": "Release notes draft" }));
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let dir = tmp.path().to_str().unwrap();
    let client = ClaudeAttach {
        r#ref: "release".into(),
        behind_options: false,
        by_name: true,
    };
    let live_pid = 999_999i64;
    assert_eq!(
        store
            .claude_attached_job_with(dir, live_pid, &client, |_| Some(STARTED), |p| p == live_pid)
            .unwrap()
            .as_deref(),
        Some(JOB)
    );
    let prefix_client = ClaudeAttach {
        r#ref: "dc56".into(),
        behind_options: false,
        by_name: true,
    };
    for other in 1..=300 {
        assert_eq!(
            store
                .claude_attached_job_with(
                    dir,
                    other,
                    &prefix_client,
                    |p| if p == other || p == live_pid {
                        Some(STARTED)
                    } else {
                        Some(STARTED + 60_000)
                    },
                    |p| p == live_pid,
                )
                .unwrap()
                .as_deref(),
            Some(JOB)
        );
    }
    write_job(tmp.path(), JOB, json!({ "name": "Changelog" }));
    write_job(tmp.path(), "aaaa2222", json!({ "name": "Release v2" }));
    assert_eq!(
        store
            .claude_attached_job_with(dir, live_pid, &client, |_| Some(STARTED), |p| p == live_pid)
            .unwrap()
            .as_deref(),
        Some(JOB)
    );
}

/// Original: "tells a gone client by its pid's start, never by a signal, and keeps one whose start cannot be read now"
#[test]
fn claude_attached_job_prunes_by_start_not_signal_only() {
    let tmp = TempDir::new().unwrap();
    write_job(tmp.path(), JOB, json!({ "name": "Release notes draft" }));
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let dir = tmp.path().to_str().unwrap();
    let client = ClaudeAttach {
        r#ref: "release".into(),
        behind_options: false,
        by_name: true,
    };
    let mut starts: HashMap<i64, Option<i64>> = HashMap::new();
    for other in 1..=256 {
        starts.insert(other, Some(STARTED));
        assert_eq!(
            store
                .claude_attached_job_with(
                    dir,
                    other,
                    &client,
                    |p| *starts.get(&p).unwrap_or(&Some(STARTED)),
                    |_| true
                )
                .unwrap()
                .as_deref(),
            Some(JOB)
        );
    }
    assert_eq!(
        store
            .claude_attached_job_with(
                dir,
                1000,
                &client,
                |p| *starts.get(&p).unwrap_or(&Some(STARTED)),
                |_| true
            )
            .unwrap(),
        None
    );
    for other in 1..=256 {
        starts.insert(other, None);
    }
    assert_eq!(
        store
            .claude_attached_job_with(
                dir,
                1001,
                &client,
                |p| *starts.get(&p).unwrap_or(&Some(STARTED)),
                |_| true
            )
            .unwrap(),
        None
    );
    starts.insert(7, Some(STARTED + 60_000));
    assert_eq!(
        store
            .claude_attached_job_with(
                dir,
                1002,
                &client,
                |p| *starts.get(&p).unwrap_or(&Some(STARTED)),
                |_| true
            )
            .unwrap()
            .as_deref(),
        Some(JOB)
    );
}

/// Original: "keeps the entry another lookup put in place while the remembered jobs were pruned"
#[test]
fn claude_attached_job_keeps_concurrently_replaced_entry_during_prune() {
    let tmp = TempDir::new().unwrap();
    write_job(tmp.path(), JOB, json!({ "name": "Release notes draft" }));
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let dir = tmp.path().to_str().unwrap();
    let client = ClaudeAttach {
        r#ref: "release".into(),
        behind_options: false,
        by_name: true,
    };
    for other in 1..=256 {
        assert_eq!(
            store
                .claude_attached_job_with(dir, other, &client, |_| Some(STARTED), |_| true)
                .unwrap()
                .as_deref(),
            Some(JOB)
        );
    }
    let later = STARTED + 60_000;
    let mut swapped = false;
    let res = store
        .claude_attached_job_with(
            dir,
            9999,
            &client,
            |of| {
                if of != 1 {
                    return Some(STARTED);
                }
                if !swapped {
                    swapped = true;
                    write_job(tmp.path(), JOB, json!({ "name": "Changelog" }));
                    write_job(tmp.path(), "aaaa2222", json!({ "name": "Release v2" }));
                    let replaced = store
                        .claude_attached_job_with(dir, 1, &client, |_| Some(later), |_| true)
                        .unwrap();
                    assert_eq!(replaced.as_deref(), Some("aaaa2222"));
                    write_job(tmp.path(), "aaaa2222", json!({ "name": "Blog" }));
                }
                Some(later)
            },
            |_| true,
        )
        .unwrap();
    assert_eq!(res, None);
    assert_eq!(
        store
            .claude_attached_job_with(dir, 1, &client, |_| Some(later), |_| true)
            .unwrap()
            .as_deref(),
        Some("aaaa2222")
    );
}

/// Original: "shows the session of the job an attach client opened, and none for any other process"
#[test]
fn claude_attach_session_resolves_job_session() {
    let tmp = TempDir::new().unwrap();
    let started = format!("{JOB}-6228-4376-a66c-ad9820b26f37");
    write_job(
        tmp.path(),
        JOB,
        json!({ "name": "Release notes draft", "sessionId": started, "resumeSessionId": SESSION }),
    );
    write_job(
        tmp.path(),
        "aaaa2222",
        json!({ "name": "Shell", "command": "sleep 100", "sessionId": "__REMOVE__" }),
    );
    let rt = MockRuntime::new("linux");
    rt.start_bounds.lock().unwrap().insert(500, Some(STARTED));
    let store = ClaudeStore::new(rt);
    let dir = tmp.path().to_str().unwrap();
    assert_eq!(
        store
            .claude_attach_session(
                dir,
                500,
                Some(&svec(&["claude", "attach", "release"])),
                None
            )
            .unwrap(),
        Some(AttachSession {
            session: Some(SESSION.into())
        })
    );
    assert_eq!(
        store
            .claude_attach_session(dir, 500, Some(&svec(&["claude", "attach", JOB])), None)
            .unwrap(),
        Some(AttachSession {
            session: Some(SESSION.into())
        })
    );
    assert_eq!(
        store
            .claude_attach_session(dir, 500, Some(&svec(&["claude", "attach", "aaaa"])), None)
            .unwrap(),
        Some(AttachSession { session: None })
    );
    assert_eq!(
        store
            .claude_attach_session(
                dir,
                500,
                Some(&svec(&["claude", "attach", "nothing"])),
                None
            )
            .unwrap(),
        Some(AttachSession { session: None })
    );
    assert_eq!(
        store
            .claude_attach_session(
                dir,
                500,
                Some(&svec(&["claude", "--resume", SESSION])),
                None
            )
            .unwrap(),
        None
    );
}

/// Original: "pins queued input to the session of the job an attach client opened (#1876)"
#[test]
fn claude_foreground_session_pins_attach_client_1876() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().to_str().unwrap();
    let dir = tmp.path().join(".claude");
    write_job(
        &dir,
        JOB,
        json!({ "sessionId": format!("{JOB}-6228-4376-a66c-ad9820b26f37"), "resumeSessionId": SESSION }),
    );
    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(777, &format!("HOME={home}\0"));
    let store = ClaudeStore::new(rt);
    let client = PaneProcess {
        pid: 777,
        name: Some("claude".into()),
        argv0: Some("claude".into()),
        argv: Some(svec(&["claude", "attach", JOB])),
        cwd: None,
    };
    assert_eq!(
        store
            .claude_foreground_session(std::slice::from_ref(&client), Some(home))
            .as_deref(),
        Some(SESSION)
    );
    write_job(
        &dir,
        JOB,
        json!({ "command": "sleep 100", "sessionId": "__REMOVE__" }),
    );
    assert_eq!(
        store.claude_foreground_session(std::slice::from_ref(&client), Some(home)),
        None
    );
    let mut second = client.clone();
    second.pid = 778;
    assert_eq!(
        store.claude_foreground_session(&[client, second], Some(home)),
        None
    );
}

/// Original: "reads `attach` behind options only from a client whose environment is no background session's"
#[test]
fn claude_attach_session_behind_options_checks_session_kind() {
    let tmp = TempDir::new().unwrap();
    write_job(tmp.path(), JOB, json!({ "sessionId": SESSION }));
    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(101, "PATH=/usr/bin\0CLAUDE_CODE_SESSION_KIND=bg\0");
    rt.set_proc_environ(102, "PATH=/usr/bin\0CLAUDE_CODE_SESSION_KIND=interactive\0");
    let store = ClaudeStore::new(rt);
    let dir = tmp.path().to_str().unwrap();
    let behind = svec(&["claude", "--model", "opus", "attach", JOB]);
    assert_eq!(
        store
            .claude_attach_session(dir, 101, Some(&behind), None)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .claude_attach_session(dir, 102, Some(&behind), None)
            .unwrap(),
        Some(AttachSession {
            session: Some(SESSION.into())
        })
    );
    assert_eq!(
        store
            .claude_attach_session(dir, 101, Some(&svec(&["claude", "attach", JOB])), None)
            .unwrap(),
        Some(AttachSession {
            session: Some(SESSION.into())
        })
    );
    assert_eq!(
        store
            .claude_attach_session(dir, 5_999_999, Some(&behind), None)
            .unwrap(),
        Some(AttachSession { session: None })
    );
}

/// Original: "reads the session the job shows now, else the one it started with"
#[test]
fn claude_job_session_prefers_resume_over_started() {
    let tmp = TempDir::new().unwrap();
    let started = format!("{JOB}-6228-4376-a66c-ad9820b26f37");
    write_job_raw(
        tmp.path(),
        JOB,
        &json!({ "sessionId": started, "resumeSessionId": SESSION, "state": "running" })
            .to_string(),
    );
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let dir = tmp.path().to_str().unwrap();
    assert_eq!(
        store.claude_job_session(dir, JOB).unwrap().as_deref(),
        Some(SESSION)
    );
    write_job_raw(
        tmp.path(),
        JOB,
        &json!({ "sessionId": started }).to_string(),
    );
    assert_eq!(
        store.claude_job_session(dir, JOB).unwrap().as_deref(),
        Some(started.as_str())
    );
}

/// Original: "names no session for a shell-command job, an unusable state or none"
#[test]
fn claude_job_session_rejects_unusable_states() {
    let tmp = TempDir::new().unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let dir = tmp.path().to_str().unwrap();
    for state in [
        json!({ "state": "running" }),
        json!({ "sessionId": "not-a-session" }),
        json!({ "resumeSessionId": "x", "sessionId": SESSION }),
        json!(null),
        json!([]),
    ] {
        write_job_raw(tmp.path(), JOB, &state.to_string());
        assert_eq!(store.claude_job_session(dir, JOB).unwrap(), None);
    }
    write_job_raw(tmp.path(), JOB, "{");
    assert_eq!(store.claude_job_session(dir, JOB).unwrap(), None);
    write_job_raw(
        tmp.path(),
        JOB,
        &json!({ "sessionId": SESSION, "output": "x".repeat(256 * 1024) }).to_string(),
    );
    assert_eq!(store.claude_job_session(dir, JOB).unwrap(), None);
    assert_eq!(store.claude_job_session(dir, "0badc0de").unwrap(), None);
}

/// Original: "names no session when the state cannot be read off the disk"
#[test]
fn claude_job_session_returns_none_on_eio() {
    let tmp = TempDir::new().unwrap();
    write_job_raw(
        tmp.path(),
        JOB,
        &json!({ "sessionId": SESSION }).to_string(),
    );
    let state_path = tmp.path().join("jobs").join(JOB).join("state.json");
    let rt = MockRuntime::new("linux");
    rt.set_fail_open(state_path.to_str().unwrap(), Some(5)); // EIO
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store
            .claude_job_session(tmp.path().to_str().unwrap(), JOB)
            .unwrap(),
        None
    );
    assert!(
        store
            .runtime()
            .open_calls
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == state_path.to_str().unwrap())
    );
}

/// Original: "reads no link, directory or FIFO in the state's place, without blocking"
#[test]
fn claude_job_session_rejects_link_dir_fifo() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("jobs").join(JOB).join("state.json");
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let target = tmp.path().join("elsewhere.json");
    fs::write(&target, json!({ "sessionId": SESSION }).to_string()).unwrap();
    symlink(&target, &state_path).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let dir = tmp.path().to_str().unwrap();
    assert_eq!(store.claude_job_session(dir, JOB).unwrap(), None);
    fs::remove_file(&state_path).unwrap();
    fs::create_dir(&state_path).unwrap();
    assert_eq!(store.claude_job_session(dir, JOB).unwrap(), None);
    fs::remove_dir(&state_path).unwrap();
    fs::write(&state_path, "{}").unwrap();
    store
        .runtime()
        .set_fifo_path(state_path.to_str().unwrap(), true);
    assert_eq!(store.claude_job_session(dir, JOB).unwrap(), None);
}

// --- claudeProjectDir & claudeProjectDirName ---

/// Original: "encodes a cwd the way Claude Code names its project"
#[test]
fn claude_project_dir_encodes_cwd() {
    assert_eq!(claude_project_dir("/home/u/project"), "-home-u-project");
    assert_eq!(
        claude_project_dir("/home/u/Development/test.com"),
        "-home-u-Development-test-com"
    );
    assert_eq!(
        claude_project_dir("/home/u/my_project"),
        "-home-u-my-project"
    );
    assert_eq!(claude_project_dir("/home/u/.dotfiles"), "-home-u--dotfiles");
    assert_eq!(claude_project_dir("/home/u/문서/app"), "-home-u----app");
    assert_eq!(
        claude_project_dir("/home/u/My Project"),
        "-home-u-My-Project"
    );
}

/// Original: "cuts a name past 200 characters and adds the hash of the whole path"
#[test]
fn claude_project_dir_truncates_and_hashes_long_paths() {
    let cwd = format!("/home/u/{}project", "deep/".repeat(45));
    let expected = format!("-home-u-{}de-5cuwtt", "deep-".repeat(38));
    assert_eq!(claude_project_dir(&cwd), expected);
    assert_eq!(claude_project_dir(&cwd).len(), 207);
}

/// Original: "takes the name Claude Code 2.1.336 takes: 1 to 64 of A-Z, a-z, 0-9, _ and -, no Windows device name"
#[test]
fn claude_project_dir_name_validates_chars_and_device_names() {
    let config = "CLAUDE_CONFIG_DIR=/home/u/.claude".to_string();
    let long_ok = "x".repeat(64);
    for name in [
        "my-project",
        "a",
        "A_b-9",
        long_ok.as_str(),
        "console",
        "com",
        "lpt",
    ] {
        let entries = vec![
            config.clone(),
            format!("CLAUDE_CODE_PROJECT_DIR_NAME={name}"),
        ];
        assert_eq!(claude_project_dir_name(&entries).as_deref(), Some(name));
    }
    let long_bad = "x".repeat(65);
    for name in [
        "",
        "../x",
        "a b",
        "a/b",
        "a.b",
        " board",
        "board ",
        long_bad.as_str(),
        "con",
        "PRN",
        "aux",
        "Nul",
        "com1",
        "LPT1",
        "lpt9",
        "문서",
    ] {
        let entries = vec![
            config.clone(),
            format!("CLAUDE_CODE_PROJECT_DIR_NAME={name}"),
        ];
        assert_eq!(
            claude_project_dir_name(&entries),
            None,
            "expected None for {name:?}"
        );
    }
}

/// Original: "takes none without a CLAUDE_CONFIG_DIR of the process's own, or without the variable"
#[test]
fn claude_project_dir_name_requires_config_dir() {
    let config = "CLAUDE_CONFIG_DIR=/home/u/.claude";
    assert_eq!(
        claude_project_dir_name(&svec(&["CLAUDE_CODE_PROJECT_DIR_NAME=my-project"])),
        None
    );
    assert_eq!(
        claude_project_dir_name(&svec(&[
            "CLAUDE_CONFIG_DIR=",
            "CLAUDE_CODE_PROJECT_DIR_NAME=my-project"
        ])),
        None
    );
    assert_eq!(claude_project_dir_name(&svec(&[config])), None);
    assert_eq!(
        claude_project_dir_name(&svec(&[
            config,
            "NOTE=CLAUDE_CODE_PROJECT_DIR_NAME=my-project"
        ])),
        None
    );
}

// --- claudeResumeArgv ---

#[test]
fn claude_resume_argv_preserves_safe_options_and_drops_session_or_missing_files() {
    let argv = svec(&[
        "/usr/local/bin/claude",
        "--model",
        "opus",
        "--resume",
        "old",
        "--settings",
        "/tmp/gone.json",
        "--mcp-config",
        "/tmp/ok.json",
        "--",
        "initial prompt",
    ]);
    let res = claude_resume_argv(&argv, &SESSION.to_uppercase(), |p| p == "/tmp/ok.json").unwrap();
    assert_eq!(
        res,
        svec(&[
            "/usr/local/bin/claude",
            "--model",
            "opus",
            "--mcp-config",
            "/tmp/ok.json",
            "--resume",
            SESSION,
        ])
    );
    assert_eq!(
        claude_resume_argv(&svec(&["claude", "-p", "hi"]), SESSION, |_| true),
        None
    );
    assert_eq!(
        claude_resume_argv(&svec(&["claude", "--model", "--verbose"]), SESSION, |_| {
            true
        }),
        None
    );
    assert_eq!(
        claude_resume_argv(&svec(&["claude"]), "not-a-uuid", |_| true),
        None
    );
}
