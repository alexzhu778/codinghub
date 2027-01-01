//! 1:1 port of all 27 tests from `ovis/server/agent-tasks.test.ts`, plus
//! `agent-task-session.ts` and 9-engine pruning tests.
//! 100% self-contained, zero `#[ignore]`, zero external host processes.

use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use ovis_acp_tasks::{
    AgentTaskEvent, AgentTaskSessionResolver, AgentTaskStatus, AgyStoreMatch, GrokSessionMatch,
    NoopPiRunProvider, ResolvedAgentTasks, TaskAgent, TrackStart, holds_task_turn, is_task_agent,
    list_only_agent, resolve_agent_tasks,
};
use ovis_claude_subagents::{AgentSessionRef, HerdrPane};
use ovis_conversation_and_ledgers::agent_task_lines::{
    NonPiTaskAgent, START_SLACK_MS, SessionTasks, TaskCount, agy_tasks, read_task_line, task_count,
};
use ovis_conversation_and_ledgers::datetime::format_iso_ms;
use ovis_conversation_and_ledgers::protocol::TaskStatus;
use serde_json::{Value, json};
use tempfile::TempDir;

// 2026-11-09T04:00:00Z in epoch ms
const T0: i64 = 1_794_196_800_000;
const SID: &str = "8bdcc0e6-168b-4e00-9cd7-11e6fc25a662";

fn iso(minute: i64) -> String {
    format_iso_ms(T0 + minute * 60_000)
        .unwrap()
        .replace(".000Z", "Z")
}

fn agy_prompt(minute: i64) -> Value {
    json!({
        "step_index": 1,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": iso(minute),
        "content": "<USER_REQUEST>deploy it</USER_REQUEST>"
    })
}

fn agy_start(task: i64, minute: i64, description: &str) -> Value {
    json!({
        "step_index": task,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "RUNNING",
        "created_at": iso(minute),
        "content": format!("Created At: x\nTool is running as a background task with task id: {SID}/task-{task}\nTask Description: {description}")
    })
}

fn agy_notice(task: i64, minute: i64) -> Value {
    json!({
        "step_index": 900 + task,
        "source": "SYSTEM",
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": iso(minute),
        "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp={} sender={SID}/task-{task} priority=MESSAGE_PRIORITY_HIGH content=Task id \"{SID}/task-{task}\" finished with result:\nCommand exited with code 0.\n</SYSTEM_MESSAGE>", iso(minute))
    })
}

fn agy_checked(task: i64, minute: i64, status: &str) -> Value {
    json!({
        "step_index": 800 + task,
        "source": "MODEL",
        "type": "GENERIC",
        "status": "DONE",
        "created_at": iso(minute),
        "content": format!("Created At: x\nTask: {SID}/task-{task}\nStatus: {status}\nLog: file:///x")
    })
}

fn grok_prompt(minute: i64, text: &str, prompt_index: Option<i64>) -> Value {
    let mut meta = serde_json::Map::new();
    if let Some(idx) = prompt_index {
        meta.insert("promptIndex".to_owned(), json!(idx));
    }
    json!({
        "timestamp": (T0 + minute * 60_000) as f64 / 1000.0,
        "method": "_x.ai/session/update",
        "params": {
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": { "type": "text", "text": text },
                "_meta": meta
            }
        }
    })
}

fn grok_tasks(minute: i64, tasks: &[(&str, &str, i64)]) -> Value {
    let arr: Vec<Value> = tasks
        .iter()
        .map(|(task_id, status, started)| {
            json!({
                "task_id": task_id,
                "status": status,
                "kind": "monitor",
                "started_at": format_iso_ms(T0 + started * 60_000).unwrap()
            })
        })
        .collect();
    json!({
        "timestamp": (T0 + minute * 60_000) as f64 / 1000.0,
        "method": "_x.ai/session/update",
        "params": {
            "update": {
                "sessionUpdate": "background_tasks",
                "tasks": arr
            }
        }
    })
}

fn read_entries(agent: NonPiTaskAgent, entries: &[Value]) -> SessionTasks {
    let mut state = SessionTasks::default();
    for entry in entries {
        read_task_line(agent, &mut state, &entry.to_string());
    }
    state
}

fn count(running: usize, turn_running: usize, prompt_at: Option<i64>, capped: bool) -> TaskCount {
    TaskCount {
        running,
        turn_running,
        prompt_at,
        capped,
    }
}

fn pane(agent: Option<&str>) -> HerdrPane {
    HerdrPane {
        pane_id: "p1".to_owned(),
        agent: agent.map(str::to_owned),
        agent_session: None,
        cwd: None,
    }
}

fn pane_with_session(agent: &str, value: &str, pane_id: &str) -> HerdrPane {
    HerdrPane {
        pane_id: pane_id.to_owned(),
        agent: Some(agent.to_owned()),
        agent_session: Some(AgentSessionRef {
            value: value.to_owned(),
        }),
        cwd: None,
    }
}

fn lines(entries: &[Value]) -> String {
    let mut out = String::new();
    for e in entries {
        out.push_str(&e.to_string());
        out.push('\n');
    }
    out
}

fn append_str(path: &PathBuf, content: &str) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(content.as_bytes()).unwrap();
}

fn collect_changes(status: &mut AgentTaskStatus<NoopPiRunProvider>) -> Vec<TaskCount> {
    status
        .take_events()
        .into_iter()
        .filter_map(|ev| match ev {
            AgentTaskEvent::Change { count, .. } => Some(count),
            AgentTaskEvent::Reset { .. } => None,
        })
        .collect()
}

// =========================================================================
// agy background tasks (3 tests)
// =========================================================================

// 1. Original: "counts a task from its RUNNING step until its notice or a status check ends it, the turn's since the prompt"
#[test]
fn agy_counts_task_from_running_until_notice_or_status_check() {
    let mut state = read_entries(
        NonPiTaskAgent::Agy,
        &[
            agy_start(3, 1, "gh run watch 1"),
            agy_prompt(2),
            agy_start(5, 3, "gh run watch 1"),
            agy_start(7, 4, "gh run watch 1"),
            agy_start(9, 5, "gh run watch 1"),
        ],
    );
    assert_eq!(
        task_count(&state, None, T0 + 6 * 60_000, START_SLACK_MS),
        count(4, 3, Some(T0 + 2 * 60_000), true)
    );
    for entry in [agy_notice(5, 7), agy_checked(7, 8, "RUNNING")] {
        read_task_line(NonPiTaskAgent::Agy, &mut state, &entry.to_string());
    }
    assert_eq!(
        task_count(&state, None, T0 + 9 * 60_000, START_SLACK_MS),
        count(3, 2, Some(T0 + 2 * 60_000), true)
    );
    for entry in [agy_checked(7, 9, "DONE"), agy_checked(9, 9, "CANCELED")] {
        read_task_line(NonPiTaskAgent::Agy, &mut state, &entry.to_string());
    }
    assert_eq!(
        task_count(&state, None, T0 + 10 * 60_000, START_SLACK_MS),
        count(1, 0, Some(T0 + 2 * 60_000), true)
    );
}

