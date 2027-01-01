use ovis_conversation_and_ledgers::agent_task_lines::{
    GrokReminder, NonPiTaskAgent, START_SLACK_MS, SessionTasks, agy_tasks, read_task_line,
    task_count,
};
use ovis_conversation_and_ledgers::agy_task_ledger::{AgyTaskState, read_agy_task};
use ovis_conversation_and_ledgers::protocol::{ListOnlyAgent, TaskResultStatus, TaskStatus};
use ovis_conversation_and_ledgers::recorded_task_ledger::{
    RecordedTaskState, grok_snapshot, read_recorded_task, recorded_rows,
};
use serde_json::{Map, Value, json};

fn as_obj(v: Value) -> Map<String, Value> {
    v.as_object().expect("json object").clone()
}

// ======================= agy_task_ledger tests (6 tests) =======================

#[test]
fn agy_background_command_start_and_system_message_completion_and_failure() {
    let mut state = AgyTaskState::default();
    let start_entry = as_obj(json!({
        "type": "GENERIC",
        "status": "RUNNING",
        "created_at": "2026-06-01T10:00:00.000Z",
        "content": "Started background task with task id: agy-1/task-7\nTask Description:   Run test suite  "
    }));
    assert!(read_agy_task(&mut state, &start_entry).is_none());
    assert!(state.tasks.contains_key("agy-1/task-7"));
    assert_eq!(state.agy_history["agy-1/task-7"].title, "Run test suite");
    assert_eq!(state.agy_history["agy-1/task-7"].category, "command");
    assert_eq!(state.agy_history["agy-1/task-7"].due, None);

    // Non-zero exit code -> Failed
    let done_entry = as_obj(json!({
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-06-01T10:00:05.500Z",
        "content": "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n<SYSTEM_MESSAGE>\n[Message] timestamp=123 sender=agy-1/task-7 priority=high content=Task id \"agy-1/task-7\" finished with result: Command exited with code 2\nfail log\n</SYSTEM_MESSAGE>  "
    }));
    let res = read_agy_task(&mut state, &done_entry).expect("task result");
    assert_eq!(res.id, "agy-1/task-7");
    assert_eq!(res.title, "Run test suite");
    assert_eq!(res.agent.as_deref(), Some("command"));
    assert_eq!(res.status, TaskResultStatus::Failed);
    assert_eq!(res.duration_ms, Some(5500));
    assert_eq!(res.result, "Command exited with code 2\nfail log");
    assert_eq!(res.result_cut, None);
    assert!(!state.tasks.contains_key("agy-1/task-7"));
    assert_eq!(state.agy_history["agy-1/task-7"].status, TaskStatus::Failed);
}

#[test]
fn agy_timer_parsing_respects_24h_limit_and_wakeup_without_result_card() {
    let mut state = AgyTaskState::default();
    let t0 = 1_780_308_000_000i64; // 2026-06-01T10:00:00.000Z
    let timer_ok = as_obj(json!({
        "type": "GENERIC",
        "status": "RUNNING",
        "created_at": "2026-06-01T10:00:00.000Z",
        "content": "background task with task id: w/task-1\nTask Description: Timer: 1h 2m 3s check build"
    }));
    assert!(read_agy_task(&mut state, &timer_ok).is_none());
    let expected_delay = 3_600_000 + 120_000 + 3_000;
    assert_eq!(state.agy_history["w/task-1"].category, "timer");
    assert_eq!(state.agy_history["w/task-1"].due, Some(t0 + expected_delay));

    // > 24h timer -> due is None
    let timer_over = as_obj(json!({
        "type": "GENERIC",
        "status": "RUNNING",
        "created_at": "2026-06-01T10:00:00.000Z",
        "content": "background task with task id: w/task-2\nTask Description: Timer: 24h 1s"
    }));
    assert!(read_agy_task(&mut state, &timer_over).is_none());
    assert_eq!(state.agy_history["w/task-2"].due, None);

    // Wakeup without "Task id ... finished with result:" ends task but returns None
    let wakeup = as_obj(json!({
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-06-01T11:02:03.000Z",
        "content": "[Message] sender=w/task-1 content=Timer fired!"
    }));
    assert!(read_agy_task(&mut state, &wakeup).is_none());
    assert!(!state.tasks.contains_key("w/task-1"));
    assert_eq!(state.agy_history["w/task-1"].status, TaskStatus::Completed);
}

