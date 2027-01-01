use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ovis_conversation_and_ledgers::conversation_shared::{BoundScope, FileIdValue, FileIdentity};
use ovis_copilot_reader::{
    CopilotReaderError, ForegroundLogStore, HandoffProcess, LinuxProcessOwnerHost,
    ProcessResolution, ProcessSession, ProcessSessionMode, copilot_api_transcript,
    copilot_explicit_resume, copilot_handoff_session, copilot_terminal_owner,
    copilot_transcript_file, copilot_unwritten_session, held_sessions, open_copilot_file,
    read_copilot_process_session_with,
};
use ovis_herdr_env::env_traits::{CommandOutput, CommandRequest, Platform};
use ovis_launch_process_utils::error::LaunchProcessError;
use ovis_launch_process_utils::process_owner::{ProcessOwnerHost, ProcessProbe};
use serde_json::json;
use tempfile::TempDir;

const SID_A: &str = "12aa83d8-48bc-41f2-a498-7055c5c44a01";
const SID_B: &str = "12aa83d8-48bc-41f2-a498-7055c5c44a02";

fn write_valid_events(path: &Path, session_id: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let header = serde_json::to_string(&json!({
        "type": "session.start",
        "data": { "sessionId": session_id }
    }))
    .unwrap();
    fs::write(path, format!("{header}\n")).unwrap();
}

fn now_ns() -> i128 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    (ms as i128) * 1_000_000
}

struct UnknownBirthHost;

impl ProcessOwnerHost for UnknownBirthHost {
    fn platform(&self) -> Platform {
        Platform::Linux
    }
    fn probe_process(&self, _pid: u64) -> ProcessProbe {
        ProcessProbe::Running
    }
    fn read_proc_stat(&self, _pid: u64) -> Result<String, LaunchProcessError> {
        Err(LaunchProcessError::Io {
            path: None,
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
        })
    }
    fn read_boot_id(&self) -> Result<String, LaunchProcessError> {
        Ok("boot-id".to_string())
    }
    fn run_command(&self, _req: &CommandRequest) -> Result<CommandOutput, LaunchProcessError> {
        Err(LaunchProcessError::Io {
            path: None,
            source: std::io::Error::new(std::io::ErrorKind::Unsupported, "unsupported"),
        })
    }
}

#[test]
fn open_copilot_file_verifies_canonical_regular_header_and_binding() {
    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let session_dir = root.join("session-state").join(SID_A);
    let events = session_dir.join("events.jsonl");
    write_valid_events(&events, SID_A);

    let opened = open_copilot_file(&events).unwrap();
    drop(opened);

    // Symlink must be rejected
    let link = root.join("link.jsonl");
    symlink(&events, &link).unwrap();
    assert!(matches!(
        open_copilot_file(&link),
        Err(CopilotReaderError::NonCanonicalPath { .. })
    ));

    // Incomplete header (no newline)
    fs::write(&events, "{\"type\":\"session.start\"").unwrap();
    assert!(matches!(
        open_copilot_file(&events),
        Err(CopilotReaderError::IncompleteTranscriptHeader { .. })
    ));

    // Mismatched sessionId in header
    write_valid_events(&events, SID_B);
    assert!(matches!(
        open_copilot_file(&events),
        Err(CopilotReaderError::HeaderSessionMismatch { .. })
    ));

    // Active file binding mismatch must fail closed
    write_valid_events(&events, SID_A);
    let fake_id = FileIdentity {
        dev: FileIdValue::Unsigned(999_999),
        ino: FileIdValue::Unsigned(888_888),
    };
    let mut scope = BoundScope::new(&[(events.clone(), fake_id)]);
    let res = scope.step(|| open_copilot_file(&events));
    assert!(matches!(res, Err(CopilotReaderError::OpenBound(_))));
}

#[test]
fn copilot_api_transcript_validates_store_layout_and_header() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let events = home.join("session-state").join(SID_A).join("events.jsonl");
    write_valid_events(&events, SID_A);

    let env = vec![format!("COPILOT_HOME={}", home.display())];
    let argv = vec!["copilot".to_string()];
    assert_eq!(
        copilot_api_transcript(SID_A, Some(&env), &argv),
        Some(events.clone())
    );
    assert!(copilot_api_transcript("not-a-uuid", Some(&env), &argv).is_none());
    assert!(copilot_api_transcript(SID_A, None, &argv).is_none());

    // Duplicate COPILOT_HOME must be rejected
    let dup_env = vec![
        format!("COPILOT_HOME={}", home.display()),
        format!("COPILOT_HOME={}", home.display()),
    ];
    assert!(copilot_api_transcript(SID_A, Some(&dup_env), &argv).is_none());

    // --config-dir overrides COPILOT_HOME
    let argv_cfg = vec![
        "copilot".to_string(),
        "--config-dir".to_string(),
        home.display().to_string(),
    ];
    assert_eq!(
        copilot_api_transcript(SID_A, Some(&[]), &argv_cfg),
        Some(events)
    );
}

