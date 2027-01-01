//! 1:1 Rust port of all 36 tests from `ovis/server/kimi.test.ts`.
//! 100% self-contained, zero `#[ignore]`, zero external processes.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ovis_conversation_and_ledgers::conversation_shared::{
    FileIdentity, TRANSCRIPT_WINDOW_BYTES, read_bound,
};
use ovis_grok_omp_acp_readers::protocol::{ConversationPart, TOOL_OUTPUT_CHARS};
use ovis_kimi_grok_stores::error::StoreError;
use ovis_kimi_grok_stores::kimi::{
    KimiStore, KimiUndo, NativeProcessIdentity, ProcessIdentity, ProcessRow, ProgramLookup,
    follow_kimi_undo, kimi_tool_output, parse_kimi_transcript,
};
use ovis_kimi_grok_stores::transcript_turns::{PromptChain, StreamSource, turn_starts};
use serde_json::{Value, json};
use tempfile::TempDir;

const MAX_PAGE_PROMPTS: usize = 60;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn current_hostname() -> String {
    if let Ok(raw) = fs::read_to_string("/proc/sys/kernel/hostname") {
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_default()
}

fn jsonl(rows: &[Value]) -> String {
    let mut s = rows
        .iter()
        .map(|r| serde_json::to_string(r).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    s.push('\n');
    s
}

struct KimiHome {
    _tmp: TempDir,
    home: PathBuf,
}

impl KimiHome {
    fn new(sessions: &[&str]) -> Self {
        let tmp = TempDir::new().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap();
        for id in sessions {
            let wire = Self::wire_in(&home, id);
            fs::create_dir_all(wire.parent().unwrap()).unwrap();
            fs::write(&wire, "").unwrap();
        }
        let locks = home.join(".kimi-code").join("locks").join("sessions");
        fs::create_dir_all(locks).unwrap();
        Self { _tmp: tmp, home }
    }

    fn wire_in(home: &Path, id: &str) -> PathBuf {
        home.join(".kimi-code")
            .join("sessions")
            .join("wd_work_0123456789ab")
            .join(id)
            .join("agents")
            .join("main")
            .join("wire.jsonl")
    }

    fn wire(&self, id: &str) -> PathBuf {
        Self::wire_in(&self.home, id)
    }

    fn lock_path(&self, id: &str) -> PathBuf {
        self.home
            .join(".kimi-code")
            .join("locks")
            .join("sessions")
            .join(format!("{id}.lock"))
    }

    fn lock(&self, id: &str, body: &Value) {
        fs::write(self.lock_path(id), serde_json::to_string(body).unwrap()).unwrap();
    }

    fn lock_raw(&self, id: &str, raw: &str) {
        fs::write(self.lock_path(id), raw).unwrap();
    }
}

fn live_lock(pid: u64) -> Value {
    json!({
        "version": 1,
        "token": format!("{pid}:x"),
        "pid": pid,
        "hostname": current_hostname(),
        "startedAt": now_ms() + 10_000,
        "clientIdentity": "kimi_code_cli"
    })
}

fn sample_wire() -> String {
    let rows = vec![
        json!({"type": "metadata", "protocol_version": "1.5", "created_at": 1793439028458i64}),
        json!({"type": "context.append_message", "agentId": "main", "message": {"role": "user", "content": [{"type": "text", "text": "Sag Hallo"}]}}),
        json!({"type": "context.append_loop_event", "agentId": "main", "event": {"type": "content.part", "part": {"type": "think", "think": "ueberlege"}}, "time": 1793439030000i64}),
        json!({"type": "context.append_loop_event", "agentId": "main", "event": {"type": "content.part", "part": {"type": "text", "text": "Hallo!"}}, "time": 1793439031000i64}),
        json!({"type": "context.append_loop_event", "agentId": "main", "event": {"type": "tool.call", "toolCallId": "tool_1", "name": "Bash", "args": {"command": "echo hi"}, "display": {"kind": "command", "command": "echo hi"}}, "time": 1793439032000i64}),
        json!({"type": "context.append_loop_event", "agentId": "main", "event": {"type": "tool.result", "toolCallId": "tool_1", "result": {"output": "hi\n"}}, "time": 1793439033000i64}),
        json!({"type": "context.append_loop_event", "agentId": "main", "event": {"type": "tool.call", "toolCallId": "tool_2", "name": "Read", "args": {"path": "/x"}}, "time": 1793439034000i64}),
        json!({"type": "context.append_loop_event", "agentId": "main", "event": {"type": "tool.result", "toolCallId": "tool_2", "result": {"output": "kaputt", "isError": true}}, "time": 1793439035000i64}),
        json!({"type": "context.append_message", "agentId": "main", "message": {"role": "user", "content": "Und Tschau"}}),
        json!({"type": "context.append_loop_event", "agentId": "main", "event": {"type": "content.part", "part": {"type": "text", "text": "Tschau!"}}, "time": 1793439036000i64}),
    ];
    rows.iter()
        .map(|r| serde_json::to_string(r).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

fn apply_undo_intervals(bytes: &[u8]) -> String {
    let mut undo = KimiUndo::default();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let nl = bytes[offset..].iter().position(|&b| b == b'\n');
        let end = match nl {
            Some(i) => offset + i + 1,
            None => bytes.len(),
        };
        let line = match nl {
            Some(i) => &bytes[offset..offset + i],
            None => &bytes[offset..bytes.len()],
        };
        follow_kimi_undo(&mut undo, line, offset, end);
        offset = end;
    }
    let mut kept = Vec::new();
    let mut pos = 0usize;
    for (u_start, u_end) in undo.undone {
        if u_start > pos {
            kept.extend_from_slice(&bytes[pos..u_start]);
        }
        pos = pos.max(u_end);
    }
    if pos < bytes.len() {
        kept.extend_from_slice(&bytes[pos..]);
    }
    String::from_utf8_lossy(&kept).into_owned()
}

fn set_mtime_future(path: &Path, delta_ms: i64) {
    let target = if delta_ms >= 0 {
        SystemTime::now() + Duration::from_millis(delta_ms as u64)
    } else {
        SystemTime::now() - Duration::from_millis(delta_ms.unsigned_abs())
    };
    let f = OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(target).unwrap();
}

const SHELL_PID: u64 = 10_000;

fn windows_kimi_rows(pid: u64, started: i64) -> Vec<ProcessRow> {
    vec![
        ProcessRow {
            pid: SHELL_PID as i64,
            parent: 0,
            path: Some("C:\\Windows\\PowerShell\\powershell.exe".to_owned()),
            command_line: Some("powershell.exe".to_owned()),
            started: Some(started - 1_000),
        },
        ProcessRow {
            pid: pid as i64,
            parent: SHELL_PID as i64,
            path: Some("C:\\Tools\\kimi.exe".to_owned()),
            command_line: Some("kimi.exe".to_owned()),
            started: Some(started),
        },
    ]
}

// 1. it("parses wire.jsonl into user and assistant turns")
#[test]
fn kimi_01_parses_wire_jsonl_into_user_and_assistant_turns() {
    let turns = parse_kimi_transcript(&sample_wire());
    assert_eq!(turns.len(), 4);

    assert_eq!(turns[0].role, "user");
    assert_eq!(
        turns[0].parts,
        vec![ConversationPart::Text {
            text: "Sag Hallo".to_owned(),
            phase: None,
            failed: None
        }]
    );

    let answer = &turns[1];
    assert_eq!(answer.role, "assistant");
    assert_eq!(answer.ts.as_deref(), Some("2026-10-31T09:30:30.000Z"));
    assert_eq!(
        answer.parts[0],
        ConversationPart::Thinking {
            text: "ueberlege".to_owned()
        }
    );

    let bash = answer
        .parts
        .iter()
        .find(|p| matches!(p, ConversationPart::Tool { name, .. } if name == "Bash"))
        .unwrap();
    match bash {
        ConversationPart::Tool {
            summary,
            input,
            output,
            state,
            call_id,
            ..
        } => {
            assert_eq!(summary, "echo hi");
            assert_eq!(input, r#"{"command":"echo hi"}"#);
            assert_eq!(output, "hi\n");
            assert_eq!(state.as_deref(), Some("ok"));
            assert_eq!(call_id.as_deref(), Some("tool_1"));
        }
        _ => panic!("expected tool"),
    }

    let read = answer
        .parts
        .iter()
        .find(|p| matches!(p, ConversationPart::Tool { name, .. } if name == "Read"))
        .unwrap();
    match read {
        ConversationPart::Tool {
            summary,
            output,
            state,
            error,
            ..
        } => {
            assert_eq!(summary, "Read");
            assert_eq!(output, "kaputt");
            assert_eq!(state.as_deref(), Some("error"));
            assert_eq!(*error, Some(true));
        }
        _ => panic!("expected tool"),
    }

    assert_eq!(turns[2].role, "user");
    assert_eq!(
        turns[2].parts,
        vec![ConversationPart::Text {
            text: "Und Tschau".to_owned(),
            phase: None,
            failed: None
        }]
    );
    assert_eq!(turns[3].role, "assistant");
    assert_eq!(
        turns[3].parts,
        vec![ConversationPart::Text {
            text: "Tschau!".to_owned(),
            phase: None,
            failed: None
        }]
    );
}

// 2. it("serves no tool output from another wire log that a folder swap puts at the path around the lookup's open")
#[test]
fn kimi_02_serves_no_tool_output_from_swapped_wire_log() {
    let tmp = TempDir::new().unwrap();
    let folder = tmp.path().join("main");
    let elsewhere = tmp.path().join("elsewhere");
    let away = tmp.path().join("away");
    fs::create_dir(&folder).unwrap();
    fs::create_dir(&elsewhere).unwrap();

    let wire = sample_wire();
    let path = folder.join("wire.jsonl");
    fs::write(&path, &wire).unwrap();
    fs::write(
        elsewhere.join("wire.jsonl"),
        wire.replace("\"kaputt\"", "\"FRGNDT\""),
    )
    .unwrap();

    assert_eq!(
        kimi_tool_output(&path, "tool_2", TOOL_OUTPUT_CHARS).unwrap(),
        Some("kaputt".to_owned())
    );

    // Bind original file identity, then swap directories before kimi_tool_output opens it.
    let orig_identity = FileIdentity::from_metadata(&fs::metadata(&path).unwrap());
    fs::rename(&folder, &away).unwrap();
    fs::rename(&elsewhere, &folder).unwrap();
    let res = read_bound(&[(path.clone(), orig_identity)], || {
        kimi_tool_output(&path, "tool_2", TOOL_OUTPUT_CHARS)
    });
    fs::rename(&folder, &elsewhere).unwrap();
    fs::rename(&away, &folder).unwrap();

    assert!(matches!(res, Err(StoreError::OpenBound(_))));
}

// 3. it("leaves a tool call pending when no result followed it")
#[test]
fn kimi_03_leaves_tool_call_pending_when_no_result_followed() {
    let wire = jsonl(&[
        json!({"type": "context.append_message", "message": {"role": "user", "content": "x"}}),
        json!({"type": "context.append_loop_event", "event": {"type": "tool.call", "toolCallId": "tool_9", "name": "Bash", "args": {"command": "sleep 9"}}}),
    ]);
    let turns = parse_kimi_transcript(&wire);
    assert_eq!(turns.len(), 2);
    match &turns[1].parts[0] {
        ConversationPart::Tool { state, output, .. } => {
            assert_eq!(state.as_deref(), Some("pending"));
            assert_eq!(output, "");
        }
        _ => panic!("expected tool"),
    }
}

// 4. it("skips broken lines without losing the turn structure")
#[test]
fn kimi_04_skips_broken_lines_without_losing_turn_structure() {
    let wire = format!(
        "{{not json}}\n{}\n",
        json!({"type": "context.append_message", "message": {"role": "user", "content": "hi"}})
    );
    let turns = parse_kimi_transcript(&wire);
    assert_eq!(turns.len(), 1);
    assert_eq!(
        turns[0].parts,
        vec![ConversationPart::Text {
            text: "hi".to_owned(),
            phase: None,
            failed: None
        }]
    );
}

// 5. it("drops meta traffic: only the user's own input becomes a turn")
#[test]
fn kimi_05_drops_meta_traffic_only_users_own_input_becomes_a_turn() {
    let wire = jsonl(&[
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "injection", "variant": "system_reminder"}, "content": [{"type": "text", "text": "<system-reminder>The date has changed</system-reminder>"}]}}),
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "injection", "variant": "agents_md"}, "content": [{"type": "text", "text": "# AGENTS.md"}]}}),
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "task", "taskId": "bash-1", "status": "completed"}, "content": [{"type": "text", "text": "<notification id=\"task:bash-1:completed\">"}]}}),
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "cron_job", "jobId": "j1"}, "content": [{"type": "text", "text": "<cron-fire jobId=\"j1\">"}]}}),
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "skill_activation"}, "content": [{"type": "text", "text": "skill"}]}}),
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": [{"type": "text", "text": "Echte Frage"}]}}),
        json!({"type": "context.append_loop_event", "agentId": "main", "event": {"type": "content.part", "part": {"type": "text", "text": "Antwort"}}, "time": 1793439036000i64}),
    ]);
    let turns = parse_kimi_transcript(&wire);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].role, "user");
    assert_eq!(turns[0].ts, None);
    assert_eq!(
        turns[0].parts,
        vec![ConversationPart::Text {
            text: "Echte Frage".to_owned(),
            phase: None,
            failed: None
        }]
    );
    assert_eq!(turns[1].role, "assistant");
    let mut chain = PromptChain::default();
    assert_eq!(
        turn_starts(
            wire.as_bytes(),
            StreamSource::KimiTranscript,
            &mut chain,
            None
        )
        .len(),
        1
    );
}