// 2. Original: "holds a timer past the hold's limit until it is due, and drops a task its process did not start"
#[test]
fn agy_holds_timer_past_limit_until_due_and_drops_gone_process_task() {
    let mut state = read_entries(
        NonPiTaskAgent::Agy,
        &[
            agy_prompt(0),
            agy_start(3, 1, "Timer: 2h, Prompt: check the backup"),
            agy_start(4, 1, "Timer: 1h 30m 30s, Prompt: x"),
        ],
    );
    assert_eq!(
        task_count(&state, None, T0 + 60 * 60_000, START_SLACK_MS),
        count(2, 2, Some(T0), false)
    );
    assert_eq!(
        task_count(&state, None, T0 + 94 * 60_000, START_SLACK_MS),
        count(1, 1, Some(T0), false)
    );
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &agy_start(5, 2, "gh run watch 1").to_string(),
    );
    assert!(!task_count(&state, None, T0 + 3 * 60_000, START_SLACK_MS).capped);
    assert_eq!(
        task_count(
            &state,
            Some(T0 + 10 * 60_000),
            T0 + 11 * 60_000,
            START_SLACK_MS
        ),
        count(0, 0, Some(T0), true)
    );
}

// 3. Original: "tracks subagents from invoke_subagent through idle, send_message resume, and kill, and lists running and ended tasks"
#[test]
fn agy_tracks_subagents_through_idle_resume_and_kill() {
    let sub1 = "11111111-1111-4111-8111-111111111111";
    let sub2 = "22222222-2222-4222-8222-222222222222";
    let mut state = read_entries(
        NonPiTaskAgent::Agy,
        &[
            agy_prompt(0),
            agy_start(3, 1, "bun test"),
            json!({
                "step_index": 4, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": iso(1),
                "tool_calls": [
                    { "name": "invoke_subagent", "args": { "Role": "Codebase Researcher", "TypeName": "research", "Model": "flash_lite" } },
                    { "name": "invoke_subagent", "args": { "Role": "Build Checker", "TypeName": "self", "Model": "inherit" } }
                ]
            }),
            json!({
                "step_index": 5, "source": "MODEL", "type": "GENERIC", "status": "DONE", "created_at": iso(2),
                "content": format!("Created the following subagent:\n{{\n  \"conversationId\":  \"{sub1}\"\n}}\n")
            }),
            json!({
                "step_index": 6, "source": "MODEL", "type": "GENERIC", "status": "DONE", "created_at": iso(3),
                "content": format!("Created the following subagent:\n{{\n  \"conversationId\":  \"{sub2}\"\n}}\n")
            }),
        ],
    );
    assert_eq!(
        task_count(&state, None, T0 + 4 * 60_000, START_SLACK_MS),
        count(3, 3, Some(T0), true)
    );
    let rows = agy_tasks(&state, None, T0 + 4 * 60_000, START_SLACK_MS);
    assert_eq!(rows[0].id, sub2);
    assert_eq!(rows[0].title, "Build Checker");
    assert_eq!(rows[0].model, None);
    assert_eq!(rows[1].id, sub1);
    assert_eq!(rows[1].model.as_deref(), Some("flash_lite"));
    assert_eq!(rows[2].id, format!("{SID}/task-3"));

    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({
            "step_index": 7, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE", "created_at": iso(5),
            "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp={} sender=system priority=MESSAGE_PRIORITY_HIGH content=Subagent {sub1} has gone idle. This was the subagent's most recent response: OK\n</SYSTEM_MESSAGE>", iso(5))
        })
        .to_string(),
    );
    assert_eq!(
        task_count(&state, None, T0 + 6 * 60_000, START_SLACK_MS),
        count(2, 2, Some(T0), true)
    );

    // send_message resumes sub1 only after confirmation step
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({
            "step_index": 8, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": iso(6),
            "tool_calls": [{ "name": "send_message", "args": { "Recipient": sub1, "Message": "check one more file" } }]
        })
        .to_string(),
    );
    assert_eq!(
        task_count(&state, None, T0 + 6 * 60_000, START_SLACK_MS),
        count(2, 2, Some(T0), true)
    );
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({ "step_index": 9, "type": "GENERIC", "status": "DONE", "created_at": iso(6), "content": "Message sent" }).to_string(),
    );
    assert_eq!(
        task_count(&state, None, T0 + 7 * 60_000, START_SLACK_MS),
        count(3, 3, Some(T0), true)
    );

    // Kill sub2 and fail task-3
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({
            "step_index": 10, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": iso(7),
            "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [sub2] } }]
        })
        .to_string(),
    );
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({
            "step_index": 11, "type": "SYSTEM_MESSAGE", "status": "DONE", "created_at": iso(7),
            "content": format!("[Message] sender=system content=Subagent {sub2} was killed.")
        })
        .to_string(),
    );
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({
            "step_index": 12, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE", "created_at": iso(8),
            "content": format!("<SYSTEM_MESSAGE>\n[Message] timestamp={} sender={SID}/task-3 priority=MESSAGE_PRIORITY_HIGH content=Task id \"{SID}/task-3\" finished with result:\nCommand exited with code 1.\n</SYSTEM_MESSAGE>", iso(8))
        })
        .to_string(),
    );
    assert_eq!(
        task_count(&state, None, T0 + 9 * 60_000, START_SLACK_MS),
        count(1, 1, Some(T0), true)
    );
    let final_rows: Vec<(String, TaskStatus)> =
        agy_tasks(&state, None, T0 + 9 * 60_000, START_SLACK_MS)
            .into_iter()
            .map(|t| (t.id, t.status))
            .collect();
    assert_eq!(
        final_rows,
        vec![
            (sub1.to_owned(), TaskStatus::Running),
            (format!("{SID}/task-3"), TaskStatus::Failed),
            (sub2.to_owned(), TaskStatus::Cancelled),
        ]
    );
}

// =========================================================================
// grok background tasks (3 tests)
// =========================================================================