#[test]
fn agy_subagent_invoke_idle_and_send_message_restart() {
    let mut state = AgyTaskState::default();
    let uuid = "12345678-1234-1234-1234-123456789abc";

    // Planner dispatches invoke_subagent at step_index 10 -> slot 11
    let planner = as_obj(json!({
        "type": "PLANNER_RESPONSE",
        "step_index": 10,
        "created_at": "2026-06-01T10:00:00.000Z",
        "tool_calls": [
            { "name": "invoke_subagent", "args": { "Role": "Reviewer", "TypeName": "research", "Model": "inherit" } }
        ]
    }));
    assert!(read_agy_task(&mut state, &planner).is_none());

    let created = as_obj(json!({
        "type": "GENERIC",
        "status": "DONE",
        "step_index": 11,
        "created_at": "2026-06-01T10:00:01.000Z",
        "content": format!("Created the following subagent: {{\"conversationId\": \"{uuid}\"}}")
    }));
    assert!(read_agy_task(&mut state, &created).is_none());
    assert!(state.tasks.contains_key(uuid));
    assert_eq!(state.agy_history[uuid].title, "Reviewer");
    assert_eq!(state.agy_history[uuid].category, "research");
    assert_eq!(state.agy_history[uuid].model, None); // "inherit" -> None

    // Subagent goes idle -> Completed
    let idle = as_obj(json!({
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-06-01T10:00:11.000Z",
        "content": format!("[Message] sender=system content=Subagent {uuid} has gone idle. This was the subagent's most recent response: All good!")
    }));
    let res = read_agy_task(&mut state, &idle).expect("subagent result");
    assert_eq!(res.status, TaskResultStatus::Completed);
    assert_eq!(res.duration_ms, Some(10_000));
    assert_eq!(res.result, "All good!");
    assert!(!state.tasks.contains_key(uuid));

    // Planner dispatches send_message at step_index 20 -> slot 21
    let planner2 = as_obj(json!({
        "type": "PLANNER_RESPONSE",
        "step_index": 20,
        "created_at": "2026-06-01T10:00:20.000Z",
        "tool_calls": [
            { "name": "send_message", "args": { "Recipient": uuid } }
        ]
    }));
    assert!(read_agy_task(&mut state, &planner2).is_none());

    let sent = as_obj(json!({
        "type": "GENERIC",
        "status": "DONE",
        "step_index": 21,
        "created_at": "2026-06-01T10:00:21.000Z",
        "content": "Message sent to subagent."
    }));
    assert!(read_agy_task(&mut state, &sent).is_none());
    assert!(state.tasks.contains_key(uuid));
    assert_eq!(state.agy_history[uuid].status, TaskStatus::Running);
    assert_eq!(state.agy_history[uuid].ended_at, None);
}

#[test]
fn agy_subagent_cancelled_and_errored_verbs_and_result_truncation() {
    let mut state = AgyTaskState::default();
    let uuid = "abcdef01-2345-6789-abcd-ef0123456789";
    let long_body = "z".repeat(16_005);

    let killed = as_obj(json!({
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-06-01T10:00:01.000Z",
        "content": format!("[Message] sender=system content=Subagent {uuid} was killed: {long_body}")
    }));
    let res = read_agy_task(&mut state, &killed).expect("killed");
    assert_eq!(res.status, TaskResultStatus::Cancelled);
    assert_eq!(res.result.len(), 16_000);
    assert_eq!(res.result_cut, Some(true));

    let failed = as_obj(json!({
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-06-01T10:00:02.000Z",
        "content": format!("[Message] sender=system content=Subagent {uuid} has been errored. boom")
    }));
    let res2 = read_agy_task(&mut state, &failed).expect("errored");
    assert_eq!(res2.status, TaskResultStatus::Failed);
    assert_eq!(res2.result, "boom");
    assert_eq!(res2.result_cut, None);
}