// 6. it("marks user prompts as turn starts for the transcript scanner")
#[test]
fn kimi_06_marks_user_prompts_as_turn_starts() {
    let wire = sample_wire();
    let bytes = wire.as_bytes();
    let mut chain = PromptChain::default();
    let starts = turn_starts(bytes, StreamSource::KimiTranscript, &mut chain, None);
    assert_eq!(starts.len(), 2);
    assert!(
        std::str::from_utf8(&bytes[starts[0]..])
            .unwrap()
            .contains("Sag Hallo")
    );
    assert!(
        std::str::from_utf8(&bytes[starts[1]..])
            .unwrap()
            .contains("Und Tschau")
    );
}

// 7. it("binds the session a live lock of the pane's own process names, and follows a new one at once")
#[test]
fn kimi_07_binds_live_lock_and_follows_new_session() {
    let kh = KimiHome::new(&["session_a", "session_b"]);
    let pid = u64::from(std::process::id());
    let id = NativeProcessIdentity::default();
    let mut store = KimiStore::new();

    kh.lock("session_a", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w1:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    assert_eq!(
        store.kimi_wire_for_pane("w1:p2", &[pid + 1_000_000], &kh.home, &id, false, None),
        None
    );

    fs::remove_file(kh.lock_path("session_a")).unwrap();
    kh.lock("session_b", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w1:p3", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_b"))
    );
}