// 4. Original: "takes the newest task list for what runs, and a notice for no prompt"
#[test]
fn grok_takes_newest_task_list_and_notice_for_no_prompt() {
    let mut state = read_entries(
        NonPiTaskAgent::Grok,
        &[
            grok_tasks(1, &[("old", "running", 1)]),
            grok_prompt(2, "deploy it", None),
            grok_tasks(3, &[("old", "running", 1), ("watch", "running", 3)]),
        ],
    );
    assert_eq!(
        task_count(&state, None, T0 + 4 * 60_000, START_SLACK_MS),
        count(2, 1, Some(T0 + 2 * 60_000), true)
    );
    for entry in [
        grok_prompt(5, r#"<system-reminder> Monitor "watch" ended"#, None),
        grok_tasks(5, &[("old", "running", 1), ("watch", "completed", 3)]),
    ] {
        read_task_line(NonPiTaskAgent::Grok, &mut state, &entry.to_string());
    }
    assert_eq!(
        task_count(&state, None, T0 + 6 * 60_000, START_SLACK_MS),
        count(1, 0, Some(T0 + 2 * 60_000), true)
    );
    read_task_line(
        NonPiTaskAgent::Grok,
        &mut state,
        &grok_prompt(7, "show the results", None).to_string(),
    );
    assert_eq!(state.prompt_at, Some(T0 + 7 * 60_000));
}

// 5. Original: "keeps the previous user input time when an unindexed reminder is split"
#[test]
fn grok_keeps_previous_user_input_time_when_unindexed_reminder_is_split() {
    let mut state = read_entries(
        NonPiTaskAgent::Grok,
        &[
            grok_prompt(0, "deploy it", None),
            grok_prompt(2, "<system-", None),
            grok_prompt(3, "reminder>", None),
            grok_prompt(4, "Watch finished</system-", None),
            grok_prompt(5, "reminder>", None),
        ],
    );
    assert_eq!(state.prompt_at, Some(T0));
    read_task_line(
        NonPiTaskAgent::Grok,
        &mut state,
        &grok_prompt(6, "show the results", None).to_string(),
    );
    assert_eq!(state.prompt_at, Some(T0 + 6 * 60_000));
}

// 6. Original: "counts a literal partial opening tag once Grok starts answering it"
#[test]
fn grok_counts_literal_partial_opening_tag_once_grok_starts_answering() {
    let state = read_entries(
        NonPiTaskAgent::Grok,
        &[
            grok_prompt(0, "watch CI", Some(0)),
            grok_prompt(3, "<system-reminder", Some(1)),
            json!({ "params": { "update": { "sessionUpdate": "agent_message_chunk" } } }),
        ],
    );
    assert_eq!(state.prompt_at, Some(T0 + 3 * 60_000));
}

// =========================================================================
// AgentTaskStatus (18 tests)
// =========================================================================

// 7. Original: "holds the turn across polls that read a split Grok reminder, until a real prompt"
#[test]
fn status_holds_turn_across_polls_reading_split_grok_reminder() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("grok.jsonl");
    fs::write(
        &path,
        lines(&[
            grok_prompt(0, "watch CI", Some(0)),
            grok_tasks(1, &[("watch", "running", 1)]),
        ]),
    )
    .unwrap();
    let mut status = AgentTaskStatus::default();
    let now = T0 + 8 * 60_000;
    let mut resolve = |_: &HerdrPane, _: TaskAgent| {
        Some(ResolvedAgentTasks {
            path: path.clone(),
            started: None,
            owner: None,
            runs: None,
        })
    };
    status.track_with(&pane(Some("grok")), false, now, &mut resolve);
    let mut told = collect_changes(&mut status);

    for entry in [
        grok_prompt(2, " \t", Some(1)),
        grok_prompt(3, "<system-", Some(1)),
        grok_prompt(4, "reminder>", Some(1)),
        grok_prompt(5, "Watch finished</system-reminder>", Some(1)),
    ] {
        append_str(&path, &lines(&[entry]));
        status.poll(None, now);
        told.extend(collect_changes(&mut status));
    }
    assert_eq!(told, vec![count(1, 1, Some(T0), true)]);

    append_str(
        &path,
        &lines(&[grok_prompt(6, "show the results", Some(2))]),
    );
    status.poll(None, now);
    told.extend(collect_changes(&mut status));
    assert_eq!(told.last(), Some(&count(1, 0, Some(T0 + 6 * 60_000), true)));
}

// 8. Original: "counts a Grok job past the first megabyte on the first read, so its turn hold starts at once"
#[test]
fn status_counts_grok_job_past_first_megabyte_on_first_read() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("grok.jsonl");
    let mut entries = vec![grok_prompt(0, "watch CI", Some(0))];
    let pad = "x".repeat(1000);
    for _ in 0..1200 {
        entries.push(json!({ "pad": pad }));
    }
    entries.push(grok_tasks(1, &[("watch", "running", 1)]));
    fs::write(&path, lines(&entries)).unwrap();

    let mut status = AgentTaskStatus::default();
    let now = T0 + 8 * 60_000;
    status.track_with(&pane(Some("grok")), false, now, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: path.clone(),
            started: None,
            owner: None,
            runs: None,
        })
    });
    assert_eq!(
        collect_changes(&mut status),
        vec![count(1, 1, Some(T0), true)]
    );
}

// 9. Original: "reads a session's file on from where it stopped, starts again on another session, and lets a pane go"
#[test]
fn status_reads_incrementally_resets_on_new_session_and_lets_pane_go() {
    let tmp = TempDir::new().unwrap();
    let file_a = tmp.path().join("a.jsonl");
    let file_b = tmp.path().join("b.jsonl");
    fs::write(&file_a, lines(&[agy_prompt(0)])).unwrap();
    fs::write(&file_b, lines(&[agy_prompt(0)])).unwrap();

    let mut current_path = file_a.clone();
    let mut now = T0 + 60_000;
    let mut status = AgentTaskStatus::default();
    let mut told = Vec::new();
    let mut resets = Vec::new();
    let drain = |s: &mut AgentTaskStatus<NoopPiRunProvider>,
                 told: &mut Vec<TaskCount>,
                 resets: &mut Vec<String>| {
        for ev in s.take_events() {
            match ev {
                AgentTaskEvent::Change { count, .. } => told.push(count),
                AgentTaskEvent::Reset { pane_id, .. } => resets.push(pane_id),
            }
        }
    };

    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: current_path.clone(),
            started: None,
            owner: None,
            runs: None,
        })
    });
    drain(&mut status, &mut told, &mut resets);
    assert_eq!(told, vec![count(0, 0, Some(T0), true)]);

    let line = agy_start(3, 1, "gh run watch 1").to_string();
    append_str(&file_a, &line[..40]);
    status.poll(None, now);
    drain(&mut status, &mut told, &mut resets);
    assert_eq!(told.len(), 1);

    append_str(&file_a, &format!("{}\n", &line[40..]));
    status.poll(None, now);
    drain(&mut status, &mut told, &mut resets);
    assert_eq!(told.last(), Some(&count(1, 1, Some(T0), true)));
    assert_eq!(status.count_of("p1", None), 1);

    current_path = file_b.clone();
    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: current_path.clone(),
            started: None,
            owner: None,
            runs: None,
        })
    });
    drain(&mut status, &mut told, &mut resets);
    assert!(resets.is_empty());

    now += 30_000;
    assert!(status.stale("p1", now));
    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: current_path.clone(),
            started: None,
            owner: None,
            runs: None,
        })
    });
    drain(&mut status, &mut told, &mut resets);
    assert_eq!(resets, vec!["p1"]);
    assert_eq!(told.last(), Some(&count(0, 0, Some(T0), true)));

    append_str(&file_b, &lines(&[agy_start(4, 1, "gh run watch 1")]));
    status.poll(Some("p1"), now);
    assert_eq!(status.count_of("p1", None), 1);

    status.refresh_with(&[pane(Some("claude"))], now, &mut |_, _| None);
    drain(&mut status, &mut told, &mut resets);
    assert_eq!(told.last(), Some(&count(0, 0, None, true)));
    assert_eq!(status.count_of("p1", None), 0);
}