#[test]
fn agy_checked_task_status_updates_and_user_input_clears_dispatch() {
    let mut state = AgyTaskState::default();
    let start = as_obj(json!({
        "type": "GENERIC",
        "status": "RUNNING",
        "created_at": "2026-06-01T10:00:00.000Z",
        "content": "background task with task id: x/task-9"
    }));
    read_agy_task(&mut state, &start);
    assert!(state.tasks.contains_key("x/task-9"));

    // Status RUNNING does not finish
    let still_running = as_obj(json!({
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-06-01T10:00:02.000Z",
        "content": "Created At: 2026-06-01\nTask: x/task-9\nStatus: RUNNING"
    }));
    read_agy_task(&mut state, &still_running);
    assert!(state.tasks.contains_key("x/task-9"));

    // Status KILLED finishes as Cancelled
    let killed = as_obj(json!({
        "type": "GENERIC",
        "status": "DONE",
        "created_at": "2026-06-01T10:00:03.000Z",
        "content": "Created At: 2026-06-01\nTask: x/task-9   Status: KILLED"
    }));
    read_agy_task(&mut state, &killed);
    assert!(!state.tasks.contains_key("x/task-9"));
    assert_eq!(state.agy_history["x/task-9"].status, TaskStatus::Cancelled);

    // USER_INPUT clears agy_dispatch
    let planner = as_obj(json!({
        "type": "PLANNER_RESPONSE",
        "step_index": 1,
        "created_at": "2026-06-01T10:00:04.000Z",
        "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "A" } }]
    }));
    read_agy_task(&mut state, &planner);
    assert!(!state.agy_dispatch.is_empty());

    let user = as_obj(json!({
        "type": "USER_INPUT",
        "created_at": "2026-06-01T10:00:05.000Z"
    }));
    read_agy_task(&mut state, &user);
    assert!(state.agy_dispatch.is_empty());
}

#[test]
fn agy_zero_exit_code_is_completed_and_unknown_sender_is_ignored() {
    let mut state = AgyTaskState::default();
    let exit0 = as_obj(json!({
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-06-01T10:00:01.000Z",
        "content": "[Message] sender=a/task-1 content=Task id \"a/task-1\" finished with result: Command exited with code 0"
    }));
    let res = read_agy_task(&mut state, &exit0).expect("exit0");
    assert_eq!(res.status, TaskResultStatus::Completed);
    assert_eq!(res.title, "task-1");

    let other_sender = as_obj(json!({
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": "2026-06-01T10:00:02.000Z",
        "content": "[Message] sender=random content=hello"
    }));
    assert!(read_agy_task(&mut state, &other_sender).is_none());
}

// ======================= recorded_task_ledger tests (6 tests) =======================

#[test]
fn recorded_kimi_process_and_agent_lifecycle_and_filters() {
    let mut state = RecordedTaskState::default();
    let t0 = 1_780_308_000_000i64;

    // Non-main agentId ignored
    read_recorded_task(
        ListOnlyAgent::Kimi,
        &mut state,
        &json!({ "agentId": "sub", "type": "task.started", "info": { "taskId": "k0", "status": "running", "detached": true, "startedAt": t0, "kind": "process" } }).to_string(),
    );
    assert!(state.tasks.is_empty());

    // Detached process started
    read_recorded_task(
        ListOnlyAgent::Kimi,
        &mut state,
        &json!({ "agentId": "main", "type": "task.started", "info": { "taskId": "k1", "status": "running", "detached": true, "startedAt": t0, "kind": "process", "command": "cargo test" } }).to_string(),
    );
    assert_eq!(
        state.tasks["k1"]
            .row
            .as_ref()
            .expect("row")
            .category
            .as_deref(),
        Some("bash")
    );
    assert_eq!(
        state.tasks["k1"].row.as_ref().expect("row").title,
        "cargo test"
    );

    // Terminated with timed_out -> Failed
    read_recorded_task(
        ListOnlyAgent::Kimi,
        &mut state,
        &json!({ "agentId": "main", "type": "task.terminated", "time": t0 + 5000, "info": { "taskId": "k1", "status": "timed_out" } }).to_string(),
    );
    assert!(state.tasks.is_empty());
    assert_eq!(state.ended["k1"].status, TaskStatus::Failed);
}

