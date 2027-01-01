use std::fs::{self, OpenOptions};
use std::io::Write;

use ovis_conversation_and_ledgers::protocol::PaneContext;
use ovis_workspace_readers::session_plan_reader::{
    PlanBudget, PlanSource, forget_plans, plan_state, read_plan,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn write_jsonl(dir: &TempDir, name: &str, lines: &[Value]) -> std::path::PathBuf {
    let path = dir.path().join(name);
    let mut out = String::new();
    for line in lines {
        out.push_str(&line.to_string());
        out.push('\n');
    }
    fs::write(&path, out).unwrap();
    path
}

fn append_jsonl(path: &std::path::Path, line: &Value) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    writeln!(f, "{line}").unwrap();
}

fn codex_plan_line(ts: &str, plan: Value) -> Value {
    json!({
        "timestamp": ts,
        "type": "response_item",
        "payload": {
            "type": "function_call",
            "name": "update_plan",
            "call_id": "c1",
            "arguments": json!({ "plan": plan }).to_string()
        }
    })
}

#[test]
fn claude_task_create_update_blocked_by_and_delete() {
    let dir = TempDir::new().unwrap();
    let path = write_jsonl(
        &dir,
        "tasks.jsonl",
        &[
            json!({
                "type": "assistant",
                "timestamp": "2026-10-07T00:01:00.000Z",
                "message": { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "c1", "name": "TaskCreate", "input": { "subject": "Design", "activeForm": "Designing" } },
                    { "type": "tool_use", "id": "c2", "name": "TaskCreate", "input": { "subject": "Implement" } }
                ]}
            }),
            json!({
                "type": "user",
                "timestamp": "2026-10-07T00:01:05.000Z",
                "message": { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "c1", "content": "Task #1 created successfully: Design" },
                    { "type": "tool_result", "tool_use_id": "c2", "content": "Task #2 created successfully: Implement" }
                ]}
            }),
            json!({
                "type": "assistant",
                "timestamp": "2026-10-07T00:02:00.000Z",
                "message": { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "u1", "name": "TaskUpdate", "input": { "taskId": "1", "status": "in_progress", "owner": "alice" } },
                    { "type": "tool_use", "id": "u2", "name": "TaskUpdate", "input": { "taskId": "2", "addBlockedBy": ["1"] } }
                ]}
            }),
            json!({
                "type": "user",
                "timestamp": "2026-10-07T00:02:05.000Z",
                "message": { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "u1", "content": "ok" },
                    { "type": "tool_result", "tool_use_id": "u2", "content": "ok" }
                ]}
            }),
        ],
    );

    let mut budget = PlanBudget::default();
    let steps = read_plan(PlanSource::ClaudeTranscript, &path, &mut budget).unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].label, "Design");
    assert_eq!(steps[0].active.as_deref(), Some("Designing"));
    assert_eq!(steps[0].owner.as_deref(), Some("alice"));
    assert_eq!(steps[0].status, "in_progress");
    assert_eq!(steps[1].blocked_by, vec!["1"]);

    // Delete task 1: task 2's blocked_by should clear "1"
    append_jsonl(
        &path,
        &json!({
            "type": "assistant",
            "timestamp": "2026-10-07T00:03:00.000Z",
            "message": { "role": "assistant", "content": [
                { "type": "tool_use", "id": "u3", "name": "TaskUpdate", "input": { "taskId": "1", "status": "deleted" } }
            ]}
        }),
    );
    append_jsonl(
        &path,
        &json!({
            "type": "user",
            "timestamp": "2026-10-07T00:03:01.000Z",
            "message": { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "u3", "content": "ok" }
            ]}
        }),
    );

    let mut b2 = PlanBudget::default();
    let after = read_plan(PlanSource::ClaudeTranscript, &path, &mut b2).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, "2");
    assert!(after[0].blocked_by.is_empty());
}

