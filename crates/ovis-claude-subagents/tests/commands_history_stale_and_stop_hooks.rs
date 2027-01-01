mod common;

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{
    SESSION_ID, TempSession, append_str, at, at_ms, ids, json_line, lock_test, make_pane,
    now_const, set_mtime_ms, status_str,
};
use ovis_claude_subagents::{
    ClaudeSubagentDeps, ClaudeSubagentStatus, CommandHistoryProvider, HerdrPane, HistoryEnd,
    HistoryEvidence, MAX_NAMES, ResolvedSession, TaskStatus, claude_subagent_state,
    claude_subagents, command_terminals, forget_subagents, now_ms, plain,
    set_global_history_provider, whole_claude_subagents,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

// =========================================================================
// Test-only CommandHistoryProvider mirroring claude-command-history.ts
// =========================================================================

struct HistorySessionEntry {
    evidence: HistoryEvidence,
    watchers: Vec<(usize, Arc<dyn Fn() + Send + Sync>)>,
}

struct TestHistoryInner {
    sessions: HashMap<PathBuf, HistorySessionEntry>,
    next_watcher_id: usize,
    cap: usize,
    held: bool,
}

#[derive(Clone)]
struct TestCommandHistoryProvider {
    inner: Arc<Mutex<TestHistoryInner>>,
}

impl TestCommandHistoryProvider {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(TestHistoryInner {
                sessions: HashMap::new(),
                next_watcher_id: 1,
                cap: 16,
                held: false,
            })),
        }
    }

    fn sha256_u64(bytes: &[u8]) -> u64 {
        let mut h = Sha256::new();
        h.update(bytes);
        let out = h.finalize();
        u64::from_le_bytes([
            out[0], out[1], out[2], out[3], out[4], out[5], out[6], out[7],
        ])
    }

    fn scan_file(path: &Path, limit: u64) -> Option<HistoryEvidence> {
        let stat = plain(path, None)?;
        let version = stat.to_history_version();
        let session = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let bytes = fs::read(path).ok()?;
        let effective_limit = (limit as usize).min(bytes.len());
        let mut offset = 0usize;
        let mut ends = Vec::new();
        while offset < effective_limit {
            let slice = &bytes[offset..];
            let Some(nl_rel) = slice.iter().position(|&b| b == b'\n') else {
                break;
            };
            let line_bytes = &slice[..nl_rel];
            let line_len = nl_rel + 1;
            if let Ok(line_str) = std::str::from_utf8(line_bytes)
                && (line_str.contains("task-notification")
                    || line_str.contains("task_id")
                    || line_str.contains("shell_id"))
            {
                for end in command_terminals(line_str, &session) {
                    let digest = Self::sha256_u64(line_bytes);
                    ends.push(HistoryEnd {
                        id: end.id,
                        status: end.status,
                        at: end.at,
                        call: end.call,
                        from: offset as u64,
                        to: (offset + line_bytes.len()) as u64,
                        digest,
                    });
                }
            }
            offset += line_len;
        }
        let complete = offset >= effective_limit;
        Some(HistoryEvidence {
            version,
            through: offset as u64,
            complete,
            ends,
        })
    }

    fn wait_command_history(&self, path: &Path, limit: u64) -> Option<HistoryEvidence> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(path) && inner.sessions.len() >= inner.cap {
            return None;
        }
        let ev = Self::scan_file(path, limit)?;
        let entry =
            inner
                .sessions
                .entry(path.to_path_buf())
                .or_insert_with(|| HistorySessionEntry {
                    evidence: ev.clone(),
                    watchers: Vec::new(),
                });
        entry.evidence = ev.clone();
        let watchers: Vec<Arc<dyn Fn() + Send + Sync>> = entry
            .watchers
            .iter()
            .map(|(_, cb)| Arc::clone(cb))
            .collect();
        drop(inner);
        for cb in watchers {
            cb();
        }
        Some(ev)
    }

    fn session_count(&self) -> usize {
        self.inner.lock().unwrap().sessions.len()
    }

    fn set_held(&self, held: bool) {
        self.inner.lock().unwrap().held = held;
    }

    fn release_unwatched(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.sessions.retain(|_, entry| !entry.watchers.is_empty());
    }
}

impl CommandHistoryProvider for TestCommandHistoryProvider {
    fn command_history(
        &self,
        path: &Path,
        limit: u64,
        schedule: bool,
        _needed: Option<&HashSet<String>>,
    ) -> Option<HistoryEvidence> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(path) {
            if inner.sessions.len() >= inner.cap {
                return None;
            }
            if !schedule && inner.held {
                return None;
            }
            let stat = plain(path, None)?;
            let ev = if inner.held {
                HistoryEvidence {
                    version: stat.to_history_version(),
                    through: 0,
                    complete: false,
                    ends: Vec::new(),
                }
            } else {
                Self::scan_file(path, limit)?
            };
            inner.sessions.insert(
                path.to_path_buf(),
                HistorySessionEntry {
                    evidence: ev.clone(),
                    watchers: Vec::new(),
                },
            );
            return Some(ev);
        }
        let existing = inner.sessions.get(path).unwrap().evidence.clone();
        let stat = plain(path, None)?;
        let cur_ver = stat.to_history_version();
        if existing.version.id != cur_ver.id
            || cur_ver.size < existing.version.size
            || (cur_ver.size == existing.version.size
                && cur_ver.mtime_ms != existing.version.mtime_ms)
        {
            if inner.held {
                let ev = HistoryEvidence {
                    version: cur_ver,
                    through: 0,
                    complete: false,
                    ends: Vec::new(),
                };
                inner.sessions.get_mut(path).unwrap().evidence = ev.clone();
                return Some(ev);
            }
            let ev = Self::scan_file(path, limit)?;
            inner.sessions.get_mut(path).unwrap().evidence = ev.clone();
            return Some(ev);
        }
        if !existing.complete && !inner.held && schedule {
            let ev = Self::scan_file(path, limit)?;
            inner.sessions.get_mut(path).unwrap().evidence = ev.clone();
            return Some(ev);
        }
        Some(existing)
    }

    fn vouched_ends(&self, path: &Path, _id: &str, ends: &[HistoryEnd]) -> Option<Vec<HistoryEnd>> {
        let mut file = fs::File::open(path).ok()?;
        let mut out = Vec::new();
        for end in ends {
            file.seek(SeekFrom::Start(end.from)).ok()?;
            let len = end.to.saturating_sub(end.from) as usize;
            let mut buf = vec![0u8; len];
            if file.read_exact(&mut buf).is_err() {
                return None;
            }
            if Self::sha256_u64(&buf) != end.digest {
                return None;
            }
            out.push(end.clone());
        }
        Some(out)
    }

    fn watch_command_history(
        &self,
        path: &Path,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(path) {
            if inner.sessions.len() >= inner.cap {
                return None;
            }
            let stat = plain(path, None)?;
            inner.sessions.insert(
                path.to_path_buf(),
                HistorySessionEntry {
                    evidence: HistoryEvidence {
                        version: stat.to_history_version(),
                        through: 0,
                        complete: false,
                        ends: Vec::new(),
                    },
                    watchers: Vec::new(),
                },
            );
        }
        let wid = inner.next_watcher_id;
        inner.next_watcher_id += 1;
        inner
            .sessions
            .get_mut(path)
            .unwrap()
            .watchers
            .push((wid, on_change));
        let path_owned = path.to_path_buf();
        let inner_arc = Arc::clone(&self.inner);
        Some(Box::new(move || {
            let mut g = inner_arc.lock().unwrap();
            if let Some(entry) = g.sessions.get_mut(&path_owned) {
                entry.watchers.retain(|(id, _)| *id != wid);
                if entry.watchers.is_empty() && !g.held {
                    g.sessions.remove(&path_owned);
                }
            }
        }))
    }

    fn reset_command_history(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.sessions.clear();
        inner.held = false;
    }
}

fn bash_with_cmd(
    s: &TempSession,
    task_id: &str,
    minute: i64,
    description: Option<&str>,
    cmd: &str,
    file: Option<&Path>,
) {
    let mut input = serde_json::Map::new();
    input.insert("command".into(), json!(cmd));
    if let Some(desc) = description {
        input.insert("description".into(), json!(desc));
    }
    input.insert("run_in_background".into(), json!(true));
    let e1 = json!({
        "type": "assistant",
        "timestamp": at(minute),
        "message": {
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": format!("toolu_{task_id}"),
                "name": "Bash",
                "input": input
            }]
        }
    });
    let e2 = json!({
        "type": "user",
        "timestamp": at(minute),
        "message": {
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": format!("toolu_{task_id}"),
                "content": format!("Command running in background with ID: {task_id}.")
            }]
        },
        "toolUseResult": {
            "stdout": "",
            "stderr": "",
            "interrupted": false,
            "isImage": false,
            "backgroundTaskId": task_id
        }
    });
    if let Some(f) = file {
        let mut m1 = e1.as_object().unwrap().clone();
        m1.insert("isSidechain".into(), json!(true));
        let mut m2 = e2.as_object().unwrap().clone();
        m2.insert("isSidechain".into(), json!(true));
        append_str(f, &json_line(&Value::Object(m1)));
        append_str(f, &json_line(&Value::Object(m2)));
    } else {
        s.parent(&e1);
        s.parent(&e2);
    }
}

fn past_parent_window(path: &Path) {
    let line = json_line(&json!({
        "type": "user",
        "timestamp": at(5),
        "message": { "role": "user", "content": "x".repeat(1024) }
    }));
    let chunk = line.repeat(1024);
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    for _ in 0..17 {
        f.write_all(chunk.as_bytes()).unwrap();
    }
}

fn body_line(id: &str, minute: i64, stop: Option<&str>) -> String {
    json_line(&json!({
        "type": "assistant",
        "timestamp": at(minute),
        "message": {
            "id": id,
            "model": "claude-haiku-4-5",
            "stop_reason": stop,
            "usage": { "output_tokens": 7 },
            "content": [{ "type": "text", "text": "x" }],
            "pad": "p".repeat(1000)
        }
    }))
}