#[test]
fn recorded_muse_bash_stream_link_propose_start_and_output_exit_code() {
    let mut state = RecordedTaskState::default();
    // Link background task stream (recorded_at in microseconds!)
    read_recorded_task(
        ListOnlyAgent::Muse,
        &mut state,
        &json!({ "recorded_at": 1_780_308_000_000_000i64, "payload_type": "runtime.session", "payload": { "kind": "run", "event": { "kind": "task_stream_linked", "task_id": "m1", "execution_mode": "background", "display": { "prompt_preview": "build app" } } } }).to_string(),
    );
    assert!(state.muse_links.contains_key("m1"));
    assert!(!state.muse_links["m1"].bash);

    // Proposed as tool.bash
    read_recorded_task(
        ListOnlyAgent::Muse,
        &mut state,
        &json!({ "recorded_at": 1_780_308_001_000_000i64, "payload_type": "runtime.session", "payload": { "kind": "task", "event": { "kind": "proposed", "task_id": "m1", "task_kind": "tool.bash" } } }).to_string(),
    );
    assert!(state.muse_links["m1"].bash);

    // Started -> moves into tasks
    read_recorded_task(
        ListOnlyAgent::Muse,
        &mut state,
        &json!({ "recorded_at": 1_780_308_002_000_000i64, "payload_type": "runtime.session", "payload": { "kind": "task", "event": { "kind": "started", "task_id": "m1" } } }).to_string(),
    );
    assert!(!state.muse_links.contains_key("m1"));
    assert_eq!(
        state.tasks["m1"].row.as_ref().expect("row").title,
        "build app"
    );

    // Output chunk with terminal_status="completed" and non-zero exit_code -> Failed
    read_recorded_task(
        ListOnlyAgent::Muse,
        &mut state,
        &json!({ "recorded_at": 1_780_308_005_000_000i64, "payload_type": "runtime.session", "payload": { "kind": "task", "event": { "kind": "output", "task_id": "m1", "chunk": "{\"terminal_status\":\"completed\",\"exit_code\":1}" } } }).to_string(),
    );
    assert!(state.tasks.is_empty());
    assert_eq!(state.ended["m1"].status, TaskStatus::Failed);
}

#[test]
fn recorded_muse_non_bash_proposal_is_dropped() {
    let mut state = RecordedTaskState::default();
    read_recorded_task(
        ListOnlyAgent::Muse,
        &mut state,
        &json!({ "recorded_at": 1_780_308_000_000_000i64, "payload_type": "runtime.session", "payload": { "kind": "run", "event": { "kind": "task_stream_linked", "task_id": "m2", "execution_mode": "background" } } }).to_string(),
    );
    read_recorded_task(
        ListOnlyAgent::Muse,
        &mut state,
        &json!({ "recorded_at": 1_780_308_001_000_000i64, "payload_type": "runtime.session", "payload": { "kind": "task", "event": { "kind": "proposed", "task_id": "m2", "task_kind": "subagent" } } }).to_string(),
    );
    assert!(!state.muse_links.contains_key("m2"));
    read_recorded_task(
        ListOnlyAgent::Muse,
        &mut state,
        &json!({ "recorded_at": 1_780_308_002_000_000i64, "payload_type": "runtime.session", "payload": { "kind": "task", "event": { "kind": "started", "task_id": "m2" } } }).to_string(),
    );
    assert!(state.tasks.is_empty());
}