#[test]
fn claude_completed_plan_resets_when_new_task_created_and_tracks_add_blocks() {
    let dir = TempDir::new().unwrap();
    let path = write_jsonl(
        &dir,
        "reset.jsonl",
        &[
            json!({
                "type": "assistant",
                "timestamp": "2026-10-07T00:01:00.000Z",
                "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": "c1", "name": "TaskCreate", "input": { "subject": "Old" } }] }
            }),
            json!({
                "type": "user",
                "timestamp": "2026-10-07T00:01:01.000Z",
                "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "c1", "content": "Task #1 created" }] }
            }),
            json!({
                "type": "assistant",
                "timestamp": "2026-10-07T00:02:00.000Z",
                "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": "u1", "name": "TaskUpdate", "input": { "taskId": "1", "status": "completed" } }] }
            }),
            json!({
                "type": "user",
                "timestamp": "2026-10-07T00:02:02.000Z",
                "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "u1", "content": "ok" }] }
            }),
        ],
    );
    let mut b1 = PlanBudget::default();
    let s1 = read_plan(PlanSource::ClaudeTranscript, &path, &mut b1).unwrap();
    assert_eq!(s1.len(), 1);
    assert_eq!(s1[0].status, "completed");
    assert_eq!(s1[0].ended_at.as_deref(), Some("2026-10-07T00:02:02.000Z"));

    // Creating a new task after all existing tasks are completed clears old completed tasks
    append_jsonl(
        &path,
        &json!({
            "type": "assistant",
            "timestamp": "2026-10-07T00:03:00.000Z",
            "message": { "role": "assistant", "content": [
                { "type": "tool_use", "id": "c2", "name": "TaskCreate", "input": { "subject": "Fresh A" } },
                { "type": "tool_use", "id": "c3", "name": "TaskCreate", "input": { "subject": "Fresh B" } }
            ]}
        }),
    );
    append_jsonl(
        &path,
        &json!({
            "type": "user",
            "timestamp": "2026-10-07T00:03:01.000Z",
            "message": { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "c2", "content": "Task #2 created" },
                { "type": "tool_result", "tool_use_id": "c3", "content": "Task #3 created" }
            ]}
        }),
    );
    append_jsonl(
        &path,
        &json!({
            "type": "assistant",
            "timestamp": "2026-10-07T00:04:00.000Z",
            "message": { "role": "assistant", "content": [
                { "type": "tool_use", "id": "u2", "name": "TaskUpdate", "input": { "taskId": "2", "addBlocks": ["3"] } }
            ]}
        }),
    );
    append_jsonl(
        &path,
        &json!({
            "type": "user",
            "timestamp": "2026-10-07T00:04:01.000Z",
            "message": { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "u2", "content": "ok" }
            ]}
        }),
    );

    let mut b2 = PlanBudget::default();
    let s2 = read_plan(PlanSource::ClaudeTranscript, &path, &mut b2).unwrap();
    assert_eq!(s2.len(), 2);
    assert_eq!(s2[0].id, "2");
    assert_eq!(s2[1].id, "3");
    assert_eq!(s2[1].blocked_by, vec!["2"]);
}

#[test]
fn claude_failed_tool_result_does_not_apply_pending_call() {
    let dir = TempDir::new().unwrap();
    let path = write_jsonl(
        &dir,
        "err.jsonl",
        &[
            json!({
                "type": "assistant",
                "timestamp": "2026-10-07T00:01:00.000Z",
                "message": { "role": "assistant", "content": [{
                    "type": "tool_use",
                    "id": "c1",
                    "name": "TaskCreate",
                    "input": { "subject": "ShouldNotExist" }
                }]}
            }),
            json!({
                "type": "user",
                "timestamp": "2026-10-07T00:01:01.000Z",
                "message": { "role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "c1",
                    "is_error": true,
                    "content": "rejected"
                }]}
            }),
        ],
    );
    let mut b = PlanBudget::default();
    assert_eq!(read_plan(PlanSource::ClaudeTranscript, &path, &mut b), None);
}

#[test]
fn codex_update_plan_preserves_timestamps_and_chains_blocked_by() {
    let dir = TempDir::new().unwrap();
    let path = write_jsonl(
        &dir,
        "codex.jsonl",
        &[
            codex_plan_line(
                "2026-10-07T00:01:00.000Z",
                json!([
                    { "step": "Read", "status": "in_progress" },
                    { "step": "Write", "status": "pending" }
                ]),
            ),
            codex_plan_line(
                "2026-10-07T00:02:00.000Z",
                json!([
                    { "step": "Read", "status": "completed" },
                    { "step": "Write", "status": "in_progress" }
                ]),
            ),
        ],
    );
    let mut b = PlanBudget::default();
    let steps = read_plan(PlanSource::CodexTranscript, &path, &mut b).unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].label, "Read");
    assert_eq!(steps[0].status, "completed");
    assert_eq!(
        steps[0].started_at.as_deref(),
        Some("2026-10-07T00:01:00.000Z")
    );
    assert_eq!(
        steps[0].ended_at.as_deref(),
        Some("2026-10-07T00:02:00.000Z")
    );
    assert_eq!(steps[1].label, "Write");
    assert_eq!(steps[1].status, "in_progress");
    assert_eq!(steps[1].blocked_by, vec!["1"]);
}