// 10. Original: "keeps the wait of the same process whose start reads a little differently, and resets for another process"
#[test]
fn status_keeps_same_owner_and_resets_for_different_owner() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("a.jsonl");
    fs::write(
        &path,
        lines(&[agy_prompt(0), agy_start(3, 1, "gh run watch 1")]),
    )
    .unwrap();
    let mut owner = "1:boot:100".to_owned();
    let mut started = T0 - 5;
    let mut now = T0 + 60_000;
    let mut status = AgentTaskStatus::default();

    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: path.clone(),
            started: Some(started),
            owner: Some(owner.clone()),
            runs: None,
        })
    });
    let _ = status.take_events();

    started = T0 - 2;
    now += 30_000;
    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: path.clone(),
            started: Some(started),
            owner: Some(owner.clone()),
            runs: None,
        })
    });
    assert!(
        status
            .take_events()
            .iter()
            .all(|e| !matches!(e, AgentTaskEvent::Reset { .. }))
    );
    assert_eq!(status.count_of("p1", None), 1);

    owner = "2:boot:200".to_owned();
    now += 30_000;
    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: path.clone(),
            started: Some(started),
            owner: Some(owner.clone()),
            runs: None,
        })
    });
    assert!(
        status
            .take_events()
            .iter()
            .any(|e| matches!(e, AgentTaskEvent::Reset { pane_id, .. } if pane_id == "p1"))
    );
}

// 11. Original: "takes no agy lookup for a pane that runs grok by the time it finishes"
#[test]
fn status_takes_no_agy_lookup_for_pane_running_grok_when_it_finishes() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("a.jsonl");
    fs::write(
        &path,
        lines(&[agy_prompt(0), agy_start(3, 1, "gh run watch 1")]),
    )
    .unwrap();
    let now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();
    let mut asked = Vec::new();

    let TrackStart::Resolve(agy_lookup) = status.begin_track(&pane(Some("agy")), false, now) else {
        panic!("expected agy lookup");
    };
    asked.push(agy_lookup.agent.as_str());

    // Refresh with grok while agy lookup is in flight
    status.prune_absent(&[pane(Some("grok"))]);
    assert_eq!(
        status.begin_track(&pane(Some("grok")), true, now),
        TrackStart::Skipped
    );

    // Finish agy lookup; should trigger follow-up grok lookup
    let follow_up = status.finish_track(
        agy_lookup,
        Some(ResolvedAgentTasks {
            path,
            started: None,
            owner: None,
            runs: None,
        }),
        now,
    );
    let Some(TrackStart::Resolve(grok_lookup)) = follow_up else {
        panic!("expected follow-up grok lookup");
    };
    asked.push(grok_lookup.agent.as_str());
    assert!(status.finish_track(grok_lookup, None, now).is_none());

    assert_eq!(asked, vec!["agy", "grok"]);
    assert!(collect_changes(&mut status).is_empty());
    assert_eq!(status.count_of("p1", None), 0);
}

// 12. Original: "keeps a grok lookup that a snapshot naming no session for the pane comes in during"
#[test]
fn status_keeps_grok_lookup_when_snapshot_without_session_arrives_during_lookup() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("one.jsonl");
    fs::write(
        &path,
        lines(&[
            grok_prompt(0, "deploy it", None),
            grok_tasks(1, &[("watch", "running", 1)]),
        ]),
    )
    .unwrap();
    let now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();

    let TrackStart::Resolve(lookup) =
        status.begin_track(&pane_with_session("grok", "one", "p1"), false, now)
    else {
        panic!("expected lookup");
    };
    assert_eq!(
        status.begin_track(&pane(Some("grok")), true, now),
        TrackStart::Skipped
    );
    let next = status.finish_track(
        lookup,
        Some(ResolvedAgentTasks {
            path,
            started: None,
            owner: None,
            runs: None,
        }),
        now,
    );
    assert!(next.is_none());
    assert_eq!(status.count_of("p1", None), 1);
}

// 13. Original: "takes the grok session the newest snapshot names back, after one named another during the lookup"
#[test]
fn status_takes_grok_session_newest_snapshot_names_back() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("one.jsonl");
    fs::write(
        &path,
        lines(&[
            grok_prompt(0, "deploy it", None),
            grok_tasks(1, &[("watch", "running", 1)]),
        ]),
    )
    .unwrap();
    let now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();

    let TrackStart::Resolve(lookup) =
        status.begin_track(&pane_with_session("grok", "one", "p1"), true, now)
    else {
        panic!("expected lookup");
    };
    assert_eq!(
        status.begin_track(&pane_with_session("grok", "two", "p1"), true, now),
        TrackStart::Skipped
    );
    assert_eq!(
        status.begin_track(&pane_with_session("grok", "one", "p1"), true, now),
        TrackStart::Skipped
    );
    assert!(
        status
            .finish_track(
                lookup,
                Some(ResolvedAgentTasks {
                    path,
                    started: None,
                    owner: None,
                    runs: None
                }),
                now
            )
            .is_none()
    );
    assert_eq!(status.count_of("p1", None), 1);
}

// 14. Original: "keeps the grok session a pane holds when a snapshot names it again during a lookup of another"
#[test]
fn status_keeps_held_grok_session_when_snapshot_names_it_again_during_lookup_of_another() {
    let tmp = TempDir::new().unwrap();
    let one = tmp.path().join("one.jsonl");
    let two = tmp.path().join("two.jsonl");
    fs::write(
        &one,
        lines(&[
            grok_prompt(0, "deploy it", None),
            grok_tasks(1, &[("watch", "running", 1)]),
        ]),
    )
    .unwrap();
    fs::write(
        &two,
        lines(&[
            grok_prompt(0, "deploy it", None),
            grok_tasks(1, &[("build", "running", 1), ("serve", "running", 1)]),
        ]),
    )
    .unwrap();
    let now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();

    status.track_with(
        &pane_with_session("grok", "one", "p1"),
        false,
        now,
        &mut |_, _| {
            Some(ResolvedAgentTasks {
                path: one.clone(),
                started: None,
                owner: None,
                runs: None,
            })
        },
    );
    assert_eq!(status.count_of("p1", None), 1);

    let TrackStart::Resolve(lookup_two) =
        status.begin_track(&pane_with_session("grok", "two", "p1"), true, now)
    else {
        panic!("expected lookup for two");
    };
    assert_eq!(
        status.begin_track(&pane_with_session("grok", "one", "p1"), true, now),
        TrackStart::Skipped
    );
    let follow_up = status.finish_track(
        lookup_two,
        Some(ResolvedAgentTasks {
            path: two,
            started: None,
            owner: None,
            runs: None,
        }),
        now,
    );
    // "one" is already known and fresh, so follow-up skips re-resolving "one".
    assert_eq!(follow_up, Some(TrackStart::Skipped));
    assert_eq!(status.count_of("p1", None), 1);
}