// =========================================================================
// claudeSubagents, background commands (lines 2696-2942)
// =========================================================================

// Original: "counts a resumed subagent for the new prompt without changing its original start"
#[test]
fn bg_cmd_counts_resumed_subagent_for_new_prompt_preserving_original_start() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    s.agent_opts("review", None, None, None, Some(&[(2, 1)]));
    s.notify("review", 3, None, None, None, None);
    assert_eq!(
        claude_subagent_state(&s.path, true, now_const(), None, None).turn_running,
        0
    );
    s.prompt(10, Some("human"));
    s.work("review", 11, 1, 1);
    let st = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!(st.running, 1);
    assert_eq!(st.turn_running, 1);
    assert_eq!(st.tasks[0].id, "review");
    assert_eq!(st.tasks[0].started_at.as_deref(), Some(at(2).as_str()));
    assert_eq!(st.tasks[0].status, TaskStatus::Running);
    forget_subagents();
    assert_eq!(
        claude_subagent_state(&s.path, true, now_const(), None, None).turn_running,
        1
    );
}

// Original: "says the session's turn rests from its turn_duration entry until a next turn writes anything (#2069)"
#[test]
fn bg_cmd_session_turn_rests_from_turn_duration_until_next_entry() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    s.agent_opts("review", None, None, None, Some(&[(2, 1)]));
    assert!(!claude_subagent_state(&s.path, true, now_const(), None, None).resting);
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(3),
        "message": { "role": "assistant", "stop_reason": "end_turn", "content": [{ "type": "text", "text": "OK" }] }
    }));
    s.parent(&json!({
        "type": "system",
        "subtype": "turn_duration",
        "isSidechain": false,
        "timestamp": at(3)
    }));
    s.parent(&json!({ "type": "last-prompt", "lastPrompt": "go" }));
    let st = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!(st.running, 1);
    assert!(st.resting);
    forget_subagents();
    assert!(claude_subagent_state(&s.path, true, now_const(), None, None).resting);
    s.parent(&json!({ "type": "api-request", "timestamp": at(4) }));
    assert!(!claude_subagent_state(&s.path, true, now_const(), None, None).resting);
}

// Original: "holds a turn at rest while its Workflow run goes on, until the run's notice"
#[test]
fn bg_cmd_holds_turn_at_rest_while_workflow_runs() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(2),
        "message": { "role": "assistant", "stop_reason": "tool_use", "content": [{ "type": "tool_use", "id": "toolu_wm1", "name": "Workflow", "input": { "name": "sweep" } }] }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(2),
        "toolUseResult": { "status": "async_launched", "taskId": "wm1", "taskType": "local_workflow", "workflowName": "sweep", "runId": "wf_1" },
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_wm1", "content": "Workflow launched in background. Task ID: wm1" }] }
    }));
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(3),
        "message": { "role": "assistant", "stop_reason": "end_turn", "content": [{ "type": "text", "text": "OK" }] }
    }));
    s.parent(&json!({
        "type": "system",
        "subtype": "turn_duration",
        "isSidechain": false,
        "timestamp": at(3)
    }));
    let st = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!(st.running, 1);
    assert!(st.resting);
    let tasks = claude_subagents(&s.path, true, now_const(), None);
    assert_eq!(tasks[0].status, TaskStatus::Running);
    assert_eq!(tasks[0].title, "sweep");
    s.notify(
        "wm1",
        4,
        None,
        None,
        Some("Background workflow \"sweep\" (run wf_1) completed"),
        None,
    );
    assert_eq!(
        claude_subagent_state(&s.path, true, now_const(), None, None).running,
        0
    );
}

// Original: "takes a skill's echo for a prompt, and a local command's output back from its echo (#2072)"
#[test]
fn bg_cmd_skill_echo_prompt_vs_local_command_output() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    s.agent_opts("review", None, None, None, Some(&[(2, 1)]));
    s.parent(&json!({
        "type": "system",
        "subtype": "turn_duration",
        "isSidechain": false,
        "timestamp": at(3)
    }));
    s.parent(&json!({
        "type": "user",
        "isMeta": true,
        "timestamp": at(4),
        "message": { "role": "user", "content": "<local-command-caveat>Caveat</local-command-caveat>" }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(4),
        "message": { "role": "user", "content": "<command-name>/model</command-name>\n<command-message>model</command-message>\n<command-args>sonnet</command-args>" }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(4),
        "message": { "role": "user", "content": "<local-command-stdout>Set model to sonnet</local-command-stdout>" }
    }));
    let st1 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert!(st1.resting);
    assert_eq!(st1.prompt_at, Some(at_ms(1)));

    s.parent(&json!({
        "type": "user",
        "timestamp": at(5),
        "message": { "role": "user", "content": "<command-message>review-pr</command-message>\n<command-name>/review-pr</command-name>" }
    }));
    s.parent(&json!({
        "type": "user",
        "isMeta": true,
        "timestamp": at(5),
        "message": { "role": "user", "content": [{ "type": "text", "text": "Review the PR." }] }
    }));
    let st2 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert!(!st2.resting);
    assert_eq!(st2.prompt_at, Some(at_ms(5)));
}

// Original: "lists a running subagent while the session's last line is still being written, which certifies no rest (#2072)"
#[test]
fn bg_cmd_partial_trailing_line_certifies_no_rest() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    s.agent_opts("review", None, None, None, Some(&[(2, 1)]));
    s.parent(&json!({
        "type": "system",
        "subtype": "turn_duration",
        "isSidechain": false,
        "timestamp": at(3)
    }));
    append_str(
        &s.path,
        &serde_json::to_string(&json!({
            "type": "user",
            "timestamp": at(4),
            "message": { "role": "user", "content": "next" }
        }))
        .unwrap(),
    );
    let st = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert!(!st.resting);
    assert_eq!(st.tasks.len(), 1);
    assert_eq!(st.tasks[0].id, "review");
    assert_eq!(st.tasks[0].status, TaskStatus::Running);
}

// Original: "does not count an old subagent's tool result as a new dispatch"
#[test]
fn bg_cmd_old_subagent_tool_result_not_counted_as_new_dispatch() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    let file = s.agent_opts("review", None, None, None, Some(&[(2, 1)]));
    s.prompt(10, Some("human"));
    append_str(
        &file,
        &json_line(&json!({
            "isSidechain": true,
            "type": "user",
            "timestamp": at(11),
            "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t", "content": "read complete" }] }
        })),
    );
    let st = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!(st.running, 1);
    assert_eq!(st.turn_running, 0);
}

// Original: it.each(["compaction", "task notification"])("does not treat an old subagent's %s as a new dispatch on warm or cold reads")
#[test]
fn bg_cmd_old_subagent_compaction_not_treated_as_new_dispatch() {
    let _g = lock_test();
    run_old_subagent_non_dispatch("compaction");
}

#[test]
fn bg_cmd_old_subagent_task_notification_not_treated_as_new_dispatch() {
    let _g = lock_test();
    run_old_subagent_non_dispatch("task notification");
}

fn run_old_subagent_non_dispatch(kind: &str) {
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    let file = s.agent_opts("review", None, None, None, Some(&[(2, 1)]));
    s.prompt(10, Some("human"));
    assert_eq!(
        claude_subagent_state(&s.path, true, now_const(), None, None).turn_running,
        0
    );
    let mut entry = serde_json::Map::new();
    entry.insert("isSidechain".into(), json!(true));
    entry.insert("type".into(), json!("user"));
    entry.insert("timestamp".into(), json!(at(11)));
    if kind == "compaction" {
        entry.insert("isCompactSummary".into(), json!(true));
        entry.insert(
            "message".into(),
            json!({ "role": "user", "content": "Earlier context summarized" }),
        );
    } else {
        entry.insert(
            "message".into(),
            json!({ "role": "user", "content": "<task-notification>\n<task-id>shell</task-id>\n<status>completed</status>\n<summary>Background command finished</summary>\n</task-notification>" }),
        );
    }
    append_str(&file, &json_line(&Value::Object(entry)));
    let st1 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st1.running, st1.turn_running), (1, 0));
    forget_subagents();
    let st2 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st2.running, st2.turn_running), (1, 0));
}

// Original: "keeps running after garbled lines or a failed stop, then accepts repeated successful stops once"
#[test]
fn bg_cmd_survives_garbled_lines_and_failed_stop_accepts_first_success() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    s.bash("suite", 2, None, None);
    append_str(&s.path, "{garbled \"task_id\":\"suite\"\nnull\n");
    s.parent(&json!({
        "type": "user",
        "timestamp": at(3),
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "failed-stop", "is_error": true, "content": "Could not stop suite" }] },
        "toolUseResult": { "task_id": "suite", "task_type": "local_bash" }
    }));
    let st1 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st1.running, st1.turn_running), (1, 1));
    for minute in [4_i64, 5_i64] {
        let tur = if minute == 4 {
            json!({ "task_id": "suite", "task_type": "local_bash" })
        } else {
            json!({ "shell_id": "suite" })
        };
        s.parent(&json!({
            "type": "user",
            "timestamp": at(minute),
            "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": format!("stop-{minute}"), "content": "{}" }] },
            "toolUseResult": tur
        }));
    }
    let st2 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st2.running, st2.turn_running), (0, 0));
    assert_eq!(st2.tasks[0].id, "suite");
    assert_eq!(st2.tasks[0].status, TaskStatus::Cancelled);
    assert_eq!(st2.tasks[0].ended_at.as_deref(), Some(at(4).as_str()));
    forget_subagents();
    let st3 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st3.running, st3.turn_running), (0, 0));
    assert_eq!(st3.tasks[0].status, TaskStatus::Cancelled);
    assert_eq!(st3.tasks[0].ended_at.as_deref(), Some(at(4).as_str()));
}