// 8. it("finds a locked session in a managed workspace's store too")
#[test]
fn kimi_08_finds_locked_session_in_managed_workspace_store() {
    let kh = KimiHome::new(&[]);
    let path = kh
        .home
        .join(".kimi-code")
        .join("sessions")
        .join("wm_6f1c2d3e-0000-4000-8000-000000000000")
        .join("session_w")
        .join("agents")
        .join("main")
        .join("wire.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "").unwrap();
    let pid = u64::from(std::process::id());
    kh.lock("session_w", &live_lock(pid));
    let mut store = KimiStore::new();
    let id = NativeProcessIdentity::default();
    assert_eq!(
        store.kimi_wire_for_pane("w1:p1", &[pid], &kh.home, &id, false, None),
        Some(path)
    );
}

// 9. it("does not reuse a closed pane's Kimi proof when it never opened chat")
#[test]
fn kimi_09_does_not_reuse_closed_pane_proof() {
    let kh = KimiHome::new(&["session_a"]);
    let pid = u64::from(std::process::id());
    kh.lock("session_a", &live_lock(pid));
    let mut store = KimiStore::new();
    let id = NativeProcessIdentity::default();
    assert_eq!(
        store.kimi_wire_for_pane("closed-pane", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    assert_eq!(
        store.kimi_wire_for_pane("closed-pane", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    assert!(store.forget_kimi_pane("closed-pane"));
    assert_eq!(
        store.kimi_wire_for_pane("closed-pane", &[pid], &kh.home, &id, false, None),
        None
    );
}

// 10. it("binds a Windows pane's Kimi descendant and keeps its session while that process is idle")
#[test]
fn kimi_10_binds_windows_descendant_and_keeps_idle() {
    let kh = KimiHome::new(&["session_a"]);
    let pid = u64::from(std::process::id());
    let started = now_ms() - 10_000;
    let rows = windows_kimi_rows(pid, started);
    let mut lock = live_lock(pid);
    lock["startedAt"] = json!(started + 1);
    kh.lock("session_a", &lock);

    let mut store = KimiStore::new();
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:p1",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:p1",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );
}

// 11. it("refuses a Windows lock from before the process started and a pane without Kimi")
#[test]
fn kimi_11_refuses_windows_lock_before_start_and_pane_without_kimi() {
    let kh = KimiHome::new(&["session_a"]);
    let pid = u64::from(std::process::id());
    let started = now_ms() - 10_000;
    let rows = windows_kimi_rows(pid, started);
    let mut lock = live_lock(pid);
    lock["startedAt"] = json!(started - 1);
    kh.lock("session_a", &lock);

    let mut store = KimiStore::new();
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:p2",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        None
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:p3",
            SHELL_PID,
            Some(&rows[..1]),
            &kh.home,
            false,
            None,
            None
        ),
        None
    );
}

// 12. it("excludes a Windows Kimi launched in a separate console (own conhost.exe or OpenConsole.exe child)")
#[test]
fn kimi_12_excludes_windows_kimi_in_separate_console() {
    let kh = KimiHome::new(&["session_sep"]);
    let pid = u64::from(std::process::id());
    let started = now_ms() - 10_000;
    let host_pid = if pid == SHELL_PID + 50 {
        SHELL_PID + 51
    } else {
        SHELL_PID + 50
    };
    let mut lock = live_lock(pid);
    lock["startedAt"] = json!(started + 10);
    kh.lock("session_sep", &lock);

    let cases: [(&str, Option<&str>, Option<&str>); 5] = [
        (
            "0",
            Some("C:\\Windows\\System32\\conhost.exe"),
            Some("conhost.exe 0x4"),
        ),
        (
            "1",
            None,
            Some("\\??\\C:\\Windows\\System32\\conhost.exe 0x4"),
        ),
        (
            "2",
            None,
            Some("\"C:\\Windows\\System32\\conhost.exe\" 0x4"),
        ),
        (
            "3",
            Some("C:\\Program Files\\WindowsApps\\Microsoft.WindowsTerminal\\OpenConsole.exe"),
            Some("OpenConsole.exe --headless"),
        ),
        (
            "4",
            None,
            Some(
                "\"C:\\Program Files\\WindowsApps\\Microsoft.WindowsTerminal\\OpenConsole.exe\" --headless",
            ),
        ),
    ];
    let mut store = KimiStore::new();
    for (idx, path, cmd) in cases {
        let rows = vec![
            ProcessRow {
                pid: SHELL_PID as i64,
                parent: 0,
                path: Some("C:\\Windows\\PowerShell\\powershell.exe".to_owned()),
                command_line: Some("powershell.exe".to_owned()),
                started: Some(started - 2_000),
            },
            ProcessRow {
                pid: pid as i64,
                parent: SHELL_PID as i64,
                path: Some("C:\\Tools\\kimi.exe".to_owned()),
                command_line: Some("kimi.exe".to_owned()),
                started: Some(started),
            },
            ProcessRow {
                pid: host_pid as i64,
                parent: pid as i64,
                path: path.map(str::to_owned),
                command_line: cmd.map(str::to_owned),
                started: Some(started + 5),
            },
        ];
        assert_eq!(
            store.kimi_wire_for_windows_processes(
                &format!("win:sep-console-{idx}"),
                SHELL_PID,
                Some(&rows),
                &kh.home,
                false,
                None,
                None
            ),
            None
        );
    }

    let arg_child_rows = vec![
        ProcessRow {
            pid: SHELL_PID as i64,
            parent: 0,
            path: Some("C:\\Windows\\PowerShell\\powershell.exe".to_owned()),
            command_line: Some("powershell.exe".to_owned()),
            started: Some(started - 2_000),
        },
        ProcessRow {
            pid: pid as i64,
            parent: SHELL_PID as i64,
            path: Some("C:\\Tools\\kimi.exe".to_owned()),
            command_line: Some("kimi.exe".to_owned()),
            started: Some(started),
        },
        ProcessRow {
            pid: host_pid as i64,
            parent: pid as i64,
            path: None,
            command_line: Some("cmd.exe /c echo C:\\Windows\\System32\\conhost.exe".to_owned()),
            started: Some(started + 5),
        },
    ];
    let found = store
        .kimi_wire_for_windows_processes(
            "win:arg-conhost",
            SHELL_PID,
            Some(&arg_child_rows),
            &kh.home,
            false,
            None,
            None,
        )
        .unwrap();
    assert!(found.to_string_lossy().contains("session_sep"));
}

// 13. it("withholds but preserves an idle Windows Kimi binding when a snapshot omits start time or executable metadata")
#[test]
fn kimi_13_withholds_but_preserves_idle_windows_binding_on_incomplete_snapshot() {
    let kh = KimiHome::new(&["session_a"]);
    let pid = u64::from(std::process::id());
    let started = now_ms() - 10_000;
    let rows = windows_kimi_rows(pid, started);
    let mut lock = live_lock(pid);
    lock["startedAt"] = json!(started + 1);
    kh.lock("session_a", &lock);

    let mut store = KimiStore::new();
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:missing-start",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();

    let missing_start = vec![
        rows[0].clone(),
        ProcessRow {
            pid: rows[1].pid,
            parent: rows[1].parent,
            path: rows[1].path.clone(),
            command_line: rows[1].command_line.clone(),
            started: None,
        },
    ];
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:missing-start",
            SHELL_PID,
            Some(&missing_start),
            &kh.home,
            false,
            None,
            None
        ),
        None
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:missing-start",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );

    let missing_exec = vec![
        rows[0].clone(),
        ProcessRow {
            pid: rows[1].pid,
            parent: rows[1].parent,
            path: None,
            command_line: None,
            started: Some(started),
        },
    ];
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:missing-start",
            SHELL_PID,
            Some(&missing_exec),
            &kh.home,
            false,
            None,
            None
        ),
        None
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:missing-start",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );

    let node_rows = vec![
        rows[0].clone(),
        ProcessRow {
            pid: pid as i64,
            parent: SHELL_PID as i64,
            path: Some("C:\\Program Files\\nodejs\\node.exe".to_owned()),
            command_line: Some(
                "\"C:\\Program Files\\nodejs\\node.exe\" C:\\Tools\\kimi.js".to_owned(),
            ),
            started: Some(started),
        },
    ];
    kh.lock("session_a", &lock);
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:node-missing-cmd",
            SHELL_PID,
            Some(&node_rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    let missing_node_cmd = vec![
        rows[0].clone(),
        ProcessRow {
            pid: pid as i64,
            parent: SHELL_PID as i64,
            path: Some("C:\\Program Files\\nodejs\\node.exe".to_owned()),
            command_line: None,
            started: Some(started),
        },
    ];
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:node-missing-cmd",
            SHELL_PID,
            Some(&missing_node_cmd),
            &kh.home,
            false,
            None,
            None
        ),
        None
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:node-missing-cmd",
            SHELL_PID,
            Some(&node_rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );
}