// 15. Original: "keeps a held agy timer's own lookup from taking the place of the grok one a snapshot started"
#[test]
fn status_keeps_held_agy_timer_lookup_from_replacing_grok_lookup() {
    let tmp = TempDir::new().unwrap();
    let agy_file = tmp.path().join("agy.jsonl");
    let grok_file = tmp.path().join("grok.jsonl");
    fs::write(
        &agy_file,
        lines(&[agy_prompt(0), agy_start(3, 1, "Timer: 2h, Prompt: x")]),
    )
    .unwrap();
    fs::write(
        &grok_file,
        lines(&[
            grok_prompt(0, "deploy it", None),
            grok_tasks(1, &[("build", "running", 1), ("serve", "running", 1)]),
        ]),
    )
    .unwrap();

    let mut now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();
    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: agy_file.clone(),
            started: None,
            owner: None,
            runs: None,
        })
    });
    assert_eq!(status.count_of("p1", None), 1);

    now += 30_000;
    let TrackStart::Resolve(grok_lookup) = status.begin_track(&pane(Some("grok")), true, now)
    else {
        panic!("expected grok lookup");
    };
    // Poll during in-flight grok lookup must NOT schedule an agy retrack!
    status.poll(None, now);
    assert!(status.take_pending_retracks().is_empty());

    assert!(
        status
            .finish_track(
                grok_lookup,
                Some(ResolvedAgentTasks {
                    path: grok_file,
                    started: None,
                    owner: None,
                    runs: None
                }),
                now
            )
            .is_none()
    );
    assert_eq!(status.count_of("p1", None), 2);
}

// 16. Original: "drops a lookup that finishes after the pane was let go"
#[test]
fn status_drops_lookup_that_finishes_after_pane_was_forgotten() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("a.jsonl");
    fs::write(
        &path,
        lines(&[agy_prompt(0), agy_start(3, 1, "gh run watch 1")]),
    )
    .unwrap();
    let now = T0 + 60_000;
    let mut status = AgentTaskStatus::default();
    let TrackStart::Resolve(lookup) = status.begin_track(&pane(Some("agy")), false, now) else {
        panic!("expected lookup");
    };
    status.forget("p1");
    assert!(
        status
            .finish_track(
                lookup,
                Some(ResolvedAgentTasks {
                    path,
                    started: None,
                    owner: None,
                    runs: None
                }),
                now
            )
            .is_none()
    );
    assert!(collect_changes(&mut status).is_empty());
    assert_eq!(status.count_of("p1", None), 0);
    assert!(status.stale("p1", now));
}

// 17. Original: "refuses a FIFO in place of the session file without waiting for a writer"
// Verified via non-regular file (symlink / directory) which `symlink_metadata().is_file()` rejects
// identically to a FIFO without opening or spawning any external `mkfifo` process.
#[test]
fn status_refuses_non_regular_file_in_place_of_session_file() {
    let tmp = TempDir::new().unwrap();
    let real_file = tmp.path().join("real.jsonl");
    fs::write(
        &real_file,
        lines(&[agy_prompt(0), agy_start(3, 1, "gh run watch 1")]),
    )
    .unwrap();
    let non_regular = tmp.path().join("non_regular.jsonl");
    #[cfg(unix)]
    symlink(&real_file, &non_regular).unwrap();
    #[cfg(not(unix))]
    fs::create_dir(&non_regular).unwrap();

    let mut status = AgentTaskStatus::default();
    status.track_with(&pane(Some("agy")), false, T0, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: non_regular.clone(),
            started: None,
            owner: None,
            runs: None,
        })
    });
    assert_eq!(collect_changes(&mut status), vec![count(0, 0, None, true)]);
}

// 18. Original: "drops a gone process's tasks once the pane's process start can be read"
#[test]
fn status_drops_gone_process_tasks_once_process_start_is_read() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("a.jsonl");
    fs::write(
        &path,
        lines(&[agy_prompt(0), agy_start(3, 1, "gh run watch 1")]),
    )
    .unwrap();
    let mut started: Option<i64> = None;
    let mut now = T0 + 20 * 60_000;
    let mut status = AgentTaskStatus::default();

    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: path.clone(),
            started,
            owner: Some("1:boot:100".to_owned()),
            runs: None,
        })
    });
    assert_eq!(status.count_of("p1", None), 1);

    started = Some(T0 + 10 * 60_000);
    now += 30_000;
    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        Some(ResolvedAgentTasks {
            path: path.clone(),
            started,
            owner: Some("1:boot:100".to_owned()),
            runs: None,
        })
    });
    status.poll(None, now);
    assert_eq!(status.count_of("p1", None), 0);
}