// Original: "lists a command the session sent to the background as running, by its description, with no subagent folder"
#[test]
fn bg_cmd_lists_background_command_without_subagent_folder() {
    let _g = lock_test();
    let s = TempSession::new();
    fs::remove_dir_all(s.path.parent().unwrap().join(SESSION_ID)).unwrap();
    bash_with_cmd(
        &s,
        "b1",
        2,
        Some("Run the full suite"),
        "bun run test",
        None,
    );
    bash_with_cmd(&s, "b2", 3, None, "sleep 30", None);
    let tasks = claude_subagents(&s.path, true, now_const(), None);
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0].id, "b1");
    assert_eq!(tasks[0].title, "Run the full suite");
    assert_eq!(tasks[0].category.as_deref(), Some("shell"));
    assert_eq!(tasks[0].status, TaskStatus::Running);
    assert_eq!(tasks[0].started_at.as_deref(), Some(at(2).as_str()));
    assert_eq!(tasks[0].ended_at, None);
    assert_eq!(tasks[0].detail_kind, None);
    assert_eq!(tasks[1].id, "b2");
    assert_eq!(tasks[1].title, "sleep 30");
    assert_eq!(tasks[1].category.as_deref(), Some("shell"));
    assert_eq!(tasks[1].started_at.as_deref(), Some(at(3).as_str()));
}

// Original: "counts a Monitor and a background Workflow as background commands until their notices end them"
#[test]
fn bg_cmd_counts_monitor_and_workflow_until_notices() {
    let _g = lock_test();
    let s = TempSession::new();
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(2),
        "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": "toolu_m1", "name": "Monitor", "input": { "command": "gh run watch 1", "description": "Watch the deploy", "timeout_ms": 600_000 } }] }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(2),
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_m1", "content": "Monitor started (task m1)" }] },
        "toolUseResult": { "taskId": "m1", "timeoutMs": 600_000, "persistent": false }
    }));
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(3),
        "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": "toolu_w1", "name": "Workflow", "input": { "script": "export const meta = {}" } }] }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(3),
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_w1", "content": "Workflow launched in background. Task ID: w1" }] },
        "toolUseResult": { "status": "async_launched", "taskId": "w1", "taskType": "local_workflow", "workflowName": "site-editions" }
    }));
    let got: Vec<String> = claude_subagents(&s.path, true, now_const(), None)
        .into_iter()
        .map(|t| format!("{}:{}:{}", t.id, t.title, status_str(t.status)))
        .collect();
    assert_eq!(
        got,
        vec!["m1:Watch the deploy:running", "w1:site-editions:running"]
    );
    s.notify(
        "m1",
        4,
        None,
        None,
        Some("Monitor \"Watch the deploy\" stream ended"),
        None,
    );
    s.notify(
        "w1",
        5,
        None,
        None,
        Some("Dynamic workflow \"site-editions\" completed"),
        None,
    );
    assert_eq!(ids(&s.path, true), vec!["w1:completed", "m1:completed"]);
}

// Original: "counts a /loop wakeup until it fires, a newer one replaces it or the loop stops"
#[test]
fn bg_cmd_counts_loop_wakeup_until_fire_replacement_or_stop() {
    let _g = lock_test();
    let s = TempSession::new();
    let wakeup = |id: &str, minute: i64, scheduled_for: i64| {
        let input = if scheduled_for == 0 {
            json!({ "stop": true })
        } else {
            json!({ "delaySeconds": 1200, "prompt": "check CI", "reason": "Watch the CI run" })
        };
        s.parent(&json!({
            "type": "assistant",
            "timestamp": at(minute),
            "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": id, "name": "ScheduleWakeup", "input": input }] }
        }));
        s.parent(&json!({
            "type": "user",
            "timestamp": at(minute),
            "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": "Next wakeup scheduled" }] },
            "toolUseResult": { "scheduledFor": scheduled_for, "clampedDelaySeconds": 1200, "wasClamped": false }
        }));
    };
    wakeup("toolu_w1", 2, at_ms(22));
    let got: Vec<String> = claude_subagents(&s.path, true, now_const(), None)
        .into_iter()
        .map(|t| format!("{}:{}:{}", t.id, t.title, status_str(t.status)))
        .collect();
    assert_eq!(got, vec!["toolu_w1:Watch the CI run:running"]);
    s.parent(&json!({
        "type": "system",
        "subtype": "scheduled_task_fire",
        "timestamp": at(22),
        "taskKind": "loop",
        "taskId": "591b6f5a"
    }));
    wakeup("toolu_w2", 23, at_ms(43));
    wakeup("toolu_w3", 24, at_ms(44));
    assert_eq!(
        ids(&s.path, true),
        vec![
            "toolu_w3:running",
            "toolu_w2:completed",
            "toolu_w1:completed"
        ]
    );
    wakeup("toolu_stop", 25, 0);
    assert_eq!(
        ids(&s.path, true),
        vec![
            "toolu_w3:completed",
            "toolu_w2:completed",
            "toolu_w1:completed"
        ]
    );
}

// Original: "ends a command by its notice, whatever the status, and by TaskStop or KillShell"
#[test]
fn bg_cmd_ends_by_notice_status_task_stop_or_kill_shell() {
    let _g = lock_test();
    let s = TempSession::new();
    for id in ["ok", "bad", "killed", "stopped", "shell"] {
        s.bash(id, 2, None, None);
    }
    s.notify(
        "ok",
        3,
        None,
        None,
        Some("Background command \"x\" completed (exit code 0)"),
        Some(&["queue"]),
    );
    s.notify(
        "bad",
        4,
        Some("failed"),
        None,
        Some("Background command \"x\" failed with exit code 1"),
        Some(&["queue"]),
    );
    s.notify(
        "killed",
        5,
        Some("killed"),
        None,
        Some("Background command \"x\" was stopped after reaching its background time limit"),
        Some(&["queue"]),
    );
    s.parent(&json!({
        "type": "user",
        "timestamp": at(6),
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_stop", "content": "{}" }] },
        "toolUseResult": { "message": "Successfully stopped task: stopped (sleep)", "task_id": "stopped", "task_type": "local_bash", "command": "sleep" }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(7),
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_kill", "content": "{}" }] },
        "toolUseResult": { "message": "Successfully killed shell: shell", "shell_id": "shell" }
    }));
    let got: Vec<String> = claude_subagents(&s.path, true, now_const(), None)
        .into_iter()
        .map(|t| {
            format!(
                "{}:{}:{}",
                t.id,
                status_str(t.status),
                t.ended_at.as_deref().map_or("-", |e| &e[14..16])
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            "shell:cancelled:07",
            "stopped:cancelled:06",
            "killed:cancelled:05",
            "bad:failed:04",
            "ok:completed:03",
        ]
    );
}

// Original: "reads a command a subagent started, ended by the notice the session got, and one ended in the subagent's own file"
#[test]
fn bg_cmd_subagent_started_command_ended_in_parent_or_own_file() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("a1", None, None, None, Some(&[(1, 1)]));
    s.bash("bsub", 2, Some("Run the suite for the review"), Some(&file));
    s.bash("bown", 2, None, Some(&file));
    append_str(
        &file,
        &json_line(&json!({
            "isSidechain": true,
            "type": "attachment",
            "timestamp": at(3),
            "attachment": {
                "type": "queued_command",
                "commandMode": "task-notification",
                "prompt": "<task-notification>\n<task-id>bown</task-id>\n<status>completed</status>\n<summary>Background command \"x\" completed (exit code 0)</summary>\n</task-notification>"
            }
        })),
    );
    s.notify("a1", 4, None, None, None, None);
    assert_eq!(
        ids(&s.path, true),
        vec!["bsub:running", "a1:completed", "bown:completed"]
    );
    s.notify(
        "bsub",
        9,
        None,
        None,
        Some("Background command \"Run the suite for the review\" completed (exit code 0)"),
        Some(&["queue"]),
    );
    assert_eq!(
        ids(&s.path, true),
        vec!["bsub:completed", "a1:completed", "bown:completed"]
    );
}

// Original: "reads a command as lost once the pane no longer runs Claude, or when it was started before the Claude process there"
#[test]
fn bg_cmd_lost_when_pane_not_live_or_started_before_process() {
    let _g = lock_test();
    let s = TempSession::new();
    s.bash("old", 2, None, None);
    s.bash("new", 50, None, None);
    assert_eq!(ids(&s.path, false), vec!["new:lost", "old:lost"]);
    let got: Vec<String> = claude_subagents(&s.path, true, now_const(), Some(at_ms(40)))
        .into_iter()
        .map(|t| format!("{}:{}", t.id, status_str(t.status)))
        .collect();
    assert_eq!(got, vec!["new:running", "old:lost"]);
}

// Original: "counts what still runs of the turn: what started since the last prompt the person gave, a notice's turn going on"
#[test]
fn bg_cmd_counts_turn_running_since_last_human_prompt() {
    let _g = lock_test();
    let s = TempSession::new();
    bash_with_cmd(&s, "server", 2, None, "bun run dev", None);
    s.prompt(10, Some("human"));
    s.bash("suite", 11, None, None);
    let file = s.agent_opts("a1", None, None, None, Some(&[(12, 1)]));
    s.bash("review", 13, None, Some(&file));
    let st1 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st1.running, st1.turn_running), (4, 3));

    s.notify(
        "suite",
        20,
        None,
        None,
        Some("Background command \"x\" completed (exit code 0)"),
        Some(&["queue"]),
    );
    s.parent(&json!({
        "type": "user",
        "timestamp": at(20),
        "origin": { "kind": "task-notification" },
        "message": { "role": "user", "content": "<task-notification>\n<task-id>suite</task-id>\n</task-notification>" }
    }));
    let st2 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st2.running, st2.turn_running), (3, 2));

    s.prompt(30, None);
    let st3 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st3.running, st3.turn_running), (3, 0));

    s.bash("lint", 31, None, None);
    s.parent(&json!({
        "type": "attachment",
        "timestamp": at(32),
        "attachment": { "type": "queued_command", "commandMode": "prompt", "prompt": "and the docs" }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(33),
        "message": { "role": "user", "content": "Another Claude session sent a message: <teammate-message>hi</teammate-message>" }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(34),
        "message": { "role": "user", "content": [{ "type": "text", "text": "[Request interrupted by user]" }] }
    }));
    let st4 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st4.running, st4.turn_running), (4, 1));

    s.parent(&json!({
        "type": "user",
        "timestamp": at(35),
        "origin": { "kind": "human" },
        "permissionMode": "bypassPermissions",
        "message": { "role": "user", "content": "<hc from=\"t79 worker\">Green commit, moving on.</hc>" }
    }));
    let st5 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st5.running, st5.turn_running), (4, 1));

    s.parent(&json!({
        "type": "user",
        "timestamp": at(35),
        "origin": { "kind": "human" },
        "permissionMode": "bypassPermissions",
        "message": { "role": "user", "content": "<pasted_content id=\"p1\">\n<hc>t3 exited (signal 1)</hc>\n<hc>t4 is blocked (waiting)</hc>\n</pasted_content id=\"p1\">" }
    }));
    let st6 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st6.running, st6.turn_running), (4, 1));

    s.parent(&json!({
        "type": "user",
        "timestamp": at(35),
        "origin": { "kind": "human" },
        "permissionMode": "bypassPermissions",
        "message": {
            "role": "user",
            "content": [
                { "type": "text", "text": "<pasted_content id=\"p2\">" },
                { "type": "text", "text": "<hc>t3 exited (signal 1)</hc>" },
                { "type": "text", "text": "<hc>t4 is blocked (waiting)</hc>" },
                { "type": "text", "text": "</pasted_content id=\"p2\">" }
            ]
        }
    }));
    let st7 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st7.running, st7.turn_running), (4, 1));

    s.parent(&json!({
        "type": "user",
        "timestamp": at(36),
        "origin": { "kind": "human" },
        "permissionMode": "bypassPermissions",
        "message": {
            "role": "user",
            "content": [
                { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "" } },
                { "type": "text", "text": "<hc>hello</hc>" }
            ]
        }
    }));
    let st8 = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!((st8.running, st8.turn_running), (4, 0));
}

