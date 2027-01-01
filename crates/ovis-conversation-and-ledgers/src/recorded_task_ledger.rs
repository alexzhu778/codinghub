//! Port of `ovis/server/recorded-task-ledger.ts`.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::datetime::{format_iso_ms, parse_iso_date_ms, parse_json_date_ms};
use crate::js_blank::js_trim;
use crate::protocol::{ListOnlyAgent, OmoTask, TaskStatus};

const ENDED_LIMIT: usize = 10;
const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedTaskEntry {
    pub at: i64,
    pub due: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<OmoTask>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuseLink {
    pub at: i64,
    pub title: Option<String>,
    pub bash: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedTaskState {
    pub tasks: IndexMap<String, RecordedTaskEntry>,
    pub ended: IndexMap<String, OmoTask>,
    pub muse_links: IndexMap<String, MuseLink>,
}

fn slice_utf16(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        let next = units + ch.len_utf16();
        if next > max_units {
            return &s[..byte_idx];
        }
        units = next;
    }
    s
}

fn label(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    let trimmed = js_trim(s);
    if trimmed.is_empty() {
        None
    } else {
        Some(slice_utf16(trimmed, 300).to_string())
    }
}

fn number_as_i64(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).ok();
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
    {
        return Some(f.trunc() as i64);
    }
    None
}


fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

fn outcome(value: Option<&str>) -> Option<TaskStatus> {
    match value? {
        "completed" => Some(TaskStatus::Completed),
        "failed" | "timed_out" => Some(TaskStatus::Failed),
        "cancelled" | "canceled" | "killed" => Some(TaskStatus::Cancelled),
        "lost" => Some(TaskStatus::Lost),
        _ => None,
    }
}

fn start(
    state: &mut RecordedTaskState,
    id: &str,
    at: i64,
    category: Option<String>,
    title: Option<String>,
) {
    let Some(started_at) = format_iso_ms(at) else {
        return;
    };
    state.ended.shift_remove(id);
    state.tasks.insert(
        id.to_string(),
        RecordedTaskEntry {
            at,
            due: None,
            row: Some(OmoTask {
                id: id.to_string(),
                title: title.unwrap_or_else(|| id.to_string()),
                category,
                model: None,
                status: TaskStatus::Running,
                started_at: Some(started_at),
                ended_at: None,
                turns: None,
                tool_calls: None,
                tokens: None,
                detail_kind: None,
            }),
        },
    );
}

fn finish(state: &mut RecordedTaskState, id: &str, value: Option<&str>, at: Option<i64>) {
    let task = state.tasks.shift_remove(id).and_then(|entry| entry.row);
    let Some(status) = outcome(value) else {
        return;
    };
    let Some(mut row) = task else {
        return;
    };
    row.status = status;
    row.ended_at = at.and_then(format_iso_ms);
    state.ended.insert(id.to_string(), row);
    if state.ended.len() > ENDED_LIMIT {
        state.ended.shift_remove_index(0);
    }
}

/// Returns active tasks started at or after `since`, followed by recent ended tasks in reverse order.
#[must_use]
pub fn recorded_rows(state: &RecordedTaskState, since: i64, now: i64) -> Vec<OmoTask> {
    let mut out: Vec<OmoTask> = state
        .tasks
        .values()
        .filter_map(|entry| {
            if entry.at >= since {
                entry.row.clone()
            } else {
                None
            }
        })
        .collect();

    let mut ended: Vec<OmoTask> = state
        .ended
        .values()
        .filter(|row| {
            let started_ok = row
                .started_at
                .as_deref()
                .and_then(parse_iso_date_ms)
                .is_some_and(|ts| ts >= since);
            let ended_ok = row
                .ended_at
                .as_deref()
                .or(row.started_at.as_deref())
                .and_then(parse_iso_date_ms)
                .is_some_and(|ts| ts >= now - DAY_MS);
            started_ok && ended_ok
        })
        .cloned()
        .collect();
    ended.reverse();
    out.extend(ended);
    out
}

/// Replaces `state.tasks` and `state.ended` from a Grok `background_tasks` snapshot array.
pub fn grok_snapshot(state: &mut RecordedTaskState, tasks: &[Value]) {
    state.tasks.clear();
    state.ended.clear();
    for job in tasks {
        let Some(obj) = job.as_object() else {
            continue;
        };
        let Some(task_id) = obj.get("task_id").and_then(Value::as_str) else {
            continue;
        };
        let title = label(obj.get("display_command"))
            .or_else(|| label(obj.get("command")))
            .or_else(|| label(obj.get("description")));
        if let Some(started_ms) = parse_json_date_ms(obj.get("started_at")) {
            start(state, task_id, started_ms, label(obj.get("kind")), title);
        }
        let status_str = obj.get("status").and_then(Value::as_str);
        if status_str != Some("running") {
            let ended_ms = parse_json_date_ms(obj.get("ended_at"));
            finish(state, task_id, status_str, ended_ms);
        }
    }
}