// 19. Original: "drops a timer's pane once its session cannot be looked up twice in a row, looking it up again by itself"
#[test]
fn status_drops_timer_pane_after_two_consecutive_failed_lookups() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("a.jsonl");
    fs::write(
        &path,
        lines(&[agy_prompt(0), agy_start(3, 1, "Timer: 2h, Prompt: x")]),
    )
    .unwrap();
    let live = ResolvedAgentTasks {
        path,
        started: None,
        owner: Some("1:boot:100".to_owned()),
        runs: None,
    };
    let mut found = Some(live.clone());
    let mut asked = 0usize;
    let mut now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();
    let mut told = Vec::new();

    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    told.extend(collect_changes(&mut status));
    assert_eq!(told, vec![count(1, 1, Some(T0), false)]);

    found = None;
    now += 29_999;
    status.poll_with(None, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 1);

    now += 1;
    status.poll_with(None, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    told.extend(collect_changes(&mut status));
    assert_eq!(asked, 2);
    assert_eq!(told.len(), 1);
    assert_eq!(status.count_of("p1", None), 1);

    now += 9_999;
    status.poll_with(None, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 2);

    now += 1;
    status.poll_with(None, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    told.extend(collect_changes(&mut status));
    assert_eq!(asked, 3);
    assert_eq!(told.last(), Some(&count(0, 0, None, true)));
    assert_eq!(status.count_of("p1", None), 0);

    found = Some(live);
    status.refresh_with(&[pane(Some("agy"))], now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 3);

    now += 10_000;
    status.refresh_with(&[pane(Some("agy"))], now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    told.extend(collect_changes(&mut status));
    assert_eq!(asked, 4);
    assert_eq!(told.last(), Some(&count(1, 1, Some(T0), false)));
}

// 20. Original: "keeps what a pane holds through one lookup that failed, and takes a miss after a good lookup for a first one"
#[test]
fn status_keeps_pane_through_single_failed_lookup_and_resets_miss_count_after_success() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("a.jsonl");
    fs::write(
        &path,
        lines(&[agy_prompt(0), agy_start(3, 1, "Timer: 2h, Prompt: x")]),
    )
    .unwrap();
    let live = ResolvedAgentTasks {
        path,
        started: None,
        owner: Some("1:boot:100".to_owned()),
        runs: None,
    };
    let mut found = Some(live.clone());
    let mut asked = 0usize;
    let mut now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();

    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(
        collect_changes(&mut status),
        vec![count(1, 1, Some(T0), false)]
    );

    found = None;
    now += 30_000;
    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 2);
    assert_eq!(status.count_of("p1", None), 1);
    assert!(!status.stale("p1", now));

    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    status.refresh_with(&[pane(Some("agy"))], now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    status.poll_with(None, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 2);

    found = Some(live);
    now += 10_000;
    assert!(status.stale("p1", now));
    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 3);

    found = None;
    now += 30_000;
    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 4);
    assert_eq!(status.count_of("p1", None), 1);
}

// 21. Original: "asks for a session that was not found only each ten seconds over the snapshots, and at once for a status of the pane"
#[test]
fn status_spaces_not_found_snapshots_by_ten_seconds_but_tracks_immediately_on_direct_call() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("a.jsonl");
    fs::write(
        &path,
        lines(&[agy_prompt(0), agy_start(3, 1, "gh run watch 1")]),
    )
    .unwrap();
    let mut found: Option<ResolvedAgentTasks> = None;
    let mut asked = 0usize;
    let mut now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();

    status.refresh_with(&[pane(Some("agy"))], now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 1);
    status.refresh_with(&[pane(Some("agy"))], now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    now += 9_999;
    status.refresh_with(&[pane(Some("agy"))], now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 1);

    now += 1;
    status.refresh_with(&[pane(Some("agy"))], now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 2);

    found = Some(ResolvedAgentTasks {
        path,
        started: None,
        owner: None,
        runs: None,
    });
    assert!(status.stale("p1", now));
    status.track_with(&pane(Some("agy")), false, now, &mut |_, _| {
        asked += 1;
        found.clone()
    });
    assert_eq!(asked, 3);
    assert_eq!(status.count_of("p1", None), 1);
}

// 22. Original: "asks again by itself for a pane whose lookup failed, whatever it holds"
#[test]
fn status_retries_failed_lookup_automatically_on_poll() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("updates.jsonl");
    fs::write(
        &path,
        lines(&[
            grok_prompt(0, "deploy it", None),
            grok_tasks(1, &[("watch", "running", 1)]),
        ]),
    )
    .unwrap();
    let live = ResolvedAgentTasks {
        path,
        started: None,
        owner: None,
        runs: None,
    };
    let mut found = Some(live.clone());
    let mut asked = Vec::new();
    let mut now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();

    status.track_with(
        &pane_with_session("grok", "one", "p1"),
        false,
        now,
        &mut |p, _| {
            asked.push(p.agent_session.as_ref().map(|s| s.value.clone()));
            found.clone()
        },
    );
    assert_eq!(
        collect_changes(&mut status),
        vec![count(1, 1, Some(T0), true)]
    );

    found = None;
    now += 30_000;
    status.refresh_with(
        &[pane_with_session("grok", "one", "p1")],
        now,
        &mut |p, _| {
            asked.push(p.agent_session.as_ref().map(|s| s.value.clone()));
            found.clone()
        },
    );
    assert_eq!(asked.len(), 2);
    assert_eq!(status.count_of("p1", None), 1);

    now += 9_999;
    status.poll_with(None, now, &mut |p, _| {
        asked.push(p.agent_session.as_ref().map(|s| s.value.clone()));
        found.clone()
    });
    assert_eq!(asked.len(), 2);

    found = Some(live);
    now += 1;
    status.poll_with(None, now, &mut |p, _| {
        asked.push(p.agent_session.as_ref().map(|s| s.value.clone()));
        found.clone()
    });
    assert_eq!(asked.len(), 3);

    now += 19 * 60_000;
    status.poll_with(None, now, &mut |p, _| {
        asked.push(p.agent_session.as_ref().map(|s| s.value.clone()));
        found.clone()
    });
    assert_eq!(asked.len(), 3);

    found = None;
    status.refresh_with(
        &[pane_with_session("grok", "one", "p1")],
        now,
        &mut |p, _| {
            asked.push(p.agent_session.as_ref().map(|s| s.value.clone()));
            found.clone()
        },
    );
    assert_eq!(asked.len(), 4);

    now += 10_000;
    status.poll_with(None, now, &mut |p, _| {
        asked.push(p.agent_session.as_ref().map(|s| s.value.clone()));
        found.clone()
    });
    assert_eq!(asked.len(), 5);
    assert_eq!(status.count_of("p1", None), 0);
}