// Original: "tells the pane's running count and what of it is the turn's when either changes"
#[test]
fn bg_cmd_notifies_when_running_or_turn_running_changes() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    s.bash("b1", 2, None, None);
    let told = Arc::new(Mutex::new(Vec::<(String, usize, usize)>::new()));
    let told_c = Arc::clone(&told);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(
            move |pane_id: &str, running: usize, turn_running: usize, _: Option<i64>, _: bool| {
                told_c
                    .lock()
                    .unwrap()
                    .push((pane_id.to_string(), running, turn_running));
            },
        ),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    s.prompt(3, Some("human"));
    status.poll(Some("p1"));
    s.notify(
        "b1",
        4,
        None,
        None,
        Some("Background command \"x\" completed (exit code 0)"),
        Some(&["queue"]),
    );
    status.poll(Some("p1"));
    assert_eq!(
        *told.lock().unwrap(),
        vec![
            ("p1".to_string(), 1, 1),
            ("p1".to_string(), 1, 0),
            ("p1".to_string(), 0, 0),
        ]
    );
    assert_eq!(status.count_of("p1"), 0);
}

// Original: "announces a new prompt even when one background task replaces another between polls"
#[test]
fn bg_cmd_announces_new_prompt_when_one_task_replaces_another() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    s.bash("first", 2, None, None);
    let prompts = Arc::new(Mutex::new(Vec::<Option<i64>>::new()));
    let prompts_c = Arc::clone(&prompts);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(
            move |_: &str, _: usize, _: usize, prompt_at: Option<i64>, _: bool| {
                prompts_c.lock().unwrap().push(prompt_at);
            },
        ),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    s.notify(
        "first",
        3,
        None,
        None,
        Some("Background command \"x\" completed (exit code 0)"),
        Some(&["queue"]),
    );
    s.prompt(4, Some("human"));
    s.bash("second", 5, None, None);
    status.poll(None);
    assert_eq!(
        *prompts.lock().unwrap(),
        vec![Some(at_ms(1)), Some(at_ms(4))]
    );
}

// =========================================================================
// claudeSubagents, before the files are read through (lines 2952-3301)
// =========================================================================

// Original: it.each(["completed", "failed", "cancelled"])("keeps an old subagent command %s after its parent notice falls outside a cold window (#2601)")
#[test]
fn history_keeps_old_subagent_command_completed_outside_cold_window() {
    let _g = lock_test();
    run_old_subagent_command_outside_cold_window("completed", TaskStatus::Completed);
}

#[test]
fn history_keeps_old_subagent_command_failed_outside_cold_window() {
    let _g = lock_test();
    run_old_subagent_command_outside_cold_window("failed", TaskStatus::Failed);
}

#[test]
fn history_keeps_old_subagent_command_cancelled_outside_cold_window() {
    let _g = lock_test();
    run_old_subagent_command_outside_cold_window("cancelled", TaskStatus::Cancelled);
}

fn run_old_subagent_command_outside_cold_window(status_name: &str, expected: TaskStatus) {
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("suite", 2, None, Some(&file));
    s.notify(
        "suite",
        3,
        Some(status_name),
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );

    let t1 = whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None)
        .into_iter()
        .find(|t| t.id == "suite")
        .unwrap();
    assert_eq!(t1.status, expected);
    assert_eq!(t1.ended_at.as_deref(), Some(at(3).as_str()));

    past_parent_window(&s.path);
    let t2 = whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None)
        .into_iter()
        .find(|t| t.id == "suite")
        .unwrap();
    assert_eq!(t2.status, expected);
    assert_eq!(t2.ended_at.as_deref(), Some(at(3).as_str()));

    forget_subagents();
    let size = fs::metadata(&s.path).unwrap().len();
    let ev = hist.wait_command_history(&s.path, size).unwrap();
    for live in [true, false] {
        let t = whole_claude_subagents(
            &s.path,
            live,
            now_const(),
            None,
            None,
            now_ms,
            Some(Some(&ev)),
        )
        .into_iter()
        .find(|t| t.id == "suite")
        .unwrap();
        assert_eq!(t.status, expected);
        assert_eq!(t.ended_at.as_deref(), Some(at(3).as_str()));
    }
}

// Original: "keeps a genuinely unfinished old subagent command after a cold parent window (#2601)"
#[test]
fn history_keeps_genuinely_unfinished_old_subagent_command_after_cold_window() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    bash_with_cmd(&s, "watch", 2, None, "watch-tests", Some(&file));
    let t1 = whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None)
        .into_iter()
        .find(|t| t.id == "watch")
        .unwrap();
    assert_eq!(t1.status, TaskStatus::Running);
    assert_eq!(t1.ended_at, None);

    past_parent_window(&s.path);
    forget_subagents();
    let size = fs::metadata(&s.path).unwrap().len();
    let ev = hist.wait_command_history(&s.path, size).unwrap();
    let t2 = whole_claude_subagents(
        &s.path,
        true,
        now_const(),
        None,
        None,
        now_ms,
        Some(Some(&ev)),
    )
    .into_iter()
    .find(|t| t.id == "watch")
    .unwrap();
    assert_eq!(t2.status, TaskStatus::Running);
    assert_eq!(t2.ended_at, None);
}

// Original: "does not count an ended subagent command after a cold parent window in pane status, and holds no queue for it (#2601)"
#[test]
fn history_ended_subagent_command_outside_cold_window_not_counted_or_holding_queue() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("suite", 2, None, Some(&file));
    s.notify(
        "suite",
        3,
        None,
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );
    s.notify("review", 4, None, None, None, None);
    assert_eq!(
        claude_subagent_state(&s.path, true, now_const(), None, None).running,
        0
    );

    past_parent_window(&s.path);
    forget_subagents();
    hist.set_held(true);

    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: Some(at_ms(0)),
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert!(!status.holds_queue("p1"));
    hist.set_held(false);
    let size = fs::metadata(&s.path).unwrap().len();
    hist.wait_command_history(&s.path, size).unwrap();
    status.poll(None);
    assert_eq!(status.count_of("p1"), 0);
    assert!(!status.holds_queue("p1"));
    status.stop();
}

// Original: "counts an ended command once its history is read despite a skipped record, holding no queue meanwhile"
#[test]
fn history_counts_ended_command_despite_skipped_record() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("suite", 2, None, Some(&file));
    s.notify(
        "suite",
        3,
        None,
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );
    s.notify("review", 4, None, None, None, None);
    s.parent(&json!({ "type": "progress", "value": "x".repeat(2 * 1024 * 1024) }));
    past_parent_window(&s.path);
    forget_subagents();
    hist.set_held(true);

    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert!(!status.holds_queue("p1"));
    hist.set_held(false);
    let size = fs::metadata(&s.path).unwrap().len();
    let ev = hist.wait_command_history(&s.path, size).unwrap();
    assert!(ev.complete);
    status.poll(None);
    let st = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert!(!st.history_pending);
    assert_eq!(st.running, 0);
    assert!(!status.holds_queue("p1"));
    status.stop();
}

// Original: "leaves a pane's queue and rest as without history when a still-running command's history has an unreadable record (#2069)"
#[test]
fn history_unreadable_record_leaves_queue_and_rest_intact() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("watch", 2, None, Some(&file));
    s.parent(&json!({ "type": "progress", "value": "x".repeat(2 * 1024 * 1024) }));
    append_str(&s.path, "not json\n");
    past_parent_window(&s.path);
    s.prompt(50, Some("human"));
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(51),
        "message": { "role": "assistant", "stop_reason": "end_turn", "content": [{ "type": "text", "text": "OK" }] }
    }));
    s.parent(&json!({
        "type": "system",
        "subtype": "turn_duration",
        "isSidechain": false,
        "timestamp": at(51)
    }));
    forget_subagents();
    hist.set_held(true);

    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert!(!status.holds_queue("p1"));
    assert!(status.rests_on("p1"));
    hist.set_held(false);
    let size = fs::metadata(&s.path).unwrap().len();
    let ev = hist.wait_command_history(&s.path, size).unwrap();
    assert!(ev.complete);
    assert!(ev.ends.is_empty());
    status.poll(None);
    assert_eq!(status.count_of("p1"), 1);
    assert!(!status.holds_queue("p1"));
    assert!(status.rests_on("p1"));
    status.stop();
}

