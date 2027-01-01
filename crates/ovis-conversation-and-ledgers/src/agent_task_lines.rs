//! Port of `ovis/server/agent-task-lines.ts`.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::agy_task_ledger::{ActiveTask, AgyTaskState, Dispatch, TaskRecord, read_agy_task};
use crate::datetime::{format_iso_ms, parse_iso_date_ms, parse_json_date_ms};
use crate::js_blank::js_trim_start;
use crate::protocol::{ListOnlyAgent, OmoTask, TaskStatus};
use crate::recorded_task_ledger::{
    RecordedTaskEntry, RecordedTaskState, grok_snapshot, read_recorded_task,
};

pub const START_SLACK_MS: i64 = 60_000;
const DUE_GRACE_MS: i64 = 120_000;
const RECENT_MS: i64 = 24 * 3_600_000;
const RECENT_LIMIT: usize = 10;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

const GROK_REMINDER: &str = "<system-reminder>";
const GROK_REMINDER_END: &str = "</system-reminder>";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NonPiTaskAgent {
    Agy,
    Grok,
    Kimi,
    Muse,
}

impl NonPiTaskAgent {
    #[must_use]
    pub const fn as_list_only(self) -> Option<ListOnlyAgent> {
        match self {
            Self::Kimi => Some(ListOnlyAgent::Kimi),
            Self::Muse => Some(ListOnlyAgent::Muse),
            Self::Agy | Self::Grok => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum GrokReminder {
    Prefix {
        index: Option<i64>,
        prefix: String,
        at: i64,
    },
    Notice {
        index: Option<i64>,
        tail: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTasks {
    pub recorded: RecordedTaskState,
    pub agy_history: IndexMap<String, TaskRecord>,
    pub agy_dispatch: IndexMap<i64, Dispatch>,
    pub prompt_at: Option<i64>,
    pub grok_reminder: Option<GrokReminder>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCount {
    pub running: usize,
    #[serde(rename = "turnRunning")]
    pub turn_running: usize,
    #[serde(rename = "promptAt")]
    pub prompt_at: Option<i64>,
    pub capped: bool,
}

fn take_first_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn take_last_chars(s: &str, n: usize) -> String {
    let mut chars: Vec<char> = s.chars().rev().take(n).collect();
    chars.reverse();
    chars.into_iter().collect()
}

fn grok_notice_chunk(state: &mut SessionTasks, index: Option<i64>, text: &str, tail: &str) {
    if index.is_some() {
        state.grok_reminder = Some(GrokReminder::Notice {
            index,
            tail: String::new(),
        });
        return;
    }
    let keep = GROK_REMINDER_END.len() - 1;
    let combined_head = format!("{tail}{}", take_first_chars(text, keep));
    if text.contains(GROK_REMINDER_END) || combined_head.contains(GROK_REMINDER_END) {
        state.grok_reminder = None;
    } else {
        let combined_tail = format!("{tail}{}", take_last_chars(text, keep));
        state.grok_reminder = Some(GrokReminder::Notice {
            index,
            tail: take_last_chars(&combined_tail, keep),
        });
    }
}

fn has_task_dash_digit(line: &str) -> bool {
    let bytes = line.as_bytes();
    let needle = b"/task-";
    let mut pos = 0usize;
    while let Some(found) = line[pos..].find("/task-") {
        let after = pos + found + needle.len();
        if bytes.get(after).is_some_and(u8::is_ascii_digit) {
            return true;
        }
        pos = after;
    }
    false
}

fn matches_agy_prefilter(state: &SessionTasks, line: &str) -> bool {
    !state.agy_dispatch.is_empty()
        || line.contains("USER_INPUT")
        || line.contains("SYSTEM_MESSAGE")
        || has_task_dash_digit(line)
        || line.contains("\"invoke_subagent\"")
        || line.contains("\"send_message\"")
}

fn matches_grok_prefilter(state: &SessionTasks, line: &str) -> bool {
    if line.contains("\"background_tasks\"")
        || line.contains("\"user_message_chunk\"")
        || line.contains("\"rewind_marker\"")
    {
        return true;
    }
    state.grok_reminder.is_some()
        && (line.contains("\"agent_message_chunk\"")
            || line.contains("\"agent_thought_chunk\"")
            || line.contains("\"tool_call\"")
            || line.contains("\"turn_completed\""))
}

fn as_nonneg_safe_int(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if let Some(i) = v.as_i64() {
        return (0..=MAX_SAFE_INTEGER).contains(&i).then_some(i);
    }
    if let Some(u) = v.as_u64() {
        return (u <= MAX_SAFE_INTEGER as u64).then_some(u as i64);
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f.fract() == 0.0
        && f >= 0.0
        && f <= MAX_SAFE_INTEGER as f64
    {
        return Some(f as i64);
    }
    None
}

fn is_grok_answer(update_kind: Option<&str>) -> bool {
    matches!(
        update_kind,
        Some("agent_message_chunk" | "agent_thought_chunk" | "tool_call" | "turn_completed")
    )
}

fn run_agy_on_session(state: &mut SessionTasks, entry: &Map<String, Value>) {
    let mut agy = AgyTaskState {
        tasks: state
            .recorded
            .tasks
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    ActiveTask {
                        at: v.at,
                        due: v.due,
                    },
                )
            })
            .collect(),
        agy_history: std::mem::take(&mut state.agy_history),
        agy_dispatch: std::mem::take(&mut state.agy_dispatch),
    };
    let _ = read_agy_task(&mut agy, entry);
    state.agy_history = agy.agy_history;
    state.agy_dispatch = agy.agy_dispatch;

    // Sync active task removals and additions back into state.recorded.tasks
    let old_rows: IndexMap<String, Option<OmoTask>> = state
        .recorded
        .tasks
        .drain(..)
        .map(|(k, v)| (k, v.row))
        .collect();
    for (id, active) in agy.tasks {
        let row = old_rows.get(&id).cloned().flatten();
        state.recorded.tasks.insert(
            id,
            RecordedTaskEntry {
                at: active.at,
                due: active.due,
                row,
            },
        );
    }
}

/// Processes a single JSONL line from an agent's transcript (`agy`, `grok`, `kimi`, or `muse`).
pub fn read_task_line(agent: NonPiTaskAgent, state: &mut SessionTasks, line: &str) {
    if let Some(list_only) = agent.as_list_only() {
        read_recorded_task(list_only, &mut state.recorded, line);
        return;
    }

    let passes_prefilter = match agent {
        NonPiTaskAgent::Agy => matches_agy_prefilter(state, line),
        NonPiTaskAgent::Grok => matches_grok_prefilter(state, line),
        NonPiTaskAgent::Kimi | NonPiTaskAgent::Muse => return,
    };
    if !passes_prefilter {
        return;
    }

    let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
        return;
    };

    if agent == NonPiTaskAgent::Agy {
        let Some(at) = parse_json_date_ms(entry.get("created_at")) else {
            return;
        };
        if entry.get("type").and_then(Value::as_str) == Some("USER_INPUT") {
            state.prompt_at = Some(at);
        }
        run_agy_on_session(state, &entry);
        return;
    }

    // Grok
    let Some(update) = entry
        .get("params")
        .and_then(Value::as_object)
        .and_then(|p| p.get("update"))
        .and_then(Value::as_object)
    else {
        return;
    };
    let update_kind = update.get("sessionUpdate").and_then(Value::as_str);

    if update_kind == Some("background_tasks")
        && let Some(tasks) = update.get("tasks").and_then(Value::as_array)
    {
        grok_snapshot(&mut state.recorded, tasks);
    } else if update_kind == Some("rewind_marker") {
        state.grok_reminder = None;
    } else if is_grok_answer(update_kind) {
        if let Some(GrokReminder::Prefix { at, .. }) = state.grok_reminder {
            state.prompt_at = Some(at);
        }
        state.grok_reminder = None;
    } else if update_kind == Some("user_message_chunk") {
        let Some(text) = update
            .get("content")
            .and_then(Value::as_object)
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
        else {
            return;
        };
        let Some(ts_sec) = entry.get("timestamp").and_then(Value::as_f64) else {
            return;
        };
        if !ts_sec.is_finite() {
            return;
        }
        let index = update
            .get("_meta")
            .and_then(Value::as_object)
            .and_then(|m| as_nonneg_safe_int(m.get("promptIndex")));
        let at = (ts_sec * 1000.0).round() as i64;

        let previous = state.grok_reminder.clone();
        if let Some(GrokReminder::Notice {
            index: prev_idx,
            ref tail,
        }) = previous
            && prev_idx == index
        {
            if index.is_none() {
                grok_notice_chunk(state, index, text, tail);
            }
            return;
        }

        if let Some(GrokReminder::Prefix {
            index: prev_idx,
            at: prev_at,
            ..
        }) = previous
            && prev_idx != index
        {
            state.prompt_at = Some(prev_at);
        }

        let prefix = match previous {
            Some(GrokReminder::Prefix {
                index: prev_idx,
                prefix,
                ..
            }) if prev_idx == index => prefix,
            _ => String::new(),
        };

        let part = if prefix.is_empty() {
            js_trim_start(text)
        } else {
            text
        };
        let remaining = GROK_REMINDER.len().saturating_sub(prefix.len());
        let head_part = take_first_chars(part, remaining);
        let head = format!("{prefix}{head_part}");

        if head == GROK_REMINDER {
            let body = &part[head_part.len()..];
            if index.is_none() && prefix.is_empty() && !body.is_empty() {
                state.grok_reminder = None;
            } else {
                grok_notice_chunk(state, index, body, "");
            }
            return;
        }
        if GROK_REMINDER.starts_with(&head) {
            state.grok_reminder = Some(GrokReminder::Prefix {
                index,
                prefix: head,
                at,
            });
            return;
        }
        state.grok_reminder = None;
        state.prompt_at = Some(at);
    }
}

/// Projects `state.agy_history` into sorted `OmoTask` rows (running newest-first, then up to 10
/// recent ended tasks within 24h newest-first).
#[must_use]
pub fn agy_tasks(state: &SessionTasks, started: Option<i64>, now: i64, slack: i64) -> Vec<OmoTask> {
    let mut running: Vec<(i64, OmoTask)> = Vec::new();
    let mut ended: Vec<(i64, OmoTask)> = Vec::new();

    for rec in state.agy_history.values() {
        let mut status = rec.status;
        let mut ended_at = rec.ended_at;
        if status == TaskStatus::Running {
            if let Some(s) = started
                && rec.started_at < s - slack
            {
                status = TaskStatus::Lost;
            } else if let Some(due) = rec.due
                && now >= due + DUE_GRACE_MS
            {
                status = TaskStatus::Completed;
                ended_at = Some(due);
            }
        }
        let task = OmoTask {
            id: rec.id.clone(),
            title: rec.title.clone(),
            category: Some(rec.category.clone()),
            model: rec.model.clone(),
            status,
            started_at: format_iso_ms(rec.started_at),
            ended_at: ended_at.and_then(format_iso_ms),
            turns: None,
            tool_calls: None,
            tokens: None,
            detail_kind: None,
        };
        if status == TaskStatus::Running {
            let sort_key = task
                .started_at
                .as_deref()
                .and_then(parse_iso_date_ms)
                .unwrap_or(rec.started_at);
            running.push((sort_key, task));
        } else {
            let at = ended_at.unwrap_or(rec.started_at);
            if now - at <= RECENT_MS {
                ended.push((at, task));
            }
        }
    }

    running.sort_by(|a, b| b.0.cmp(&a.0));
    ended.sort_by(|a, b| b.0.cmp(&a.0));

    let mut out: Vec<OmoTask> = running.into_iter().map(|(_, t)| t).collect();
    out.extend(ended.into_iter().take(RECENT_LIMIT).map(|(_, t)| t));
    out
}

/// Counts live running tasks across the session and current turn.
#[must_use]
pub fn task_count(state: &SessionTasks, started: Option<i64>, now: i64, slack: i64) -> TaskCount {
    let live: Vec<&RecordedTaskEntry> = state
        .recorded
        .tasks
        .values()
        .filter(|task| {
            started.is_none_or(|s| task.at >= s - slack)
                && task.due.is_none_or(|due| now < due + DUE_GRACE_MS)
        })
        .collect();
    let turn: Vec<&RecordedTaskEntry> = live
        .iter()
        .copied()
        .filter(|task| state.prompt_at.is_none_or(|p| task.at >= p))
        .collect();
    let capped = !turn.iter().any(|task| task.due.is_some());
    TaskCount {
        running: live.len(),
        turn_running: turn.len(),
        prompt_at: state.prompt_at,
        capped,
    }
}