#[test]
fn recorded_muse_subagent_control_events_cover_reported_lost_and_error() {
    let mut state = RecordedTaskState::default();
    for (id, outcome_field, err_field, expected) in [
        ("s1", Some("reported"), Value::Null, TaskStatus::Completed),
        ("s2", Some("dropped"), Value::Null, TaskStatus::Lost),
        ("s3", Some("reported"), json!("timeout"), TaskStatus::Failed),
    ] {
        read_recorded_task(
            ListOnlyAgent::Muse,
            &mut state,
            &json!({ "recorded_at": 1_780_308_000_000_000i64, "payload_type": "subagent.control.spawn_accepted", "payload": { "record": { "subagent_id": id, "role": "helper" } } }).to_string(),
        );
        read_recorded_task(
            ListOnlyAgent::Muse,
            &mut state,
            &json!({ "recorded_at": 1_780_308_003_000_000i64, "payload_type": "subagent.control.result_ready", "payload": { "record": { "subagent_id": id, "result_report_outcome": outcome_field, "error_kind": err_field } } }).to_string(),
        );
        assert_eq!(state.ended[id].status, expected);
    }
}

#[test]
fn recorded_ended_map_caps_at_10_and_recorded_rows_filters_by_since_and_24h() {
    let mut state = RecordedTaskState::default();
    let base = 1_780_308_000_000i64;
    for i in 0..12 {
        let id = format!("k{i}");
        let ts = base + i * 1000;
        read_recorded_task(
            ListOnlyAgent::Kimi,
            &mut state,
            &json!({ "agentId": "main", "type": "task.started", "info": { "taskId": id, "status": "running", "detached": true, "startedAt": ts, "kind": "agent" } }).to_string(),
        );
        read_recorded_task(
            ListOnlyAgent::Kimi,
            &mut state,
            &json!({ "agentId": "main", "type": "task.terminated", "time": ts + 500, "info": { "taskId": id, "status": "completed" } }).to_string(),
        );
    }
    assert_eq!(state.ended.len(), 10);
    assert!(!state.ended.contains_key("k0"));
    assert!(!state.ended.contains_key("k1"));
    assert!(state.ended.contains_key("k11"));

    // Reverse order for ended rows
    let rows = recorded_rows(&state, base, base + 20_000);
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0].id, "k11");
    assert_eq!(rows[9].id, "k2");

    // Past 24h cutoff filters out ended rows
    let rows_old = recorded_rows(&state, base, base + 86_400_000 + 20_000);
    assert!(rows_old.is_empty());
}

#[test]
fn grok_snapshot_clears_previous_and_populates_running_and_ended() {
    let mut state = RecordedTaskState::default();
    grok_snapshot(
        &mut state,
        &[
            json!({
                "task_id": "g1",
                "status": "running",
                "kind": "shell",
                "started_at": "2026-06-01T10:00:00.000Z",
                "display_command": "npm run dev"
            }),
            json!({
                "task_id": "g2",
                "status": "killed",
                "kind": "shell",
                "started_at": "2026-06-01T10:00:01.000Z",
                "ended_at": "2026-06-01T10:00:05.000Z",
                "command": "sleep 99"
            }),
        ],
    );
    assert_eq!(state.tasks.len(), 1);
    assert_eq!(
        state.tasks["g1"].row.as_ref().expect("g1").title,
        "npm run dev"
    );
    assert_eq!(state.ended.len(), 1);
    assert_eq!(state.ended["g2"].status, TaskStatus::Cancelled);
}

// ======================= agent_task_lines tests (6 tests) =======================