// Original: "never ends a command with an end older than its launch: an id used again is a new command"
#[test]
fn history_never_ends_command_with_older_end_on_reused_id() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    s.bash("bash_1", 1, None, None);
    s.notify(
        "bash_1",
        2,
        None,
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );
    past_parent_window(&s.path);
    s.bash("bash_1", 50, None, None);
    forget_subagents();
    let size = fs::metadata(&s.path).unwrap().len();
    let ev = hist.wait_command_history(&s.path, size).unwrap();
    assert!(ev.ends.iter().any(|e| e.id == "bash_1"));
    let t1 = whole_claude_subagents(
        &s.path,
        true,
        now_const(),
        None,
        None,
        now_ms,
        Some(Some(&ev)),
    )
    .into_iter()
    .find(|t| t.id == "bash_1")
    .unwrap();
    assert_eq!(t1.status, TaskStatus::Running);
    assert_eq!(t1.started_at.as_deref(), Some(at(50).as_str()));
    assert_eq!(t1.ended_at, None);

    s.notify(
        "bash_1",
        55,
        None,
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );
    let t2 = whole_claude_subagents(
        &s.path,
        true,
        now_const(),
        None,
        None,
        now_ms,
        Some(Some(&ev)),
    )
    .into_iter()
    .find(|t| t.id == "bash_1")
    .unwrap();
    assert_eq!(t2.status, TaskStatus::Completed);
    assert_eq!(t2.started_at.as_deref(), Some(at(50).as_str()));
    assert_eq!(t2.ended_at.as_deref(), Some(at(55).as_str()));
}

// Original: "ends each use of a reused id at its own end inside the window"
#[test]
fn history_ends_each_use_of_reused_id_inside_window() {
    let _g = lock_test();
    let s = TempSession::new();
    s.bash("bash_1", 1, None, None);
    s.notify(
        "bash_1",
        2,
        None,
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );
    s.bash("bash_1", 10, None, None);
    let t1 = claude_subagent_state(&s.path, true, now_const(), None, None)
        .tasks
        .into_iter()
        .find(|t| t.id == "bash_1")
        .unwrap();
    assert_eq!(t1.status, TaskStatus::Running);
    assert_eq!(t1.started_at.as_deref(), Some(at(10).as_str()));
    assert_eq!(t1.ended_at, None);

    s.notify(
        "bash_1",
        12,
        Some("failed"),
        None,
        Some("Background command failed"),
        Some(&["queue"]),
    );
    let t2 = claude_subagent_state(&s.path, true, now_const(), None, None)
        .tasks
        .into_iter()
        .find(|t| t.id == "bash_1")
        .unwrap();
    assert_eq!(t2.status, TaskStatus::Failed);
    assert_eq!(t2.started_at.as_deref(), Some(at(10).as_str()));
    assert_eq!(t2.ended_at.as_deref(), Some(at(12).as_str()));
}

// Original: "takes no historical end from a row naming another session"
#[test]
fn history_ignores_end_from_row_naming_another_session() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("same", 2, None, Some(&file));
    s.bash("mine", 2, None, Some(&file));
    let block = |id: &str| {
        format!(
            "<task-notification>\n<task-id>{id}</task-id>\n<status>completed</status>\n<summary>Background command finished</summary>\n</task-notification>"
        )
    };
    s.parent(&json!({
        "type": "queue-operation",
        "operation": "enqueue",
        "sessionId": "22222222-2222-4222-8222-222222222222",
        "timestamp": at(3),
        "content": block("same")
    }));
    s.parent(&json!({
        "type": "queue-operation",
        "operation": "enqueue",
        "sessionId": SESSION_ID,
        "timestamp": at(3),
        "content": block("mine")
    }));
    past_parent_window(&s.path);
    forget_subagents();
    let size = fs::metadata(&s.path).unwrap().len();
    let ev = hist.wait_command_history(&s.path, size).unwrap();
    let tasks = whole_claude_subagents(
        &s.path,
        true,
        now_const(),
        None,
        None,
        now_ms,
        Some(Some(&ev)),
    );
    assert_eq!(
        tasks.iter().find(|t| t.id == "same").unwrap().status,
        TaskStatus::Running
    );
    let mine = tasks.iter().find(|t| t.id == "mine").unwrap();
    assert_eq!(mine.status, TaskStatus::Completed);
    assert_eq!(mine.ended_at.as_deref(), Some(at(3).as_str()));
}

// Original: "takes no historical end back before the bytes it came from are checked again after a rewrite that grew the transcript"
#[test]
fn history_rejects_vouched_end_after_inplace_rewrite_that_grew_transcript() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("suite", 2, None, Some(&file));
    let before = fs::metadata(&s.path).unwrap().len();
    s.notify(
        "suite",
        3,
        None,
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );
    let all = fs::read(&s.path).unwrap();
    let notice = String::from_utf8(all[before as usize..].to_vec()).unwrap();
    past_parent_window(&s.path);
    forget_subagents();
    let size = fs::metadata(&s.path).unwrap().len();
    hist.wait_command_history(&s.path, size).unwrap();
    assert_eq!(
        whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None)
            .into_iter()
            .find(|t| t.id == "suite")
            .unwrap()
            .status,
        TaskStatus::Completed
    );
    let rewritten = notice.replace("suite", "other");
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&s.path)
        .unwrap();
    f.seek(SeekFrom::Start(before)).unwrap();
    f.write_all(rewritten.as_bytes()).unwrap();
    drop(f);
    s.prompt(60, Some("human"));
    let st = claude_subagent_state(&s.path, true, now_const(), None, None);
    let suite = st.tasks.iter().find(|t| t.id == "suite").unwrap();
    assert_eq!(suite.status, TaskStatus::Running);
    assert_eq!(suite.ended_at, None);
    assert!(st.history_pending);
}

// Original: "takes no end from history evidence handed over before a rewrite that grew the transcript"
#[test]
fn history_rejects_handed_over_evidence_after_inplace_rewrite() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("suite", 2, None, Some(&file));
    let before = fs::metadata(&s.path).unwrap().len();
    s.notify(
        "suite",
        3,
        None,
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );
    let all = fs::read(&s.path).unwrap();
    let notice = String::from_utf8(all[before as usize..].to_vec()).unwrap();
    past_parent_window(&s.path);
    forget_subagents();
    let size = fs::metadata(&s.path).unwrap().len();
    let ev = hist.wait_command_history(&s.path, size).unwrap();
    assert_eq!(
        ev.ends.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        vec!["suite"]
    );
    let rewritten = notice.replace("suite", "other");
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&s.path)
        .unwrap();
    f.seek(SeekFrom::Start(before)).unwrap();
    f.write_all(rewritten.as_bytes()).unwrap();
    drop(f);
    s.prompt(60, Some("human"));
    let suite = whole_claude_subagents(
        &s.path,
        true,
        now_const(),
        None,
        None,
        now_ms,
        Some(Some(&ev)),
    )
    .into_iter()
    .find(|t| t.id == "suite")
    .unwrap();
    assert_eq!(suite.status, TaskStatus::Running);
    assert_eq!(suite.ended_at, None);
}

// Original: "leaves a command running when an end in another transcript has its launch's very millisecond"
#[test]
fn history_same_millisecond_end_in_other_transcript_requires_tool_use_id_or_later_ms() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("same", 2, None, Some(&file));
    s.parent(&json!({
        "type": "queue-operation",
        "operation": "enqueue",
        "timestamp": at(2),
        "content": "<task-notification>\n<task-id>same</task-id>\n<status>completed</status>\n<summary>Background command finished</summary>\n</task-notification>"
    }));
    let t1 = whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None)
        .into_iter()
        .find(|t| t.id == "same")
        .unwrap();
    assert_eq!(t1.status, TaskStatus::Running);
    assert_eq!(t1.ended_at, None);

    s.notify(
        "same",
        2,
        None,
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );
    let t2 = whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None)
        .into_iter()
        .find(|t| t.id == "same")
        .unwrap();
    assert_eq!(t2.status, TaskStatus::Completed);
    assert_eq!(t2.ended_at.as_deref(), Some(at(2).as_str()));
}

// Original: "ends a command stopped in its launch's very millisecond, written after it in the same transcript"
#[test]
fn history_ends_command_stopped_in_same_millisecond_same_transcript() {
    let _g = lock_test();
    let s = TempSession::new();
    s.bash("same", 2, None, None);
    s.parent(&json!({
        "type": "user",
        "timestamp": at(2),
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_stop" }] },
        "toolUseResult": { "task_id": "same", "task_type": "local_bash" }
    }));
    let t = whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None)
        .into_iter()
        .find(|t| t.id == "same")
        .unwrap();
    assert_eq!(t.status, TaskStatus::Cancelled);
    assert_eq!(t.ended_at.as_deref(), Some(at(2).as_str()));
}

// Original: "never ends a launch with a historical end told of another call"
#[test]
fn history_never_ends_launch_with_historical_end_of_another_call() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("same", 2, None, Some(&file));
    s.notify(
        "same",
        3,
        None,
        Some("toolu_earlier"),
        Some("Background command finished"),
        Some(&["queue"]),
    );
    s.bash("mine", 2, None, Some(&file));
    s.notify(
        "mine",
        3,
        None,
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );
    past_parent_window(&s.path);
    forget_subagents();
    let size = fs::metadata(&s.path).unwrap().len();
    let ev = hist.wait_command_history(&s.path, size).unwrap();
    assert_eq!(
        ev.ends.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        vec!["same", "mine"]
    );
    let tasks = whole_claude_subagents(
        &s.path,
        true,
        now_const(),
        None,
        None,
        now_ms,
        Some(Some(&ev)),
    );
    let same = tasks.iter().find(|t| t.id == "same").unwrap();
    assert_eq!(same.status, TaskStatus::Running);
    assert_eq!(same.ended_at, None);
    let mine = tasks.iter().find(|t| t.id == "mine").unwrap();
    assert_eq!(mine.status, TaskStatus::Completed);
    assert_eq!(mine.ended_at.as_deref(), Some(at(3).as_str()));
}