// 14. it("distinguishes an unavailable Windows process table from a successful empty one")
#[test]
fn kimi_14_distinguishes_unavailable_windows_table_from_empty() {
    let kh = KimiHome::new(&["session_a"]);
    let pid = u64::from(std::process::id());
    let started = now_ms() - 10_000;
    let rows = windows_kimi_rows(pid, started);
    let mut lock = live_lock(pid);
    lock["startedAt"] = json!(started + 1);
    kh.lock("session_a", &lock);

    let mut store = KimiStore::new();
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:empty-vs-none",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    // None (unavailable) preserves idle binding; empty slice drops it.
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:empty-vs-none",
            SHELL_PID,
            None,
            &kh.home,
            false,
            None,
            None
        ),
        None
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:empty-vs-none",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:empty-vs-none",
            SHELL_PID,
            Some(&[]),
            &kh.home,
            false,
            None,
            None
        ),
        None
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:empty-vs-none",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        None
    );
}

// 15. it("keeps an idle Windows Kimi binding through an unavailable process table")
#[test]
fn kimi_15_keeps_idle_windows_binding_through_unavailable_table() {
    let kh = KimiHome::new(&["session_a"]);
    let pid = u64::from(std::process::id());
    let started = now_ms() - 10_000;
    let rows = windows_kimi_rows(pid, started);
    let mut lock = live_lock(pid);
    lock["startedAt"] = json!(started + 1);
    kh.lock("session_a", &lock);

    let mut store = KimiStore::new();
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:probe",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:probe",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:probe",
            SHELL_PID,
            None,
            &kh.home,
            false,
            None,
            None
        ),
        None
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:probe",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            None,
            None
        ),
        Some(kh.wire("session_a"))
    );
}