fn kimi_record(state: &mut RecordedTaskState, entry: &Map<String, Value>) {
    if entry.get("agentId").and_then(Value::as_str) != Some("main") {
        return;
    }
    let Some(info) = entry.get("info").and_then(Value::as_object) else {
        return;
    };
    let Some(task_id) = info.get("taskId").and_then(Value::as_str) else {
        return;
    };
    match entry.get("type").and_then(Value::as_str) {
        Some("task.started") => {
            let status_ok = info.get("status").and_then(Value::as_str) == Some("running");
            let detached_ok = info.get("detached").and_then(Value::as_bool) == Some(true);
            let started_at = number_as_i64(info.get("startedAt"));
            let kind = info.get("kind").and_then(Value::as_str);
            if status_ok
                && detached_ok
                && let Some(at) = started_at
                && let Some(cat) = match kind {
                    Some("process") => Some("bash"),
                    Some("agent") => Some("subagent"),
                    _ => None,
                }
            {
                let title = label(info.get("description")).or_else(|| label(info.get("command")));
                start(state, task_id, at, Some(cat.to_string()), title);
            }
        }
        Some("task.terminated") => {
            let end_at =
                number_as_i64(info.get("endedAt")).or_else(|| number_as_i64(entry.get("time")));
            finish(
                state,
                task_id,
                info.get("status").and_then(Value::as_str),
                end_at,
            );
        }
        _ => {}
    }
}

fn muse_record(state: &mut RecordedTaskState, entry: &Map<String, Value>) {
    let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
        return;
    };
    let Some(recorded_at) = entry.get("recorded_at").and_then(Value::as_f64) else {
        return;
    };
    if !recorded_at.is_finite() {
        return;
    }
    let at = (recorded_at / 1000.0).floor() as i64;
    let payload_type = entry.get("payload_type").and_then(Value::as_str);

    if payload_type == Some("runtime.session") {
        let Some(e) = payload.get("event").and_then(Value::as_object) else {
            return;
        };
        let Some(id) = e.get("task_id").and_then(Value::as_str) else {
            return;
        };
        let pkind = payload.get("kind").and_then(Value::as_str);
        let ekind = e.get("kind").and_then(Value::as_str);

        if pkind == Some("run")
            && ekind == Some("task_stream_linked")
            && e.get("execution_mode").and_then(Value::as_str) == Some("background")
        {
            let title = e
                .get("display")
                .and_then(Value::as_object)
                .and_then(|d| label(d.get("prompt_preview")));
            state.muse_links.insert(
                id.to_string(),
                MuseLink {
                    at,
                    title,
                    bash: false,
                },
            );
        } else if pkind == Some("task") && ekind == Some("proposed") {
            if let Some(link) = state.muse_links.get_mut(id)
                && e.get("task_kind").and_then(Value::as_str) == Some("tool.bash")
            {
                link.bash = true;
            } else {
                state.muse_links.shift_remove(id);
            }
        } else if pkind == Some("task") && ekind == Some("started") {
            if let Some(link) = state.muse_links.shift_remove(id)
                && link.bash
            {
                start(state, id, link.at, Some("bash".to_string()), link.title);
            }
        } else if pkind == Some("task")
            && ekind == Some("output")
            && let Some(chunk_str) = e.get("chunk").and_then(Value::as_str)
            && state.tasks.contains_key(id)
        {
            let Ok(chunk_val) = serde_json::from_str::<Value>(chunk_str) else {
                return;
            };
            if let Some(chunk) = chunk_val.as_object() {
                let term_status = chunk.get("terminal_status").and_then(Value::as_str);
                if outcome(term_status).is_some() {
                    let failed = term_status == Some("completed")
                        && chunk
                            .get("exit_code")
                            .and_then(Value::as_f64)
                            .is_some_and(|code| code != 0.0);
                    finish(
                        state,
                        id,
                        if failed { Some("failed") } else { term_status },
                        Some(at),
                    );
                }
            }
        } else if pkind == Some("task") && outcome(ekind).is_some() {
            state.muse_links.shift_remove(id);
            finish(state, id, ekind, Some(at));
        }
        return;
    }

    let Some(rec) = payload.get("record").and_then(Value::as_object) else {
        return;
    };
    let Some(id) = rec.get("subagent_id").and_then(Value::as_str) else {
        return;
    };
    match payload_type {
        Some("subagent.control.spawn_accepted") => {
            let title = label(rec.get("objective")).or_else(|| label(rec.get("role")));
            start(state, id, at, Some("subagent".to_string()), title);
        }
        Some("subagent.control.status_updated") => {
            let status = rec.get("control_status").and_then(Value::as_str);
            if outcome(status).is_some() {
                finish(state, id, status, Some(at));
            }
        }
        Some("subagent.control.result_ready") => {
            let status = if is_truthy(rec.get("error_kind")) {
                "failed"
            } else if rec.get("result_report_outcome").and_then(Value::as_str) == Some("reported") {
                "completed"
            } else {
                "lost"
            };
            finish(state, id, Some(status), Some(at));
        }
        _ => {}
    }
}

fn matches_recorded_prefilter(agent: ListOnlyAgent, line: &str) -> bool {
    match agent {
        ListOnlyAgent::Kimi => {
            line.contains("\"task.started\"") || line.contains("\"task.terminated\"")
        }
        ListOnlyAgent::Muse => {
            const TOKENS: &[&str] = &[
                "\"task_stream_linked\"",
                "\"proposed\"",
                "\"started\"",
                "\"output\"",
                "\"completed\"",
                "\"failed\"",
                "\"cancelled\"",
                "\"subagent.control.spawn_accepted\"",
                "\"subagent.control.status_updated\"",
                "\"subagent.control.result_ready\"",
            ];
            TOKENS.iter().any(|tok| line.contains(tok))
        }
    }
}

/// Processes a single JSONL line for a list-only recorded task agent (`kimi` or `muse`).
pub fn read_recorded_task(agent: ListOnlyAgent, state: &mut RecordedTaskState, line: &str) {
    if !matches_recorded_prefilter(agent, line) {
        return;
    }
    let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
        return;
    };
    match agent {
        ListOnlyAgent::Kimi => kimi_record(state, &entry),
        ListOnlyAgent::Muse => muse_record(state, &entry),
    }
}