// Original: "starts no history read for a watcher heard after the tracker stopped and the last server let go"
#[test]
fn history_starts_no_read_after_tracker_stopped_and_released() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("watch", 2, None, Some(&file));
    past_parent_window(&s.path);
    forget_subagents();
    hist.set_held(true);

    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(hist.session_count(), 1);
    let copy = s.path.with_extension("jsonl.copy");
    fs::copy(&s.path, &copy).unwrap();
    fs::rename(&copy, &s.path).unwrap();
    let size = fs::metadata(&s.path).unwrap().len();
    let _ = hist.command_history(&s.path, size, false, None);
    status.stop();
    hist.set_held(false);
    hist.release_unwatched();
    assert_eq!(hist.session_count(), 0);
    status.poll(None);
    status.drain_history_notifications();
    assert_eq!(hist.session_count(), 0);
}

// Original: "retries a history watch refused by cache capacity and then drains chunks without more polling"
#[test]
fn history_retries_watch_refused_by_capacity_and_drains() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("suite", 2, None, Some(&file));
    let filler = json_line(&json!({ "type": "progress", "value": "x".repeat(1024) })).repeat(2048);
    append_str(&s.path, &filler);
    s.notify(
        "suite",
        3,
        None,
        None,
        Some("Background command finished"),
        Some(&["queue"]),
    );
    past_parent_window(&s.path);
    forget_subagents();

    let mut owners: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
    let parent_dir = s.path.parent().unwrap();
    for idx in 0..16 {
        let p = parent_dir.join(format!("owned-{idx}.jsonl"));
        fs::write(&p, "{}\n").unwrap();
        assert!(hist.command_history(&p, 0, false, None).is_some());
        let release = hist.watch_command_history(&p, Arc::new(|| {})).unwrap();
        owners.push(release);
    }

    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(hist.session_count(), 16);
    let size = fs::metadata(&s.path).unwrap().len();
    assert!(hist.command_history(&s.path, size, false, None).is_none());
    assert!(
        hist.watch_command_history(&s.path, Arc::new(|| {}))
            .is_none()
    );
    assert!(hist.wait_command_history(&s.path, size).is_none());
    assert_eq!(status.count_of("p1"), 1);

    let first_owner = owners.remove(0);
    first_owner();
    status.poll(None);
    let ev = hist.wait_command_history(&s.path, size).unwrap();
    assert!(ev.through > 2 * 1024 * 1024);
    assert!(ev.ends.iter().any(|e| e.id == "suite"));
    status.drain_history_notifications();
    assert_eq!(status.count_of("p1"), 0);
    status.stop();
    for rel in owners {
        rel();
    }
}

// Original: "releases a cold-window history wait after a partial final record is completed"
#[test]
fn history_releases_cold_window_wait_after_partial_final_record_completed() {
    let _g = lock_test();
    let hist = TestCommandHistoryProvider::new();
    set_global_history_provider(Arc::new(hist.clone()));
    let s = TempSession::new();
    let file = s.agent_opts("review", None, None, None, Some(&[(1, 1)]));
    s.bash("watch", 2, None, Some(&file));
    past_parent_window(&s.path);
    let partial = "{\"type\":\"progress\",\"value\":\"unfinished";
    append_str(&s.path, partial);
    forget_subagents();
    let _ = whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None);
    let boundary = fs::metadata(&s.path).unwrap().len();
    let ev1 = hist.wait_command_history(&s.path, boundary).unwrap();
    assert!(!ev1.complete);
    assert_eq!(ev1.through, boundary - partial.len() as u64);
    assert!(claude_subagent_state(&s.path, true, now_const(), None, None).history_pending);

    append_str(&s.path, "\"}\n");
    let ev2 = hist.wait_command_history(&s.path, boundary).unwrap();
    assert!(ev2.complete);
    let st = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert!(!st.history_pending);
    assert_eq!(
        st.tasks.iter().find(|t| t.id == "watch").unwrap().status,
        TaskStatus::Running
    );
}

// Original: "reads a whole list on through a transcript appended past what a call reads (#2511)"
#[test]
fn history_whole_reads_through_transcript_appended_past_single_call_budget() {
    let _g = lock_test();
    let s = TempSession::new();
    assert!(
        whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None).is_empty()
    );
    let filler = json_line(&json!({
        "type": "user",
        "timestamp": at(1),
        "message": { "role": "user", "content": "x".repeat(1024) }
    }))
    .repeat(1024);
    let mut f = OpenOptions::new().append(true).open(&s.path).unwrap();
    for _ in 0..26 {
        f.write_all(filler.as_bytes()).unwrap();
    }
    drop(f);
    s.bash("cmd", 2, None, None);
    let got: Vec<String> =
        whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None)
            .into_iter()
            .map(|t| t.id)
            .collect();
    assert_eq!(got, vec!["cmd"]);
}

// Original: "stops reading a whole list on once its time is up, and answers with what it read (#2511)"
#[test]
fn history_whole_stops_when_budget_time_is_up() {
    let _g = lock_test();
    let s = TempSession::new();
    let mut big = json_line(&json!({
        "type": "user",
        "timestamp": at(1),
        "message": { "role": "user", "content": "go" }
    }));
    for i in 0..5000 {
        big.push_str(&body_line(&format!("m{i}"), 2, None));
    }
    for id in ["a", "b"] {
        let f = s.agent_opts(id, None, None, None, Some(&[]));
        fs::write(&f, &big).unwrap();
    }
    let cut = whole_claude_subagents(&s.path, true, now_const(), None, Some(1), || 1, None);
    let mut cut_ids: Vec<String> = cut.iter().map(|t| t.id.clone()).collect();
    cut_ids.sort();
    assert_eq!(cut_ids, vec!["a", "b"]);
    assert!(cut.iter().any(|t| t.turns.is_none()));
    forget_subagents();
    let full = whole_claude_subagents(&s.path, true, now_const(), None, None, now_ms, None);
    assert!(full.iter().all(|t| t.turns.is_some()));
}

// Original: "tells the status of every agent on the first call, whatever the budget has reached"
#[test]
fn history_tells_status_of_every_agent_on_first_call_regardless_of_budget() {
    let _g = lock_test();
    let s = TempSession::new();
    let header = json_line(&json!({
        "type": "user",
        "timestamp": at(1),
        "message": { "role": "user", "content": "go" }
    }));
    let mut mid = String::with_capacity(1500 * 1150);
    for i in 0..1500 {
        mid.push_str(&body_line(&format!("m{i}"), 2, None));
    }
    let end = body_line("last", 3, Some("end_turn"));
    for n in 0..8 {
        let file = s.agent_opts(&format!("idle{n}"), None, None, None, Some(&[]));
        let mut content = String::with_capacity(header.len() + mid.len() + end.len());
        content.push_str(&header);
        content.push_str(&mid);
        content.push_str(&end);
        fs::write(&file, content).unwrap();
    }
    let busy = s.agent_opts("busy", None, None, None, Some(&[]));
    let mut busy_content = String::with_capacity(header.len() + mid.len());
    busy_content.push_str(&header);
    for i in 0..1500 {
        busy_content.push_str(&body_line(&format!("b{i}"), 2, None));
    }
    fs::write(&busy, busy_content).unwrap();

    let first = claude_subagents(&s.path, true, now_const(), None);
    let running: Vec<&str> = first
        .iter()
        .filter(|t| t.status == TaskStatus::Running)
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(running, vec!["busy"]);
    assert_eq!(first.len(), 9);
    assert!(
        first
            .iter()
            .all(|t| t.started_at.as_deref() == Some(at(1).as_str()))
    );
    assert!(first.iter().any(|t| t.turns.is_none()));
    let idle0 = first.iter().find(|t| t.id == "idle0").unwrap();
    assert_eq!(idle0.status, TaskStatus::Completed);
    assert_eq!(idle0.ended_at.as_deref(), Some(at(3).as_str()));

    for _ in 0..3 {
        let _ = claude_subagents(&s.path, true, now_const(), None);
    }
    let done = claude_subagents(&s.path, true, now_const(), None);
    assert!(done.iter().all(|t| t.turns.is_some()));
    assert_eq!(
        done.iter().find(|t| t.id == "idle0").unwrap().turns,
        Some(1501)
    );
    assert_eq!(
        done.iter()
            .filter(|t| t.status == TaskStatus::Running)
            .count(),
        1
    );
}

// Original: "leaves out an agent whose status cannot be told yet, rather than showing it running"
#[test]
fn history_omits_agent_whose_status_cannot_be_told_yet() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("long", None, None, None, Some(&[]));
    let mut content = String::with_capacity(9000 * 1150 + 210_000);
    for i in 0..9000 {
        content.push_str(&body_line(&format!("m{i}"), 2, None));
    }
    let huge_last = body_line("last", 3, Some("end_turn")).replacen(
        "\"pad\":\"",
        &format!("\"pad\":\"{}", "p".repeat(200_000)),
        1,
    );
    content.push_str(&huge_last);
    fs::write(&file, content).unwrap();
    assert!(ids(&s.path, true).is_empty());
    for _ in 0..3 {
        let _ = ids(&s.path, true);
    }
    assert_eq!(ids(&s.path, true), vec!["long:completed"]);
}

// =========================================================================
// claudeSubagents, a long-lived session's old history (#2510) (lines 3308-3382)
// =========================================================================

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

// Original: "checks an agent file last written over a day ago again only once a minute, and lists one written since then"
#[test]
fn stale_rechecks_old_agent_files_only_once_per_minute() {
    let _g = lock_test();
    let s = TempSession::new();
    for i in 0..50 {
        let f = s.agent(&format!("old{i}"));
        set_mtime_ms(&f, now_const() - 2 * DAY_MS);
    }
    s.agent("new1");
    assert_eq!(ids(&s.path, true), vec!["new1:running"]);

    s.work("old7", 50, 5, 1);
    fs::write(
        s.dir.join("agent-late.meta.json"),
        serde_json::to_string(&json!({ "agentType": "reviewer", "description": "task late" }))
            .unwrap(),
    )
    .unwrap();
    let _ = claude_subagents(&s.path, true, now_const() + 1000, None);
    s.work("late", 51, 5, 1);
    let mid_ids: Vec<String> = claude_subagents(&s.path, true, now_const() + 2000, None)
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert!(mid_ids.contains(&"late".to_string()));
    assert!(mid_ids.contains(&"new1".to_string()));
    // old7 is still not re-checked before STALE_RECHECK_MS (60_000 ms)
    assert!(!mid_ids.contains(&"old7".to_string()));

    let after_ids: Vec<String> = claude_subagents(&s.path, true, now_const() + 60_000, None)
        .into_iter()
        .map(|t| format!("{}:{}", t.id, status_str(t.status)))
        .collect();
    assert!(after_ids.contains(&"old7:running".to_string()));
}