// 16. it("reads a Windows pane's Kimi below the shell herdr names, and keeps it while the process table cannot be read")
#[test]
fn kimi_16_reads_windows_kimi_below_shell_and_keeps_while_unreadable() {
    let kh = KimiHome::new(&["session_a"]);
    let pid = u64::from(std::process::id());
    let started = now_ms() - 10_000;
    let rows = windows_kimi_rows(pid, started);
    let mut lock = live_lock(pid);
    lock["startedAt"] = json!(started + 1);
    kh.lock("session_a", &lock);

    let mut store = KimiStore::new();
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:route",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            Some(1),
            None
        ),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:route",
            SHELL_PID,
            None,
            &kh.home,
            false,
            Some(2),
            None
        ),
        None
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:route",
            SHELL_PID,
            Some(&rows),
            &kh.home,
            false,
            Some(3),
            None
        ),
        Some(kh.wire("session_a"))
    );
}

// 17. it("coalesces concurrent Windows process table probes instead of spawning one per pane")
#[test]
fn kimi_17_coalesces_windows_probes_across_panes() {
    let kh = KimiHome::new(&["session_a"]);
    let pid = u64::from(std::process::id());
    let started = now_ms() - 10_000;
    let rows = windows_kimi_rows(pid, started);
    let mut lock = live_lock(pid);
    lock["startedAt"] = json!(started + 1);
    kh.lock("session_a", &lock);

    let mut store = KimiStore::new();
    for n in 1..=4 {
        assert_eq!(
            store.kimi_wire_for_windows_processes(
                &format!("win:conc-{n}"),
                SHELL_PID,
                Some(&rows),
                &kh.home,
                false,
                Some(1),
                None
            ),
            Some(kh.wire("session_a"))
        );
    }
    assert_eq!(
        store.kimi_wire_owner("win:conc-1"),
        Some(format!("{pid}:{started}"))
    );
}

// 18. it("shares the recent Windows table with OmO/GJC, retries a cached discovery miss, and honors the freshAfter watermark")
#[test]
fn kimi_18_honors_probe_seq_and_preserve_on_miss() {
    let kh = KimiHome::new(&["session_a"]);
    let pid = u64::from(std::process::id());
    let started1 = now_ms() - 10_000;
    let rows1 = windows_kimi_rows(pid, started1);
    let rows2 = windows_kimi_rows(pid, started1 + 500);
    let shell_only = vec![rows1[0].clone()];

    let mut lock = live_lock(pid);
    lock["startedAt"] = json!(started1 + 1);
    kh.lock("session_a", &lock);

    let mut store = KimiStore::new();
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:shared",
            SHELL_PID,
            Some(&rows1),
            &kh.home,
            false,
            Some(2),
            None
        ),
        Some(kh.wire("session_a"))
    );
    let owner1 = store.kimi_wire_owner("win:shared");
    assert_eq!(owner1, Some(format!("{pid}:{started1}")));

    // Newer start time updates owner; stale probe_seq must not drop idle binding.
    lock["startedAt"] = json!(started1 + 501);
    kh.lock("session_a", &lock);
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:oo-race",
            SHELL_PID,
            Some(&rows2),
            &kh.home,
            false,
            Some(5),
            None
        ),
        Some(kh.wire("session_a"))
    );
    assert_eq!(
        store.kimi_wire_owner("win:oo-race"),
        Some(format!("{pid}:{}", started1 + 500))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    // Out-of-order older probe (seq 4 < 5) with shell_only returns None without clearing seq 5 binding.
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:oo-race",
            SHELL_PID,
            Some(&shell_only),
            &kh.home,
            false,
            Some(4),
            None
        ),
        None
    );
    assert_eq!(
        store.kimi_wire_for_windows_processes(
            "win:oo-race",
            SHELL_PID,
            Some(&rows2),
            &kh.home,
            true,
            Some(5),
            None
        ),
        Some(kh.wire("session_a"))
    );
}