#[test]
fn agent_task_lines_agy_user_input_updates_prompt_at_and_task_count() {
    let mut state = SessionTasks::default();
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({ "type": "USER_INPUT", "created_at": "2026-06-01T10:00:00.000Z" }).to_string(),
    );
    let t_prompt = state.prompt_at.expect("prompt_at");

    // Task started after prompt
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({ "type": "GENERIC", "status": "RUNNING", "created_at": "2026-06-01T10:00:05.000Z", "content": "background task with task id: a/task-1" }).to_string(),
    );
    let count = task_count(&state, Some(t_prompt), t_prompt + 10_000, START_SLACK_MS);
    assert_eq!(count.running, 1);
    assert_eq!(count.turn_running, 1);
    assert!(count.capped); // command without due -> capped=true

    // Add a timer task -> capped becomes false
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({ "type": "GENERIC", "status": "RUNNING", "created_at": "2026-06-01T10:00:06.000Z", "content": "background task with task id: a/task-2\nTask Description: Timer: 30s" }).to_string(),
    );
    let count2 = task_count(&state, Some(t_prompt), t_prompt + 10_000, START_SLACK_MS);
    assert_eq!(count2.running, 2);
    assert_eq!(count2.turn_running, 2);
    assert!(!count2.capped);
}

#[test]
fn agent_task_lines_agy_tasks_marks_lost_and_expired_timers() {
    let mut state = SessionTasks::default();
    // Old task started well before session start -> Lost
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({ "type": "GENERIC", "status": "RUNNING", "created_at": "2026-06-01T09:00:00.000Z", "content": "background task with task id: a/task-10" }).to_string(),
    );
    // Timer due at 10:00:30
    read_task_line(
        NonPiTaskAgent::Agy,
        &mut state,
        &json!({ "type": "GENERIC", "status": "RUNNING", "created_at": "2026-06-01T10:00:00.000Z", "content": "background task with task id: a/task-20\nTask Description: Timer: 30s" }).to_string(),
    );

    let session_start = 1_780_308_000_000i64; // 10:00:00Z
    // At 10:02:30Z (due + 120s grace), timer becomes Completed!
    let now = session_start + 30_000 + 120_000;
    let list = agy_tasks(&state, Some(session_start), now, START_SLACK_MS);
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, "a/task-20");
    assert_eq!(list[0].status, TaskStatus::Completed);
    assert_eq!(list[1].id, "a/task-10");
    assert_eq!(list[1].status, TaskStatus::Lost);

    // 1ms before grace expires, timer is still Running
    let list_before = agy_tasks(&state, Some(session_start), now - 1, START_SLACK_MS);
    assert_eq!(list_before[0].id, "a/task-20");
    assert_eq!(list_before[0].status, TaskStatus::Running);
}

#[test]
fn agent_task_lines_grok_system_reminder_split_opener_and_closer() {
    let mut state = SessionTasks::default();
    let chunk = |text: &str, ts: f64, idx: Option<i64>| -> String {
        let mut update = json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "text": text }
        });
        if let Some(i) = idx {
            update["_meta"] = json!({ "promptIndex": i });
        }
        json!({ "timestamp": ts, "params": { "update": update } }).to_string()
    };

    // Split opener across two unindexed chunks
    read_task_line(
        NonPiTaskAgent::Grok,
        &mut state,
        &chunk("  <system-", 100.0, None),
    );
    assert!(matches!(
        state.grok_reminder,
        Some(GrokReminder::Prefix { .. })
    ));
    assert_eq!(state.prompt_at, None);

    read_task_line(
        NonPiTaskAgent::Grok,
        &mut state,
        &chunk("reminder>hidden body", 101.0, None),
    );
    assert!(matches!(
        state.grok_reminder,
        Some(GrokReminder::Notice { .. })
    ));
    assert_eq!(state.prompt_at, None);

    // Split closing tag across chunks
    read_task_line(
        NonPiTaskAgent::Grok,
        &mut state,
        &chunk("more </system-", 102.0, None),
    );
    assert!(matches!(
        state.grok_reminder,
        Some(GrokReminder::Notice { .. })
    ));

    read_task_line(
        NonPiTaskAgent::Grok,
        &mut state,
        &chunk("reminder>", 103.0, None),
    );
    assert_eq!(state.grok_reminder, None);
    assert_eq!(state.prompt_at, None);

    // Normal user prompt after reminder sets prompt_at
    read_task_line(
        NonPiTaskAgent::Grok,
        &mut state,
        &chunk("Hello Grok", 104.0, None),
    );
    assert_eq!(state.prompt_at, Some(104_000));
}