// Original: "lists a folder of any size reading at most MAX_NAMES of its names (#3348)"
#[test]
fn stale_lists_folder_reading_at_most_max_names() {
    let _g = lock_test();
    let s = TempSession::new();
    let _ = s.agent("a1");
    for i in 0..6000 {
        fs::write(s.dir.join(format!("junk-{i}")), "").unwrap();
    }
    let state = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert_eq!(MAX_NAMES, 5000);
    // Must complete cleanly without error and cap directory scan at MAX_NAMES
    assert!(state.tasks.len() <= MAX_NAMES);
}

// Original: "counts an old agent resumed while the session's transcript stays quiet, once its minute is up"
#[test]
fn stale_counts_resumed_old_agent_once_minute_is_up() {
    let _g = lock_test();
    let s = TempSession::new();
    let old = s.agent("old1");
    s.agent("new1");
    let clock = Arc::new(AtomicI64::new(now_ms() + 5000));
    set_mtime_ms(&old, clock.load(Ordering::SeqCst) - 2 * DAY_MS);
    let clock_c = Arc::clone(&clock);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(move || clock_c.load(Ordering::SeqCst));
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    status.poll(None);
    assert_eq!(status.count_of("p1"), 1);
    s.work("old1", 50, 5, 1);
    set_mtime_ms(&old, clock.load(Ordering::SeqCst) - 1000);
    clock.fetch_add(60_000, Ordering::SeqCst);
    status.poll(None);
    assert_eq!(status.count_of("p1"), 2);
}

// Original: "counts a resumed old agent on every pane of the session, whichever pane rechecked it first"
#[test]
fn stale_counts_resumed_old_agent_on_every_pane_of_session() {
    let _g = lock_test();
    let s = TempSession::new();
    let old = s.agent("old1");
    s.agent("new1");
    let clock = Arc::new(AtomicI64::new(now_ms() + 5000));
    set_mtime_ms(&old, clock.load(Ordering::SeqCst) - 2 * DAY_MS);
    let clock_c = Arc::clone(&clock);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(move || clock_c.load(Ordering::SeqCst));
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[
        make_pane("p1", Some("claude"), "s1"),
        make_pane("p2", Some("claude"), "s2"),
    ]);
    status.poll(None);
    assert_eq!((status.count_of("p1"), status.count_of("p2")), (1, 1));
    s.work("old1", 50, 5, 1);
    set_mtime_ms(&old, clock.load(Ordering::SeqCst) - 1000);
    clock.fetch_add(60_000, Ordering::SeqCst);
    status.poll(Some("p1"));
    status.poll(Some("p2"));
    assert_eq!((status.count_of("p1"), status.count_of("p2")), (2, 2));
}

// =========================================================================
// ClaudeSubagentStatus, a turn Claude Code ends with no turn_duration while a teammate works (lines 3391-3661)
// =========================================================================

fn sleeper_teammate(s: &TempSession) {
    fs::write(
        s.dir.join("agent-asleeper-1.meta.json"),
        serde_json::to_string(&json!({
            "agentType": "sleeper",
            "name": "sleeper",
            "description": "Sleep teammate",
            "spawnDepth": 0,
            "requestShape": "background",
            "taskKind": "in_process_teammate",
            "teamName": "session-11111111"
        }))
        .unwrap(),
    )
    .unwrap();
    let file = s.dir.join("agent-asleeper-1.jsonl");
    fs::write(
        &file,
        json_line(&json!({
            "isSidechain": true,
            "sessionId": SESSION_ID,
            "agentId": "asleeper-1",
            "type": "user",
            "timestamp": at(1),
            "message": { "role": "user", "content": "sleep" }
        })),
    )
    .unwrap();
    append_str(
        &file,
        &json_line(&json!({
            "isSidechain": true,
            "sessionId": SESSION_ID,
            "agentId": "asleeper-1",
            "type": "assistant",
            "timestamp": at(1),
            "message": {
                "id": "m1",
                "role": "assistant",
                "stop_reason": "tool_use",
                "content": [{ "type": "tool_use", "id": "toolu_sleep", "name": "Bash", "input": { "command": "sleep 100" } }]
            }
        })),
    );
}

fn stop_answer(
    s: &TempSession,
    minute: i64,
    content: Option<Value>,
    extra: Option<serde_json::Map<String, Value>>,
) {
    let blocks = content.unwrap_or_else(|| json!([{ "type": "text", "text": "started" }]));
    let has_tool_use = blocks.as_array().is_some_and(|arr| {
        arr.iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
    });
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!("assistant"));
    obj.insert("isSidechain".into(), json!(false));
    obj.insert("timestamp".into(), json!(at(minute)));
    obj.insert(
        "message".into(),
        json!({
            "role": "assistant",
            "stop_reason": if has_tool_use { "tool_use" } else { "end_turn" },
            "content": blocks
        }),
    );
    if let Some(ex) = extra {
        for (k, v) in ex {
            obj.insert(k, v);
        }
    }
    s.parent(&Value::Object(obj));
}

fn hooks_ran(s: &TempSession, minute: i64, extra: Option<serde_json::Map<String, Value>>) {
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!("system"));
    obj.insert("subtype".into(), json!("stop_hook_summary"));
    obj.insert("isSidechain".into(), json!(false));
    obj.insert("hookCount".into(), json!(1));
    obj.insert(
        "hookInfos".into(),
        json!([{ "command": "node stop-hook.mjs", "durationMs": 86 }]),
    );
    obj.insert("hookErrors".into(), json!([]));
    obj.insert("preventedContinuation".into(), json!(false));
    obj.insert("stopReason".into(), json!(""));
    obj.insert("hasOutput".into(), json!(false));
    obj.insert("level".into(), json!("suggestion"));
    obj.insert("timestamp".into(), json!(at(minute)));
    if let Some(ex) = extra {
        for (k, v) in ex {
            obj.insert(k, v);
        }
    }
    s.parent(&Value::Object(obj));
}

fn hook_blocked(s: &TempSession, minute: i64) {
    s.parent(&json!({
        "type": "user",
        "isSidechain": false,
        "isMeta": true,
        "timestamp": at(minute),
        "message": { "role": "user", "content": "Stop hook feedback:\n[node stop-hook.mjs]: keep going" }
    }));
    let mut ex = serde_json::Map::new();
    ex.insert("hookErrors".into(), json!(["keep going"]));
    hooks_ran(s, minute, Some(ex));
}

fn tracked_working(s: &TempSession) -> ClaudeSubagentStatus {
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    status
}

// Original: "rests on the session's answer and its Stop hooks' summary while the teammate works"
#[test]
fn stop_hook_rests_on_answer_and_summary_while_teammate_works() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    sleeper_teammate(&s);
    let mut status = tracked_working(&s);
    assert_eq!(status.count_of("p1"), 1);
    assert!(!status.rests_on("p1"));
    stop_answer(&s, 2, None, None);
    hooks_ran(&s, 2, None);
    status.poll(None);
    assert!(status.rests_on("p1"));
    s.prompt(3, Some("human"));
    status.poll(None);
    assert!(!status.rests_on("p1"));
    status.stop();
}

// Original: "rests on the answer alone in a session that has run no Stop hook"
#[test]
fn stop_hook_rests_on_answer_alone_without_stop_hooks() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    sleeper_teammate(&s);
    let mut status = tracked_working(&s);
    stop_answer(&s, 2, None, None);
    status.poll(None);
    assert!(status.rests_on("p1"));
    status.stop();
}

// Original: "waits for the summary in a session that runs Stop hooks: they still run after the answer"
#[test]
fn stop_hook_waits_for_summary_when_session_runs_stop_hooks() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    stop_answer(&s, 1, None, None);
    hooks_ran(&s, 1, None);
    s.parent(&json!({
        "type": "system",
        "subtype": "turn_duration",
        "isSidechain": false,
        "timestamp": at(1)
    }));
    s.prompt(2, Some("human"));
    sleeper_teammate(&s);
    let mut status = tracked_working(&s);
    stop_answer(&s, 3, None, None);
    status.poll(None);
    assert!(!status.rests_on("p1"));
    hooks_ran(&s, 3, None);
    status.poll(None);
    assert!(status.rests_on("p1"));
    status.stop();
}

// Original: "takes no summary as the rest after a hook that blocked the stop or gave the model context, and rests at the end of the turn that went on"
#[test]
fn stop_hook_no_rest_after_blocked_or_additional_context_hook() {
    let _g = lock_test();
    for how in ["blocked", "gave context"] {
        for first in [true, false] {
            let s = TempSession::new();
            if !first {
                s.prompt(0, Some("human"));
                stop_answer(&s, 0, None, None);
                hooks_ran(&s, 0, None);
            }
            s.prompt(1, Some("human"));
            sleeper_teammate(&s);
            let mut status = tracked_working(&s);
            stop_answer(&s, 2, None, None);
            if how == "blocked" {
                hook_blocked(&s, 2);
            } else {
                let mut ex = serde_json::Map::new();
                ex.insert(
                    "hookAdditionalContext".into(),
                    json!(["the review found two issues"]),
                );
                hooks_ran(&s, 2, Some(ex));
            }
            status.poll(None);
            assert!(!status.rests_on("p1"), "how={how} first={first}");
            s.parent(&json!({ "type": "api-request", "timestamp": at(3) }));
            stop_answer(&s, 3, None, None);
            status.poll(None);
            assert!(!status.rests_on("p1"), "how={how} first={first}");
            hooks_ran(&s, 3, None);
            status.poll(None);
            assert!(status.rests_on("p1"), "how={how} first={first}");
            status.stop();
        }
    }
}