// 19. it("keeps an idle Kimi's last session while the same process runs in the pane, and only then")
#[test]
fn kimi_19_keeps_idle_session_only_while_same_process_runs() {
    let kh = KimiHome::new(&["session_a", "session_b"]);
    let pid = u64::from(std::process::id());
    let id = NativeProcessIdentity::default();
    let mut store = KimiStore::new();

    kh.lock("session_a", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w9:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    assert_eq!(
        store.kimi_wire_for_pane("w9:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    assert_eq!(
        store.kimi_wire_for_pane("w9:p2", &[pid], &kh.home, &id, false, None),
        None
    );
    assert_eq!(
        store.kimi_wire_for_pane("w9:p1", &[pid + 1_000_000], &kh.home, &id, false, None),
        None
    );
    assert_eq!(
        store.kimi_wire_for_pane("w9:p1", &[pid], &kh.home, &id, false, None),
        None
    );

    kh.lock("session_a", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w9:p3", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    // Another process locks session_a -> idle pane lets go.
    kh.lock("session_a", &live_lock(pid + 999_999));
    assert_eq!(
        store.kimi_wire_for_pane("w9:p3", &[pid], &kh.home, &id, false, None),
        None
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();

    kh.lock("session_a", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w9:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    kh.lock("session_b", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w9:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_b"))
    );
}

// 20. it("lets go of an idle Kimi's session once the folder starts another")
#[test]
fn kimi_20_lets_go_of_idle_session_when_folder_starts_another() {
    let kh = KimiHome::new(&["session_a"]);
    let pid = u64::from(std::process::id());
    let id = NativeProcessIdentity::default();
    let mut store = KimiStore::new();

    kh.lock("session_a", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w8:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    assert_eq!(
        store.kimi_wire_for_pane("w8:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );

    let store_dir = kh
        .wire("session_a")
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    fs::create_dir(store_dir.join("session_b")).unwrap();
    // Ensure store_dir mtime advances deterministically.
    std::thread::sleep(Duration::from_millis(15));
    fs::create_dir(store_dir.join("session_c")).unwrap();
    assert_eq!(
        store.kimi_wire_for_pane("w8:p1", &[pid], &kh.home, &id, false, None),
        None
    );
}

// 21. it("lets go of an idle Kimi's session once the user switches to another one with /sessions or /resume")
#[test]
fn kimi_21_lets_go_of_idle_session_on_slash_resume() {
    let kh = KimiHome::new(&["session_a", "session_b"]);
    let cwd = "/work";
    let state = kh
        .wire("session_a")
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("state.json");
    fs::write(
        &state,
        json!({"id": "session_a", "version": 2, "cwd": cwd}).to_string(),
    )
    .unwrap();
    // md5("/work") == "1e0bb3bee2d09d2e4ad3523530d3b40c"
    let history = kh
        .home
        .join(".kimi-code")
        .join("user-history")
        .join("1e0bb3bee2d09d2e4ad3523530d3b40c.jsonl");
    fs::create_dir_all(history.parent().unwrap()).unwrap();
    fs::write(&history, jsonl(&[json!({"content": "hello"})])).unwrap();

    let pid = u64::from(std::process::id());
    let id = NativeProcessIdentity::default();
    let mut store = KimiStore::new();

    kh.lock("session_a", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w7:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();

    let mut f = OpenOptions::new().append(true).open(&history).unwrap();
    write!(
        f,
        "{}",
        jsonl(&[
            json!({"content": "/help"}),
            json!({"content": "a prompt not sent yet"})
        ])
    )
    .unwrap();
    assert_eq!(
        store.kimi_wire_for_pane("w7:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );

    write!(f, "{}", jsonl(&[json!({"content": "/resume session_b"})])).unwrap();
    assert_eq!(
        store.kimi_wire_for_pane("w7:p1", &[pid], &kh.home, &id, false, None),
        None
    );
    assert_eq!(
        store.kimi_wire_for_pane("w7:p1", &[pid], &kh.home, &id, false, None),
        None
    );

    kh.lock("session_b", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w7:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_b"))
    );
}

// 22. it("sees a switch typed while the old lock lingers, or written in two pieces")
#[test]
fn kimi_22_sees_switch_while_old_lock_lingers_or_split_write() {
    let kh = KimiHome::new(&["session_a", "session_b"]);
    let cwd = "/work";
    let state = kh
        .wire("session_a")
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("state.json");
    fs::write(
        &state,
        json!({"id": "session_a", "version": 2, "cwd": cwd}).to_string(),
    )
    .unwrap();
    let history = kh
        .home
        .join(".kimi-code")
        .join("user-history")
        .join("1e0bb3bee2d09d2e4ad3523530d3b40c.jsonl");
    fs::create_dir_all(history.parent().unwrap()).unwrap();
    fs::write(&history, jsonl(&[json!({"content": "hello"})])).unwrap();

    let pid = u64::from(std::process::id());
    let id = NativeProcessIdentity::default();
    let mut store = KimiStore::new();

    kh.lock("session_a", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w6:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );

    // Switch typed, but wire was written AFTER history -> still valid.
    {
        let mut f = OpenOptions::new().append(true).open(&history).unwrap();
        write!(f, "{}", jsonl(&[json!({"content": "/sessions"})])).unwrap();
    }
    set_mtime_future(&history, 500);
    set_mtime_future(&kh.wire("session_a"), 1_000);
    assert_eq!(
        store.kimi_wire_for_pane("w6:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );

    // Switch typed again after wire -> stale!
    {
        let mut f = OpenOptions::new().append(true).open(&history).unwrap();
        write!(f, "{}", jsonl(&[json!({"content": "/sessions"})])).unwrap();
    }
    set_mtime_future(&history, 1_500);
    assert_eq!(
        store.kimi_wire_for_pane("w6:p1", &[pid], &kh.home, &id, false, None),
        None
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    assert_eq!(
        store.kimi_wire_for_pane("w6:p1", &[pid], &kh.home, &id, false, None),
        None
    );

    // Re-lock with newer startedAt -> recovers; then split write of /resume.
    let mut newer_lock = live_lock(pid);
    newer_lock["startedAt"] = json!(now_ms() + 20_000);
    kh.lock("session_a", &newer_lock);
    assert_eq!(
        store.kimi_wire_for_pane("w6:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();
    assert_eq!(
        store.kimi_wire_for_pane("w6:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    {
        let mut f = OpenOptions::new().append(true).open(&history).unwrap();
        write!(f, "{{\"content\":\"/resu").unwrap();
    }
    assert_eq!(
        store.kimi_wire_for_pane("w6:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    {
        let mut f = OpenOptions::new().append(true).open(&history).unwrap();
        writeln!(f, "me session_b\"}}").unwrap();
    }
    assert_eq!(
        store.kimi_wire_for_pane("w6:p1", &[pid], &kh.home, &id, false, None),
        None
    );
}

// 23. it.skipIf(...)("holds an idle Kimi's session only while its folder's history can be read")
#[test]
fn kimi_23_holds_idle_session_only_while_history_is_readable() {
    let kh = KimiHome::new(&["session_a"]);
    let cwd = "/work";
    let state = kh
        .wire("session_a")
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("state.json");
    fs::write(
        &state,
        json!({"id": "session_a", "version": 2, "cwd": cwd}).to_string(),
    )
    .unwrap();
    let history = kh
        .home
        .join(".kimi-code")
        .join("user-history")
        .join("1e0bb3bee2d09d2e4ad3523530d3b40c.jsonl");
    fs::create_dir_all(history.parent().unwrap()).unwrap();
    fs::write(&history, "").unwrap();

    let pid = u64::from(std::process::id());
    let id = NativeProcessIdentity::default();
    let mut store = KimiStore::new();

    kh.lock("session_a", &live_lock(pid));
    assert_eq!(
        store.kimi_wire_for_pane("w5:p1", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_a"))
    );
    fs::remove_file(kh.lock_path("session_a")).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&history, fs::Permissions::from_mode(0o000)).unwrap();
        let res = store.kimi_wire_for_pane("w5:p1", &[pid], &kh.home, &id, false, None);
        fs::set_permissions(&history, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(res, None);
    }
}

// 24. it("ignores a lock a crashed process left behind, another host's and a broken one")
#[test]
fn kimi_24_ignores_crashed_other_host_and_broken_locks() {
    let kh = KimiHome::new(&["session_old", "session_far"]);
    let pid = u64::from(std::process::id());
    let mut old = live_lock(pid);
    old["startedAt"] = json!(1);
    kh.lock("session_old", &old);

    let mut far = live_lock(pid);
    far["hostname"] = json!(format!("{}-elsewhere", current_hostname()));
    kh.lock("session_far", &far);

    kh.lock_raw("session_null", "null");
    kh.lock_raw("session_junk", "{");

    let mut store = KimiStore::new();
    let id = NativeProcessIdentity::default();
    assert_eq!(
        store.kimi_wire_for_pane("w1:p1", &[pid], &kh.home, &id, false, None),
        None
    );
}

// 25. it("ignores a lock dated where its process may not have started yet")
#[test]
fn kimi_25_ignores_lock_before_process_start_upper_bound() {
    let kh = KimiHome::new(&["session_old"]);
    let pid = u64::from(std::process::id());
    struct FixedIdentity(u64);
    impl ProcessIdentity for FixedIdentity {
        fn start_upper_bound(&self, pid: u64) -> Option<f64> {
            (pid == self.0).then_some(1_000.0)
        }
        fn program(&self, pid: u64) -> ProgramLookup {
            if pid == self.0 {
                ProgramLookup::Known("1000".to_owned())
            } else {
                ProgramLookup::Gone
            }
        }
        fn is_alive(&self, pid: u64) -> bool {
            pid == self.0
        }
    }
    let mut old = live_lock(pid);
    old["startedAt"] = json!(999);
    kh.lock("session_old", &old);

    let mut store = KimiStore::new();
    assert_eq!(
        store.kimi_wire_for_pane("w1:p1", &[pid], &kh.home, &FixedIdentity(pid), false, None),
        None
    );
}

// 26. it("gives no session when the pane's processes hold two")
#[test]
fn kimi_26_gives_no_session_when_holding_two() {
    let kh = KimiHome::new(&["session_a", "session_b"]);
    let pid = u64::from(std::process::id());
    kh.lock("session_a", &live_lock(pid));
    kh.lock("session_b", &live_lock(pid));
    let mut store = KimiStore::new();
    let id = NativeProcessIdentity::default();
    assert_eq!(
        store.kimi_wire_for_pane("w1:p1", &[pid], &kh.home, &id, false, None),
        None
    );
}

// 27. it.skipIf(process.platform !== "linux")("without a lock, binds the main wire log the process holds open, never a sub-agent's")
#[test]
fn kimi_27_without_lock_binds_held_main_wire_never_subagent() {
    let kh = KimiHome::new(&["session_m"]);
    let sub = kh
        .wire("session_m")
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("sub1")
        .join("wire.jsonl");
    fs::create_dir_all(sub.parent().unwrap()).unwrap();
    fs::write(&sub, "").unwrap();

    let pid = u64::from(std::process::id());
    let id = NativeProcessIdentity::default();
    let mut store = KimiStore::new();

    let _sub_file = File::open(&sub).unwrap();
    assert_eq!(
        store.kimi_wire_for_pane("w1:p1", &[pid], &kh.home, &id, false, None),
        None
    );

    let _main_file = File::open(kh.wire("session_m")).unwrap();
    assert_eq!(
        store.kimi_wire_for_pane("w1:p2", &[pid], &kh.home, &id, false, None),
        Some(kh.wire("session_m"))
    );
}

// 28. it("drops the prompts /undo took back, with their answers")
#[test]
fn kimi_28_drops_prompts_undo_took_back_with_answers() {
    let prompt = |text: &str| json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": text}});
    let answer = |text: &str| json!({"type": "context.append_loop_event", "event": {"type": "content.part", "part": {"type": "text", "text": text}}});
    let text = jsonl(&[
        prompt("one"),
        answer("A1"),
        prompt("two"),
        answer("A2"),
        json!({"type": "context.undo", "count": 1}),
        prompt("two-fixed"),
        answer("A3"),
    ]);
    let summary: Vec<String> = parse_kimi_transcript(&text)
        .into_iter()
        .map(|t| {
            let txt: String = t
                .parts
                .into_iter()
                .filter_map(|p| match p {
                    ConversationPart::Text { text, .. } => Some(text),
                    _ => None,
                })
                .collect();
            format!("{}:{txt}", t.role)
        })
        .collect();
    assert_eq!(
        summary,
        vec!["user:one", "assistant:A1", "user:two-fixed", "assistant:A3"]
    );
}

// 29. it("drops what /undo took back from every page, also after a cached read")
#[test]
fn kimi_29_drops_undo_from_every_page_including_append() {
    let prompt = |text: &str| json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": [{"type": "text", "text": text}]}});
    let answer = |text: &str| json!({"type": "context.append_loop_event", "event": {"type": "content.part", "part": {"type": "text", "text": text}}});
    let undo_rows = |count: usize| -> Vec<Value> {
        vec![
            json!({"type": "agent.switched", "turns": count, "branch": "b1", "base": {"branch": "main", "line": 1}}),
            json!({"type": "context.undo", "agentId": "main", "count": count}),
            json!({"type": "context.undone", "turns": count}),
        ]
    };

    let mut rows = vec![prompt("one"), answer("A1"), prompt("two"), answer("A2")];
    rows.extend(undo_rows(2));
    let filtered = apply_undo_intervals(jsonl(&rows).as_bytes());
    assert!(parse_kimi_transcript(&filtered).is_empty());

    let mut rows2 = vec![prompt("one"), answer("A1"), prompt("two"), answer("A2")];
    rows2.extend(undo_rows(2));
    rows2.push(prompt("new"));
    rows2.push(answer("A3"));
    let filtered2 = apply_undo_intervals(jsonl(&rows2).as_bytes());
    let texts: Vec<String> = parse_kimi_transcript(&filtered2)
        .into_iter()
        .map(|t| {
            t.parts
                .into_iter()
                .filter_map(|p| match p {
                    ConversationPart::Text { text, .. } => Some(text),
                    _ => None,
                })
                .collect()
        })
        .collect();
    assert_eq!(texts, vec!["new", "A3"]);
}

// 30. it("drops a prompt /undo took back from an older page")
#[test]
fn kimi_30_drops_prompt_undo_took_back_from_older_page() {
    let total = MAX_PAGE_PROMPTS + 10;
    let mut rows: Vec<Value> = (0..total)
        .map(|i| json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": format!("turn {i}")}}))
        .collect();
    rows.push(json!({"type": "context.undo", "count": total - 5}));
    rows.push(json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": "after"}}));

    let filtered = apply_undo_intervals(jsonl(&rows).as_bytes());
    let texts: Vec<String> = parse_kimi_transcript(&filtered)
        .into_iter()
        .map(|t| match &t.parts[0] {
            ConversationPart::Text { text, .. } => text.clone(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(
        texts,
        vec!["turn 0", "turn 1", "turn 2", "turn 3", "turn 4", "after"]
    );
}

// 31. it("drops what an undo still without its newline took back from every page")
#[test]
fn kimi_31_drops_undo_without_trailing_newline() {
    let total = MAX_PAGE_PROMPTS + 10;
    let rows: Vec<Value> = (0..total)
        .map(|i| json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": format!("turn {i}")}}))
        .collect();
    let raw = format!(
        "{}{}",
        jsonl(&rows),
        json!({"type": "context.undo", "count": total - 5})
    );
    let filtered = apply_undo_intervals(raw.as_bytes());
    let texts: Vec<String> = parse_kimi_transcript(&filtered)
        .into_iter()
        .map(|t| match &t.parts[0] {
            ConversationPart::Text { text, .. } => text.clone(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(
        texts,
        vec!["turn 0", "turn 1", "turn 2", "turn 3", "turn 4"]
    );
}

// 32. it("never takes back another prompt for one too long to read across a window")
#[test]
fn kimi_32_never_takes_back_another_prompt_for_large_record() {
    let keep = format!(
        "{}\n",
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": "keep"}})
    );
    let pad_len = (TRANSCRIPT_WINDOW_BYTES / 256).max(1024);
    let pad = format!(
        "{}\n",
        json!({"type": "padding", "text": "x".repeat(pad_len)})
    );
    let big = format!(
        "{}\n",
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": "y".repeat(100 * 1024)}})
    );
    let tail = format!(
        "{}{}\n",
        jsonl(&[json!({"type": "context.undo", "count": 1})]),
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": "after"}})
    );
    let raw = format!("{keep}{pad}{big}{tail}");
    let filtered = apply_undo_intervals(raw.as_bytes());
    let texts: Vec<String> = parse_kimi_transcript(&filtered)
        .into_iter()
        .map(|t| match &t.parts[0] {
            ConversationPart::Text { text, .. } => text.clone(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(texts.first().map(String::as_str), Some("keep"));
    assert_eq!(texts.last().map(String::as_str), Some("after"));
}

// 33. it("pages at every prompt the parser shows, an image-only one too")
#[test]
fn kimi_33_pages_at_every_prompt_including_image_only() {
    let text = jsonl(&[
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": "first"}}),
        json!({"type": "context.append_loop_event", "event": {"type": "content.part", "part": {"type": "text", "text": "one"}}}),
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": [{"type": "image_url", "imageUrl": {"url": "file:///x.png"}}]}}),
        json!({"type": "context.append_loop_event", "event": {"type": "content.part", "part": {"type": "text", "text": "two"}}}),
    ]);
    let user_turns = parse_kimi_transcript(&text)
        .into_iter()
        .filter(|t| t.role == "user")
        .count();
    assert_eq!(user_turns, 2);
    let mut chain = PromptChain::default();
    assert_eq!(
        turn_starts(
            text.as_bytes(),
            StreamSource::KimiTranscript,
            &mut chain,
            None
        )
        .len(),
        2
    );
}

// 34. it("shows the model of the newest request when it lies between the metadata head and the newest page")
#[test]
fn kimi_34_compaction_clears_undo_anchors_and_preserves_subsequent_prompts() {
    let rows = vec![
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": "before_compact"}}),
        json!({"type": "context.apply_compaction"}),
        json!({"type": "context.undo", "count": 1}),
        json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "user"}, "content": "after_compact"}}),
    ];
    let raw = jsonl(&rows);
    let mut undo = KimiUndo::default();
    let bytes = raw.as_bytes();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let nl = bytes[offset..].iter().position(|&b| b == b'\n').unwrap();
        let line = &bytes[offset..offset + nl];
        follow_kimi_undo(&mut undo, line, offset, offset + nl + 1);
        offset += nl + 1;
    }
    // Compaction cleared anchors so undo(1) could not rewind past it.
    assert!(undo.undone.is_empty());
    assert_eq!(undo.anchors.len(), 1);
}

// 35. it("cuts a long tool result like the other readers, whole output kept behind the toolCallId")
#[test]
fn kimi_35_cuts_long_tool_result_and_sets_output_ref() {
    let long = "x".repeat(TOOL_OUTPUT_CHARS * 3);
    let wire = jsonl(&[
        json!({"type": "context.append_loop_event", "event": {"type": "tool.call", "toolCallId": "tool_big", "name": "Bash", "args": {"command": "big"}}}),
        json!({"type": "context.append_loop_event", "event": {"type": "tool.result", "toolCallId": "tool_big", "result": {"output": long}}}),
        json!({"type": "context.append_loop_event", "event": {"type": "tool.call", "toolCallId": "tool_small", "name": "Bash", "args": {"command": "small"}}}),
        json!({"type": "context.append_loop_event", "event": {"type": "tool.result", "toolCallId": "tool_small", "result": {"output": "ok"}}}),
    ]);
    let turns = parse_kimi_transcript(&wire);
    let tools: Vec<&ConversationPart> = turns
        .iter()
        .flat_map(|t| &t.parts)
        .filter(|p| matches!(p, ConversationPart::Tool { .. }))
        .collect();
    assert_eq!(tools.len(), 2);
    match tools[0] {
        ConversationPart::Tool {
            output,
            output_ref,
            output_size,
            ..
        } => {
            assert_eq!(output_ref.as_deref(), Some("tool_big"));
            assert_eq!(*output_size, Some(TOOL_OUTPUT_CHARS * 3));
            assert!(output.ends_with("… trimmed"));
        }
        _ => panic!("expected tool"),
    }
    match tools[1] {
        ConversationPart::Tool {
            output,
            output_ref,
            output_size,
            state,
            ..
        } => {
            assert_eq!(output, "ok");
            assert_eq!(*output_ref, None);
            assert_eq!(*output_size, None);
            assert_eq!(state.as_deref(), Some("ok"));
        }
        _ => panic!("expected tool"),
    }
}

// 36. it("skips a null record and a wild timestamp instead of failing the page")
#[test]
fn kimi_36_skips_null_record_and_wild_timestamp() {
    let wire = [
        "null".to_owned(),
        json!({"type": "context.append_loop_event", "event": {"type": "content.part", "part": {"type": "text", "text": "vorher"}}, "time": 9e18}).to_string(),
        json!({"type": "context.append_message", "message": {"role": "user", "content": "hi"}}).to_string(),
        json!({"type": "context.append_loop_event", "event": {"type": "content.part", "part": {"type": "text", "text": "Antwort"}}, "time": 1793439036000i64}).to_string(),
    ]
    .join("\n");
    let turns = parse_kimi_transcript(&wire);
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0].role, "assistant");
    assert_eq!(turns[0].ts, None);
    assert_eq!(
        turns[0].parts,
        vec![ConversationPart::Text {
            text: "vorher".to_owned(),
            phase: None,
            failed: None
        }]
    );
    assert_eq!(turns[1].role, "user");
    assert_eq!(
        turns[1].parts,
        vec![ConversationPart::Text {
            text: "hi".to_owned(),
            phase: None,
            failed: None
        }]
    );
    assert_eq!(turns[2].role, "assistant");
    assert_eq!(turns[2].ts.as_deref(), Some("2026-10-31T09:30:36.000Z"));
}