#[test]
fn held_sessions_and_legacy_marker_fallback_work_on_linux() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let store = home.join("session-state");
    let pid = std::process::id();
    let dir_a = store.join(SID_A);
    let dir_b = store.join(SID_B);
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();

    // Initially no held markers
    let env = vec![format!("COPILOT_HOME={}", home.display())];
    let argv = vec!["copilot".to_string()];
    let mut tracker = ForegroundLogStore::new();
    let res = read_copilot_process_session_with(
        &mut tracker,
        Some(&env),
        &argv,
        pid,
        ProcessSessionMode::Current,
        &LinuxProcessOwnerHost,
        now_ns(),
    );
    assert_eq!(res.diagnostic(), Some("copilot_marker_missing"));

    // Hold SID_A
    let hold_a = File::create(dir_a.join(format!("inuse.{pid}.hold"))).unwrap();
    let held = held_sessions(pid, &store).unwrap();
    assert_eq!(held.len(), 1);
    assert!(held.contains(SID_A));

    let res_a = read_copilot_process_session_with(
        &mut tracker,
        Some(&env),
        &argv,
        pid,
        ProcessSessionMode::Current,
        &LinuxProcessOwnerHost,
        now_ns(),
    );
    assert_eq!(
        res_a,
        ProcessResolution::Session(ProcessSession {
            session_id: SID_A.to_string(),
            path: dir_a.join("events.jsonl"),
            logged: false,
            generation: None,
        })
    );

    // Holding a second marker becomes ambiguous
    let hold_b = File::create(dir_b.join(format!("inuse.{pid}.hold"))).unwrap();
    let res_amb = read_copilot_process_session_with(
        &mut tracker,
        Some(&env),
        &argv,
        pid,
        ProcessSessionMode::Current,
        &LinuxProcessOwnerHost,
        now_ns(),
    );
    assert_eq!(res_amb.diagnostic(), Some("copilot_marker_ambiguous"));

    drop(hold_b);
    drop(hold_a);
}

#[test]
fn foreground_log_lifecycle_switch_unregister_partial_and_rotation() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let store = home.join("session-state");
    let logs = home.join("logs");
    fs::create_dir_all(store.join(SID_A)).unwrap();
    fs::create_dir_all(store.join(SID_B)).unwrap();
    fs::create_dir_all(&logs).unwrap();

    let pid = std::process::id();
    let log_path = logs.join(format!("process-1700000000000-{pid}.log"));
    let mut log_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .unwrap();

    let env = vec![format!("COPILOT_HOME={}", home.display())];
    let argv = vec!["copilot".to_string()];
    let mut tracker = ForegroundLogStore::new();

    // Register SID_A
    writeln!(
        log_file,
        "2026-10-21T00:00:00.000Z [INFO] Registering foreground session: {SID_A}"
    )
    .unwrap();
    log_file.flush().unwrap();

    // Open a second handle to the same log (simulating rotation copy open): must still be treated as one log
    let twin = File::open(&log_path).unwrap();

    let r1 = read_copilot_process_session_with(
        &mut tracker,
        Some(&env),
        &argv,
        pid,
        ProcessSessionMode::Current,
        &LinuxProcessOwnerHost,
        now_ns(),
    );
    let s1 = r1.session().expect("SID_A should be selected");
    assert_eq!(s1.session_id, SID_A);
    assert!(s1.logged);
    assert!(s1.generation.is_some());
    drop(twin);

    // Partial lifecycle tail blocks with copilot_log_partial
    write!(
        log_file,
        "2026-10-21T00:00:01.000Z [INFO] Unregistering foreground"
    )
    .unwrap();
    log_file.flush().unwrap();
    let r_partial = read_copilot_process_session_with(
        &mut tracker,
        Some(&env),
        &argv,
        pid,
        ProcessSessionMode::Current,
        &LinuxProcessOwnerHost,
        now_ns(),
    );
    assert_eq!(r_partial.diagnostic(), Some("copilot_log_partial"));

    // Finish unregistering SID_A
    writeln!(log_file, " session: {SID_A}").unwrap();
    log_file.flush().unwrap();
    let r_unreg_cur = read_copilot_process_session_with(
        &mut tracker,
        Some(&env),
        &argv,
        pid,
        ProcessSessionMode::Current,
        &LinuxProcessOwnerHost,
        now_ns(),
    );
    assert_eq!(
        r_unreg_cur.diagnostic(),
        Some("copilot_session_unregistered")
    );

    let r_unreg_mode = read_copilot_process_session_with(
        &mut tracker,
        Some(&env),
        &argv,
        pid,
        ProcessSessionMode::Unregistered,
        &LinuxProcessOwnerHost,
        now_ns(),
    );
    let ended = r_unreg_mode.session().expect("unregistered binding");
    assert_eq!(ended.session_id, SID_A);
    assert_eq!(ended.generation, s1.generation);

    // Copy-and-truncate rotation carrying forward a switch to SID_B
    let archive_1 = logs.join(format!("process-1700000000000-{pid}.1.log"));
    let mut rotated_bytes = fs::read(&log_path).unwrap();
    rotated_bytes.extend_from_slice(
        format!("2026-10-21T00:00:02.000Z [INFO] Registering foreground session: {SID_B}\n")
            .as_bytes(),
    );
    fs::write(&archive_1, &rotated_bytes).unwrap();
    log_file.set_len(0).unwrap();
    log_file.flush().unwrap();

    let r_rot = read_copilot_process_session_with(
        &mut tracker,
        Some(&env),
        &argv,
        pid,
        ProcessSessionMode::Current,
        &LinuxProcessOwnerHost,
        now_ns(),
    );
    let s2 = r_rot
        .session()
        .expect("rotation should follow switch to SID_B");
    assert_eq!(s2.session_id, SID_B);
    assert!(s2.logged);

    // Unknown process birth must fail closed
    let r_unknown = read_copilot_process_session_with(
        &mut tracker,
        Some(&env),
        &argv,
        pid,
        ProcessSessionMode::Current,
        &UnknownBirthHost,
        now_ns(),
    );
    assert_eq!(r_unknown.diagnostic(), Some("copilot_process_unproved"));

    drop(log_file);
}