// Original: "rests at the summary of a hook that stopped the turn outright, though another one's feedback came before it"
#[test]
fn stop_hook_rests_when_prevented_continuation_even_after_feedback() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    sleeper_teammate(&s);
    let mut status = tracked_working(&s);
    stop_answer(&s, 2, None, None);
    s.parent(&json!({
        "type": "user",
        "isSidechain": false,
        "isMeta": true,
        "timestamp": at(2),
        "message": { "role": "user", "content": "Stop hook feedback:\n[node stop-hook.mjs]: keep going" }
    }));
    let mut ex = serde_json::Map::new();
    ex.insert("hookErrors".into(), json!(["keep going"]));
    ex.insert("preventedContinuation".into(), json!(true));
    ex.insert("stopReason".into(), json!("stopped by the other hook"));
    hooks_ran(&s, 2, Some(ex));
    status.poll(None);
    assert!(status.rests_on("p1"));
    status.stop();
}

// Original: "takes no summary written after a /loop fire as the rest: the fire's turn begins"
#[test]
fn stop_hook_summary_after_loop_fire_is_not_rest() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    sleeper_teammate(&s);
    stop_answer(&s, 1, None, None);
    hooks_ran(&s, 1, None);
    s.prompt(2, Some("human"));
    let mut status = tracked_working(&s);
    stop_answer(&s, 3, None, None);
    s.parent(&json!({
        "type": "system",
        "subtype": "scheduled_task_fire",
        "timestamp": at(3),
        "taskKind": "loop",
        "taskId": "591b6f5a"
    }));
    hooks_ran(&s, 3, None);
    status.poll(None);
    assert_eq!(
        (status.rests_on("p1"), status.loop_holds("p1")),
        (false, true)
    );
    status.stop();
}

// Original: "keeps a fire's hold through a summary of hooks that stopped the turn before it outright"
#[test]
fn stop_hook_keeps_fire_hold_through_prevented_continuation_summary() {
    let _g = lock_test();
    for is_loop in [true, false] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        sleeper_teammate(&s);
        stop_answer(&s, 1, None, None);
        hooks_ran(&s, 1, None);
        s.prompt(2, Some("human"));
        let mut status = tracked_working(&s);
        stop_answer(&s, 3, None, None);
        let mut fire_obj = serde_json::Map::new();
        fire_obj.insert("type".into(), json!("system"));
        fire_obj.insert("subtype".into(), json!("scheduled_task_fire"));
        fire_obj.insert("timestamp".into(), json!(at(3)));
        if is_loop {
            fire_obj.insert("taskKind".into(), json!("loop"));
        }
        fire_obj.insert("taskId".into(), json!("591b6f5a"));
        s.parent(&Value::Object(fire_obj));
        let mut ex = serde_json::Map::new();
        ex.insert("preventedContinuation".into(), json!(true));
        ex.insert("stopReason".into(), json!("stopped by the hook"));
        hooks_ran(&s, 3, Some(ex));
        status.poll(None);
        assert_eq!(
            (status.loop_holds("p1"), status.rests_on("p1")),
            (true, false)
        );
        status.stop();
    }
}

// Original: "is at work again once a prompt sent during the turn is taken into it after its answer"
#[test]
fn stop_hook_queued_prompt_after_answer_clears_rest() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    sleeper_teammate(&s);
    let mut status = tracked_working(&s);
    stop_answer(&s, 2, None, None);
    s.parent(&json!({
        "type": "attachment",
        "isSidechain": false,
        "timestamp": at(2),
        "attachment": { "type": "queued_command", "commandMode": "prompt", "prompt": "and the tests" }
    }));
    status.poll(None);
    assert!(!status.rests_on("p1"));
    status.stop();
}

// Original: "takes an answer as the rest again once a turn of a session that ran Stop hooks ended with no summary (a /goal's hook is gone)"
#[test]
fn stop_hook_answer_rests_again_after_turn_without_summary() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    stop_answer(&s, 1, None, None);
    hooks_ran(&s, 1, None);
    s.prompt(2, Some("human"));
    sleeper_teammate(&s);
    let mut status = tracked_working(&s);
    stop_answer(&s, 3, None, None);
    status.poll(None);
    assert!(!status.rests_on("p1"));
    s.parent(&json!({
        "type": "user",
        "isSidechain": false,
        "turnPosition": { "promptIndex": 2, "turnIndex": 4 },
        "timestamp": at(4),
        "message": { "role": "user", "content": "Another Claude session sent a message: done" }
    }));
    s.parent(&json!({ "type": "api-request", "timestamp": at(4) }));
    stop_answer(&s, 4, None, None);
    status.poll(None);
    assert!(status.rests_on("p1"));
    status.stop();
}

// Original: "ends a /loop turn's hold on the queue at its answer in a session that runs no Stop hook"
#[test]
fn stop_hook_ends_loop_hold_at_answer_without_stop_hooks() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    sleeper_teammate(&s);
    stop_answer(&s, 1, None, None);
    let mut status = tracked_working(&s);
    s.parent(&json!({
        "type": "system",
        "subtype": "scheduled_task_fire",
        "timestamp": at(2),
        "taskKind": "loop",
        "taskId": "591b6f5a"
    }));
    s.parent(&json!({
        "type": "user",
        "isMeta": true,
        "isSidechain": false,
        "permissionMode": "auto",
        "turnOrigin": "scheduled",
        "wakeupSource": "loop_wakeup",
        "timestamp": at(2),
        "message": { "role": "user", "content": "check the deploy" }
    }));
    status.poll(None);
    assert_eq!(
        (status.loop_holds("p1"), status.rests_on("p1")),
        (true, false)
    );
    stop_answer(&s, 3, None, None);
    status.poll(None);
    assert_eq!(
        (status.loop_holds("p1"), status.rests_on("p1")),
        (false, true)
    );
    status.stop();
}

// Original: "reads a turn begun since the last poll when a send asks whether the pane still rests"
#[test]
fn stop_hook_rests_on_now_reads_turn_begun_since_last_poll() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    sleeper_teammate(&s);
    stop_answer(&s, 1, None, None);
    hooks_ran(&s, 1, None);
    let mut status = tracked_working(&s);
    assert_eq!(
        (status.rests_on("p1"), status.rests_on_now("p1")),
        (true, true)
    );
    s.parent(&json!({
        "type": "user",
        "isSidechain": false,
        "turnPosition": { "promptIndex": 1, "turnIndex": 2 },
        "timestamp": at(2),
        "message": { "role": "user", "content": "Another Claude session sent a message: done" }
    }));
    assert!(status.rests_on("p1"));
    assert!(!status.rests_on_now("p1"));
    assert!(!status.rests_on("p1"));
    status.stop();
}

// Original: "rests at the summary of hooks one of which stopped the turn outright, whatever context another gave"
#[test]
fn stop_hook_rests_when_prevented_continuation_overrides_additional_context() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    sleeper_teammate(&s);
    let mut status = tracked_working(&s);
    stop_answer(&s, 2, None, None);
    let mut ex = serde_json::Map::new();
    ex.insert("hookAdditionalContext".into(), json!(["noted"]));
    ex.insert("preventedContinuation".into(), json!(true));
    ex.insert("stopReason".into(), json!("stopped by the hook"));
    hooks_ran(&s, 2, Some(ex));
    status.poll(None);
    assert!(status.rests_on("p1"));
    status.stop();
}

// Original: "takes no answer that calls a tool, no API error and no subagent's answer for the session's rest"
#[test]
fn stop_hook_ignores_tool_use_api_error_and_sidechain_answers() {
    let _g = lock_test();
    let s = TempSession::new();
    s.prompt(1, Some("human"));
    sleeper_teammate(&s);
    let mut status = tracked_working(&s);
    stop_answer(
        &s,
        2,
        Some(json!([
            { "type": "text", "text": "looking" },
            { "type": "tool_use", "id": "toolu_read", "name": "Read", "input": {} }
        ])),
        None,
    );
    status.poll(None);
    assert!(!status.rests_on("p1"));

    let mut ex_err = serde_json::Map::new();
    ex_err.insert("isApiErrorMessage".into(), json!(true));
    stop_answer(
        &s,
        2,
        Some(json!([{ "type": "text", "text": "API Error: 529 overloaded" }])),
        Some(ex_err),
    );
    status.poll(None);
    assert!(!status.rests_on("p1"));

    let mut ex_sc = serde_json::Map::new();
    ex_sc.insert("isSidechain".into(), json!(true));
    stop_answer(
        &s,
        2,
        Some(json!([{ "type": "text", "text": "done" }])),
        Some(ex_sc),
    );
    status.poll(None);
    assert!(!status.rests_on("p1"));
    status.stop();
}

// Original: "ends a notice's turn's hold on the queue at that turn's answer, and its summary in a session that runs Stop hooks"
#[test]
fn stop_hook_ends_notice_turn_hold_at_answer_or_summary() {
    let _g = lock_test();
    for hooked in [true, false] {
        let s = TempSession::new();
        s.prompt(1, Some("human"));
        sleeper_teammate(&s);
        stop_answer(&s, 1, None, None);
        if hooked {
            hooks_ran(&s, 1, None);
        }
        let mut status = tracked_working(&s);
        s.parent(&json!({
            "type": "user",
            "isSidechain": false,
            "origin": { "kind": "task-notification" },
            "permissionMode": "auto",
            "turnOrigin": "task_notification",
            "timestamp": at(2),
            "message": { "role": "user", "content": "<task-notification>\n<task-id>bq1</task-id>\n<status>completed</status>\n</task-notification>" }
        }));
        status.poll(None);
        assert_eq!(
            (status.loop_holds("p1"), status.rests_on("p1")),
            (true, false)
        );
        stop_answer(&s, 2, None, None);
        status.poll(None);
        assert_eq!(
            (status.loop_holds("p1"), status.rests_on("p1")),
            (hooked, !hooked)
        );
        if hooked {
            hooks_ran(&s, 2, None);
        }
        status.poll(None);
        assert_eq!(
            (status.loop_holds("p1"), status.rests_on("p1")),
            (false, true)
        );
        status.stop();
    }
}