#[test]
fn agent_task_lines_grok_prefix_flushes_on_agent_answer_and_rewind_clears() {
    let mut state = SessionTasks::default();
    let user_prefix = json!({
        "timestamp": 200.0,
        "params": { "update": { "sessionUpdate": "user_message_chunk", "content": { "text": "<sys" } } }
    })
    .to_string();
    read_task_line(NonPiTaskAgent::Grok, &mut state, &user_prefix);
    assert_eq!(state.prompt_at, None);

    // Agent answers -> undecided prefix WAS a real user prompt!
    let answer = json!({
        "timestamp": 201.0,
        "params": { "update": { "sessionUpdate": "agent_message_chunk" } }
    })
    .to_string();
    read_task_line(NonPiTaskAgent::Grok, &mut state, &answer);
    assert_eq!(state.prompt_at, Some(200_000));
    assert_eq!(state.grok_reminder, None);

    // rewind_marker clears active reminder without setting prompt_at
    read_task_line(NonPiTaskAgent::Grok, &mut state, &user_prefix);
    assert!(state.grok_reminder.is_some());
    let rewind = json!({
        "timestamp": 202.0,
        "params": { "update": { "sessionUpdate": "rewind_marker" } }
    })
    .to_string();
    read_task_line(NonPiTaskAgent::Grok, &mut state, &rewind);
    assert_eq!(state.grok_reminder, None);
}

#[test]
fn agent_task_lines_grok_indexed_reminder_and_background_tasks_snapshot() {
    let mut state = SessionTasks::default();
    let idx_notice = json!({
        "timestamp": 300.0,
        "params": { "update": { "sessionUpdate": "user_message_chunk", "content": { "text": "<system-reminder>a" }, "_meta": { "promptIndex": 0 } } }
    })
    .to_string();
    read_task_line(NonPiTaskAgent::Grok, &mut state, &idx_notice);
    assert_eq!(
        state.grok_reminder,
        Some(GrokReminder::Notice {
            index: Some(0),
            tail: String::new()
        })
    );

    // Next chunk with same promptIndex=0 stays suppressed
    let idx_more = json!({
        "timestamp": 301.0,
        "params": { "update": { "sessionUpdate": "user_message_chunk", "content": { "text": "still reminder" }, "_meta": { "promptIndex": 0 } } }
    })
    .to_string();
    read_task_line(NonPiTaskAgent::Grok, &mut state, &idx_more);
    assert_eq!(state.prompt_at, None);

    // Next promptIndex=1 is a real user prompt
    let next_prompt = json!({
        "timestamp": 302.0,
        "params": { "update": { "sessionUpdate": "user_message_chunk", "content": { "text": "real question" }, "_meta": { "promptIndex": 1 } } }
    })
    .to_string();
    read_task_line(NonPiTaskAgent::Grok, &mut state, &next_prompt);
    assert_eq!(state.prompt_at, Some(302_000));

    // background_tasks snapshot flows through read_task_line
    let snap = json!({
        "params": { "update": { "sessionUpdate": "background_tasks", "tasks": [{ "task_id": "t1", "status": "running", "started_at": "1970-01-01T00:05:05.000Z" }] } }
    })
    .to_string();
    read_task_line(NonPiTaskAgent::Grok, &mut state, &snap);
    assert_eq!(task_count(&state, None, 400_000, START_SLACK_MS).running, 1);
}

#[test]
fn agent_task_lines_delegates_kimi() {
    let mut state = SessionTasks::default();
    let kimi_line = json!({
        "agentId": "main",
        "type": "task.started",
        "info": { "taskId": "k99", "status": "running", "detached": true, "startedAt": 1_780_308_000_000i64, "kind": "process", "command": "ls" }
    })
    .to_string();
    read_task_line(NonPiTaskAgent::Kimi, &mut state, &kimi_line);
    assert_eq!(state.recorded.tasks.len(), 1);
    assert!(state.recorded.tasks.contains_key("k99"));
}