#[test]
fn codex_turn_context_and_token_count_metadata() {
    let dir = TempDir::new().unwrap();
    let path = write_jsonl(
        &dir,
        "codex-meta.jsonl",
        &[
            json!({
                "timestamp": "2026-10-07T00:01:00.000Z",
                "type": "turn_context",
                "payload": {
                    "model": "gpt-5.4",
                    "effort": "high"
                }
            }),
            json!({
                "timestamp": "2026-10-07T00:02:00.000Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "model_context_window": 258_400,
                        "last_token_usage": { "total_tokens": 42_000 }
                    }
                }
            }),
        ],
    );
    let mut b = PlanBudget::default();
    let state = plan_state(PlanSource::CodexTranscript, &path, &mut b);
    assert!(!state.behind);
    let meta = state.metadata.unwrap();
    assert_eq!(meta.model.as_deref(), Some("gpt-5.4"));
    assert_eq!(meta.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(
        meta.context,
        Some(PaneContext {
            used: 42_000,
            window: Some(258_400),
        })
    );
}

#[test]
fn plan_budget_pauses_large_file_and_resumes_on_next_call() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("budget.jsonl");
    let line1 = codex_plan_line(
        "2026-10-07T00:01:00.000Z",
        json!([{ "step": "First", "status": "pending" }]),
    )
    .to_string();
    let pad = json!({ "type": "noop", "pad": "x".repeat(4096) }).to_string();
    let line3 = codex_plan_line(
        "2026-10-07T00:02:00.000Z",
        json!([
            { "step": "First", "status": "completed" },
            { "step": "Second", "status": "in_progress" }
        ]),
    )
    .to_string();
    let mut content = format!("{line1}\n");
    for _ in 0..30 {
        content.push_str(&pad);
        content.push('\n');
    }
    content.push_str(&line3);
    content.push('\n');
    fs::write(&path, content).unwrap();

    let mut zero = PlanBudget { left: 0 };
    let r0 = plan_state(PlanSource::CodexTranscript, &path, &mut zero);
    assert!(r0.behind);
    assert_eq!(r0.steps, None);

    let mut full = PlanBudget::default();
    let r1 = plan_state(PlanSource::CodexTranscript, &path, &mut full);
    assert!(!r1.behind);
    let steps = r1.steps.unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].status, "completed");
    assert_eq!(steps[1].status, "in_progress");
}

#[test]
fn file_truncation_resets_reader_state() {
    let dir = TempDir::new().unwrap();
    let path = write_jsonl(
        &dir,
        "trunc.jsonl",
        &[codex_plan_line(
            "2026-10-07T00:01:00.000Z",
            json!([
                { "step": "Old step", "status": "in_progress" },
                { "step": "Extra", "status": "pending" }
            ]),
        )],
    );
    let mut b1 = PlanBudget::default();
    assert_eq!(
        read_plan(PlanSource::CodexTranscript, &path, &mut b1)
            .unwrap()
            .len(),
        2
    );

    let shorter = codex_plan_line(
        "2026-10-07T00:02:00.000Z",
        json!([{ "step": "New", "status": "pending" }]),
    )
    .to_string();
    fs::write(&path, format!("{shorter}\n")).unwrap();

    let mut b2 = PlanBudget::default();
    let steps = read_plan(PlanSource::CodexTranscript, &path, &mut b2).unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].label, "New");
}

#[test]
fn context_clear_resets_claude_metadata_and_chain() {
    let dir = TempDir::new().unwrap();
    let path = write_jsonl(
        &dir,
        "clear.jsonl",
        &[
            json!({ "type": "user", "uuid": "u1", "parentUuid": null, "message": { "role": "user", "content": "hi" } }),
            json!({
                "type": "assistant", "uuid": "a1", "parentUuid": "u1",
                "message": { "role": "assistant", "model": "claude-opus-5-5", "content": [], "usage": { "input_tokens": 250_000 } }
            }),
            json!({
                "type": "user", "uuid": "u2", "parentUuid": "a1",
                "message": { "role": "user", "content": "<command-name>/clear</command-name>" }
            }),
        ],
    );
    let mut b = PlanBudget::default();
    let state = plan_state(PlanSource::ClaudeTranscript, &path, &mut b);
    let meta = state.metadata.unwrap();
    assert_eq!(meta.context, None);
    assert_eq!(meta.model, None);
}

#[test]
fn missing_file_and_forget_plans_behave_cleanly() {
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("nope.jsonl");
    let mut b = PlanBudget::default();
    let state = plan_state(PlanSource::ClaudeTranscript, &missing, &mut b);
    assert_eq!(state.steps, None);
    assert!(!state.behind);
    assert_eq!(state.metadata, None);

    forget_plans();
}