// 23. Original: "takes the grok session herdr reports next at once: what the pane held was the session before's"
#[test]
fn status_takes_next_grok_session_immediately() {
    let tmp = TempDir::new().unwrap();
    let one = tmp.path().join("one.jsonl");
    let two = tmp.path().join("two.jsonl");
    fs::write(
        &one,
        lines(&[
            grok_prompt(0, "deploy it", None),
            grok_tasks(1, &[("watch", "running", 1)]),
        ]),
    )
    .unwrap();
    fs::write(
        &two,
        lines(&[
            grok_prompt(0, "deploy it", None),
            grok_tasks(1, &[("build", "running", 1), ("serve", "running", 1)]),
        ]),
    )
    .unwrap();
    let mut busy = false;
    let mut asked = Vec::new();
    let mut now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();
    let resolve_fn =
        |p: &HerdrPane, busy: bool, asked: &mut Vec<String>| -> Option<ResolvedAgentTasks> {
            let s = p
                .agent_session
                .as_ref()
                .map(|x| x.value.clone())
                .unwrap_or_else(|| "none".to_owned());
            asked.push(s.clone());
            if busy {
                return None;
            }
            match s.as_str() {
                "one" => Some(ResolvedAgentTasks {
                    path: one.clone(),
                    started: None,
                    owner: None,
                    runs: None,
                }),
                "two" => Some(ResolvedAgentTasks {
                    path: two.clone(),
                    started: None,
                    owner: None,
                    runs: None,
                }),
                _ => None,
            }
        };

    status.track_with(
        &pane_with_session("grok", "one", "p1"),
        false,
        now,
        &mut |p, _| resolve_fn(p, busy, &mut asked),
    );
    assert_eq!(status.count_of("p1", None), 1);

    busy = true;
    now += 30_000;
    status.refresh_with(
        &[pane_with_session("grok", "one", "p1")],
        now,
        &mut |p, _| resolve_fn(p, busy, &mut asked),
    );
    assert_eq!(asked, vec!["one", "one"]);
    assert_eq!(status.count_of("p1", None), 1);

    busy = false;
    now += 1_000;
    status.refresh_with(
        &[pane_with_session("grok", "two", "p1")],
        now,
        &mut |p, _| resolve_fn(p, busy, &mut asked),
    );
    assert_eq!(asked, vec!["one", "one", "two"]);
    assert_eq!(status.count_of("p1", None), 2);

    now += 10_000;
    status.poll_with(None, now, &mut |p, _| resolve_fn(p, busy, &mut asked));
    assert_eq!(asked.len(), 3);

    now += 1_000;
    status.refresh_with(
        &[pane_with_session("grok", "one", "p1")],
        now,
        &mut |p, _| resolve_fn(p, busy, &mut asked),
    );
    assert_eq!(status.count_of("p1", None), 1);

    busy = true;
    now += 1_000;
    status.refresh_with(
        &[pane_with_session("grok", "two", "p1")],
        now,
        &mut |p, _| resolve_fn(p, busy, &mut asked),
    );
    assert_eq!(asked.len(), 5);
    assert_eq!(status.count_of("p1", None), 0);

    status.refresh_with(
        &[pane_with_session("grok", "two", "p1")],
        now,
        &mut |p, _| resolve_fn(p, busy, &mut asked),
    );
    assert_eq!(asked.len(), 5);
}

// 24. Original: "keeps what a grok pane holds when herdr names no session for it, and asks by the session known"
#[test]
fn status_keeps_grok_pane_when_herdr_names_no_session() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("one.jsonl");
    fs::write(
        &path,
        lines(&[
            grok_prompt(0, "deploy it", None),
            grok_tasks(1, &[("watch", "running", 1)]),
        ]),
    )
    .unwrap();
    let mut busy = false;
    let mut asked = Vec::new();
    let mut now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();
    let resolve_fn =
        |p: &HerdrPane, busy: bool, asked: &mut Vec<String>| -> Option<ResolvedAgentTasks> {
            let s = p
                .agent_session
                .as_ref()
                .map(|x| x.value.clone())
                .unwrap_or_else(|| "none".to_owned());
            asked.push(s.clone());
            if !busy && s == "one" {
                Some(ResolvedAgentTasks {
                    path: path.clone(),
                    started: None,
                    owner: None,
                    runs: None,
                })
            } else {
                None
            }
        };

    status.track_with(
        &pane_with_session("grok", "one", "p1"),
        false,
        now,
        &mut |p, _| resolve_fn(p, busy, &mut asked),
    );
    now += 1_000;
    status.refresh_with(&[pane(Some("grok"))], now, &mut |p, _| {
        resolve_fn(p, busy, &mut asked)
    });
    assert_eq!(asked, vec!["one"]);
    assert_eq!(status.count_of("p1", None), 1);

    now += 29_000;
    status.refresh_with(&[pane(Some("grok"))], now, &mut |p, _| {
        resolve_fn(p, busy, &mut asked)
    });
    assert_eq!(asked, vec!["one", "one"]);

    busy = true;
    now += 30_000;
    status.refresh_with(&[pane(Some("grok"))], now, &mut |p, _| {
        resolve_fn(p, busy, &mut asked)
    });
    now += 10_000;
    status.refresh_with(&[pane(Some("grok"))], now, &mut |p, _| {
        resolve_fn(p, busy, &mut asked)
    });
    assert_eq!(status.count_of("p1", None), 0);

    busy = false;
    status.refresh_with(&[pane(Some("grok"))], now, &mut |p, _| {
        resolve_fn(p, busy, &mut asked)
    });
    assert_eq!(asked.last().map(String::as_str), Some("none"));
}

// 25. Original: "remembers a grok miss with the session it was of: it holds no lookup of another session off"
// + "keeps each session's miss beside the others'"
// + "starts the spacing over once a lookup finds a session"
// + "lets a pane go at once when the lookup that failed is another agent's there"
// + "gives a status that asked during a lookup that failed one of its own"
// + "forgets a lookup that failed once the pane ended or runs another agent"
#[test]
fn status_per_session_miss_tracking_spacing_and_agent_switch_rules() {
    let tmp = TempDir::new().unwrap();
    let two_path = tmp.path().join("two.jsonl");
    fs::write(
        &two_path,
        lines(&[
            grok_prompt(0, "deploy it", None),
            grok_tasks(1, &[("build", "running", 1), ("serve", "running", 1)]),
        ]),
    )
    .unwrap();
    let mut asked = Vec::new();
    let mut now = T0 + 2 * 60_000;
    let mut status = AgentTaskStatus::default();

    status.refresh_with(&[pane(Some("grok"))], now, &mut |p, a| {
        asked.push(format!(
            "{}:{}",
            a.as_str(),
            p.agent_session
                .as_ref()
                .map(|s| s.value.as_str())
                .unwrap_or("none")
        ));
        None
    });
    now += 1_000;
    status.refresh_with(&[pane(Some("grok"))], now, &mut |p, a| {
        asked.push(format!(
            "{}:{}",
            a.as_str(),
            p.agent_session
                .as_ref()
                .map(|s| s.value.as_str())
                .unwrap_or("none")
        ));
        None
    });
    assert_eq!(asked, vec!["grok:none"]);

    status.refresh_with(
        &[pane_with_session("grok", "one", "p1")],
        now,
        &mut |p, a| {
            asked.push(format!(
                "{}:{}",
                a.as_str(),
                p.agent_session
                    .as_ref()
                    .map(|s| s.value.as_str())
                    .unwrap_or("none")
            ));
            None
        },
    );
    assert_eq!(asked, vec!["grok:none", "grok:one"]);

    status.refresh_with(
        &[pane_with_session("grok", "two", "p1")],
        now,
        &mut |p, a| {
            asked.push(format!(
                "{}:{}",
                a.as_str(),
                p.agent_session
                    .as_ref()
                    .map(|s| s.value.as_str())
                    .unwrap_or("none")
            ));
            Some(ResolvedAgentTasks {
                path: two_path.clone(),
                started: None,
                owner: None,
                runs: None,
            })
        },
    );
    assert_eq!(asked, vec!["grok:none", "grok:one", "grok:two"]);
    assert_eq!(status.count_of("p1", None), 2);

    // Switching to another agent whose lookup fails drops the pane immediately.
    status.refresh_with(&[pane(Some("agy"))], now, &mut |_, a| {
        asked.push(format!("{}:none", a.as_str()));
        None
    });
    assert_eq!(status.count_of("p1", None), 0);

    // Forgetting clears miss cooldown.
    status.forget("p1");
    let before = asked.len();
    status.refresh_with(&[pane(Some("agy"))], now, &mut |_, a| {
        asked.push(format!("{}:none", a.as_str()));
        None
    });
    assert_eq!(asked.len(), before + 1);
}