#[test]
fn transcript_file_unwritten_resume_terminal_and_handoff_guards() {
    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let events = root.join("session-state").join(SID_A).join("events.jsonl");

    let unlogged = ProcessSession {
        session_id: SID_A.to_string(),
        path: events.clone(),
        logged: false,
        generation: None,
    };
    let logged = ProcessSession {
        session_id: SID_A.to_string(),
        path: events.clone(),
        logged: true,
        generation: Some("gen-1".to_string()),
    };

    // Unwritten session before file exists
    assert!(copilot_unwritten_session(Some(&unlogged), &["copilot".to_string()]).is_some());
    assert!(
        copilot_unwritten_session(
            Some(&unlogged),
            &["copilot".to_string(), "--resume".to_string()]
        )
        .is_none()
    );
    assert!(
        copilot_unwritten_session(
            Some(&logged),
            &["copilot".to_string(), format!("--resume={SID_A}")]
        )
        .is_some()
    );

    assert!(copilot_explicit_resume(&[
        "copilot".to_string(),
        "--continue".to_string()
    ]));
    assert!(copilot_explicit_resume(&[
        "copilot".to_string(),
        "-r".to_string()
    ]));
    assert!(copilot_explicit_resume(&[
        "copilot".to_string(),
        "--resume=abc".to_string()
    ]));
    assert!(!copilot_explicit_resume(&[
        "copilot".to_string(),
        "--model".to_string()
    ]));

    // Once file exists, unwritten returns None and transcript_file succeeds when authorized
    write_valid_events(&events, SID_A);
    assert!(copilot_unwritten_session(Some(&logged), &["copilot".to_string()]).is_none());
    assert!(copilot_transcript_file(None, Some(&unlogged)).is_none());
    assert_eq!(
        copilot_transcript_file(None, Some(&logged)),
        Some(events.clone())
    );
    assert_eq!(
        copilot_transcript_file(Some(SID_A), Some(&unlogged)),
        Some(events.clone())
    );
    assert!(copilot_transcript_file(Some(SID_B), Some(&unlogged)).is_none());

    // Terminal owner with mismatched group returns false
    let check = copilot_terminal_owner(
        std::process::id(),
        Some(-1),
        Some(PathBuf::from("/dev/null")),
    );
    assert!(!check());

    // Handoff guard rejects invalid report / same pid / missing flags
    let p = HandoffProcess {
        pid: std::process::id(),
        argv: vec!["copilot".to_string()],
    };
    assert!(copilot_handoff_session(&p, &p, SID_A, Some(1), None, |_| None).is_none());
    assert!(copilot_handoff_session(&p, &p, "not-a-uuid", Some(1), None, |_| None).is_none());
}