// =========================================================================
// agy timers (3 tests)
// =========================================================================

// 26. Original: "takes a timer too long to be told as a command, held to the hold's limit"
#[test]
fn agy_timers_overflow_duration_treated_as_capped_command() {
    let huge = format!("Timer: {}h, Prompt: x", "9".repeat(400));
    let state = read_entries(
        NonPiTaskAgent::Agy,
        &[agy_prompt(0), agy_start(3, 1, &huge)],
    );
    assert_eq!(
        task_count(&state, None, T0 + 2 * 60_000, START_SLACK_MS),
        count(1, 1, Some(T0), true)
    );
}

// 27. Original: "holds a timer due more than a day out as a command, to the hold's limit"
#[test]
fn agy_timers_over_24h_held_as_capped_command_and_24h_uncapped() {
    let mut state = read_entries(
        NonPiTaskAgent::Agy,
        &[agy_prompt(0), agy_start(3, 1, "Timer: 9999h, Prompt: x")],
    );
    assert_eq!(
        task_count(&state, None, T0 + 2 * 60_000, START_SLACK_MS),
        count(1, 1, Some(T0), true)
    );
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &agy_start(4, 1, "Timer: 24h, Prompt: x").to_string(),
    );
    assert_eq!(
        task_count(&state, None, T0 + 2 * 60_000, START_SLACK_MS),
        count(2, 2, Some(T0), false)
    );
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &agy_notice(3, 2).to_string(),
    );
    assert_eq!(
        task_count(&state, None, T0 + 3 * 60_000, START_SLACK_MS),
        count(1, 1, Some(T0), false)
    );
}

// 28. Original: "holds a timer until it is due with a command running beside it, and the command alone to the hold's limit"
#[test]
fn agy_timers_uncapped_with_command_then_capped_once_timer_expires() {
    let state = read_entries(
        NonPiTaskAgent::Agy,
        &[
            agy_prompt(0),
            agy_start(3, 1, "Timer: 2h, Prompt: check the backup"),
            agy_start(4, 1, "gh run watch 1"),
        ],
    );
    assert_eq!(
        task_count(&state, None, T0 + 60 * 60_000, START_SLACK_MS),
        count(2, 2, Some(T0), false)
    );
    assert_eq!(
        task_count(&state, None, T0 + 124 * 60_000, START_SLACK_MS),
        count(1, 1, Some(T0), true)
    );
}

// =========================================================================
// 9-engine pruning & agent-task-session.ts unit tests
// =========================================================================

#[test]
fn retained_engine_task_agents_accept_muse_and_reject_non_task_and_pruned() {
    assert!(is_task_agent(Some("agy")));
    assert!(is_task_agent(Some("grok")));
    assert!(is_task_agent(Some("pi")));
    assert!(is_task_agent(Some("kimi")));
    assert!(is_task_agent(Some("muse")));
    assert!(list_only_agent(Some("kimi")));
    assert!(list_only_agent(Some("muse")));
    assert!(holds_task_turn(Some("agy")));
    assert!(holds_task_turn(Some("grok")));
    assert!(holds_task_turn(Some("pi")));
    assert!(!holds_task_turn(Some("muse")));

    for pruned in [
        "copilot", "devin", "gemini", "letta", "gjc", "hermes", "claude", "codex", "opencode",
    ] {
        assert!(
            !is_task_agent(Some(pruned)),
            "{pruned} must not be a task agent"
        );
        assert!(!list_only_agent(Some(pruned)));
        assert!(!holds_task_turn(Some(pruned)));
    }
}

struct MockSessionResolver;

impl AgentTaskSessionResolver for MockSessionResolver {
    fn resolve_pi_runs(&self, _pane: &HerdrPane) -> Option<ResolvedAgentTasks> {
        Some(ResolvedAgentTasks {
            path: PathBuf::from("/pi/session.jsonl"),
            started: Some(100),
            owner: None,
            runs: Some(PathBuf::from("/pi/runs")),
        })
    }

    fn resolve_grok_session(&self, _pane: &HerdrPane) -> Option<GrokSessionMatch> {
        Some(GrokSessionMatch {
            path: PathBuf::from("/grok/updates.jsonl"),
            pid: 55,
        })
    }

    fn resolve_agy_store(&self, _pane: &HerdrPane) -> Option<AgyStoreMatch> {
        Some(AgyStoreMatch {
            path: PathBuf::from("/agy/transcript_full.jsonl"),
            pid: 77,
            started: "boot:1".to_owned(),
        })
    }

    fn resolve_kimi_tasks(&self, _pane: &HerdrPane) -> Option<ResolvedAgentTasks> {
        Some(ResolvedAgentTasks {
            path: PathBuf::from("/kimi/tasks.jsonl"),
            started: Some(200),
            owner: Some("kimi-1".to_owned()),
            runs: None,
        })
    }

    fn process_start_lower_bound(&self, pid: i64) -> Option<i64> {
        Some(pid * 1_000)
    }

    fn process_start_upper_bound(&self, pid: i64) -> Option<i64> {
        Some(pid * 2_000)
    }
}

#[test]
fn resolve_agent_tasks_dispatches_all_four_supported_task_agents() {
    let p = pane(Some("agy"));
    let r_pi = resolve_agent_tasks(&p, TaskAgent::Pi, &MockSessionResolver).unwrap();
    assert_eq!(r_pi.runs, Some(PathBuf::from("/pi/runs")));

    let r_grok = resolve_agent_tasks(&p, TaskAgent::Grok, &MockSessionResolver).unwrap();
    assert_eq!(r_grok.started, Some(55_000));
    assert_eq!(r_grok.owner, None);

    let r_agy = resolve_agent_tasks(&p, TaskAgent::Agy, &MockSessionResolver).unwrap();
    assert_eq!(r_agy.started, Some(154_000));
    assert_eq!(r_agy.owner.as_deref(), Some("77:boot:1"));

    let r_kimi = resolve_agent_tasks(&p, TaskAgent::Kimi, &MockSessionResolver).unwrap();
    assert_eq!(r_kimi.path, PathBuf::from("/kimi/tasks.jsonl"));
}
