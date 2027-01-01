//! Port of `ovis/server/agy-task-ledger.ts`.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::datetime::parse_json_date_ms;
use crate::js_blank::{is_js_whitespace, js_trim};
use crate::protocol::{OmoTaskResult, TaskResultStatus, TaskStatus};

const TIMER_LIMIT_MS: i64 = 24 * 3_600_000;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
const RESULT_MAX_UTF16: usize = 16_000;

const SYSTEM_MESSAGE_PREAMBLE: &str = "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub title: String,
    pub category: String,
    pub model: Option<String>,
    pub status: TaskStatus,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub due: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Dispatch {
    Invoke {
        title: String,
        category: String,
        model: Option<String>,
    },
    Send {
        id: String,
        at: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTask {
    pub at: i64,
    pub due: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyTaskState {
    pub tasks: IndexMap<String, ActiveTask>,
    pub agy_history: IndexMap<String, TaskRecord>,
    pub agy_dispatch: IndexMap<i64, Dispatch>,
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

fn label_str(s: &str) -> Option<String> {
    let trimmed = js_trim(s);
    if trimmed.is_empty() {
        None
    } else {
        Some(slice_utf16(trimmed, 300).to_string())
    }
}

fn as_safe_integer(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if let Some(i) = v.as_i64() {
        if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&i) {
            return Some(i);
        }
        return None;
    }
    if let Some(u) = v.as_u64() {
        if u <= MAX_SAFE_INTEGER as u64 {
            return Some(u as i64);
        }
        return None;
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f.fract() == 0.0
        && f >= -(MAX_SAFE_INTEGER as f64)
        && f <= MAX_SAFE_INTEGER as f64
    {
        return Some(f as i64);
    }
    None
}

fn is_ascii_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_uuid_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.len() < 36 {
        return None;
    }
    for (i, &b) in bytes[..36].iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    Some(&s[..36])
}

/// Matches `^[\w-]+/task-\d+$`.
fn is_task_sender(s: &str) -> bool {
    let Some((prefix, rest)) = s.split_once("/task-") else {
        return false;
    };
    !prefix.is_empty()
        && prefix.bytes().all(|b| is_ascii_word(b) || b == b'-')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
}

/// Scans for a `[\w-]+/task-\d+` identifier at the start of `s`.
fn take_task_id_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut prefix_len = 0usize;
    while prefix_len < bytes.len()
        && (is_ascii_word(bytes[prefix_len]) || bytes[prefix_len] == b'-')
    {
        prefix_len += 1;
    }
    if prefix_len == 0 {
        return None;
    }
    let after_prefix = &s[prefix_len..];
    let digits = after_prefix.strip_prefix("/task-")?;
    let mut digit_len = 0usize;
    while digit_len < digits.len() && digits.as_bytes()[digit_len].is_ascii_digit() {
        digit_len += 1;
    }
    if digit_len == 0 {
        return None;
    }
    Some(&s[..prefix_len + 6 + digit_len])
}

fn remember_dispatch(state: &mut AgyTaskState, entry: &Map<String, Value>, at: Option<i64>) {
    state.agy_dispatch.clear();
    let Some(index) = as_safe_integer(entry.get("step_index")) else {
        return;
    };
    let Some(tool_calls) = entry.get("tool_calls").and_then(Value::as_array) else {
        return;
    };
    for (offset, raw) in tool_calls.iter().enumerate() {
        let Some(call) = raw.as_object() else {
            continue;
        };
        let Some(args) = call.get("args").and_then(Value::as_object) else {
            continue;
        };
        let slot = index + 1 + offset as i64;
        match call.get("name").and_then(Value::as_str) {
            Some("invoke_subagent") => {
                let category = label(args.get("TypeName"));
                let model = label(args.get("Model"));
                let title = label(args.get("Role"))
                    .or_else(|| category.clone())
                    .unwrap_or_else(|| "Subagent".to_string());
                let category = category.unwrap_or_else(|| "subagent".to_string());
                let model = if model.as_deref() == Some("inherit") {
                    None
                } else {
                    model
                };
                state.agy_dispatch.insert(
                    slot,
                    Dispatch::Invoke {
                        title,
                        category,
                        model,
                    },
                );
            }
            Some("send_message") => {
                if let Some(recipient) = args.get("Recipient").and_then(Value::as_str) {
                    state.agy_dispatch.insert(
                        slot,
                        Dispatch::Send {
                            id: recipient.to_string(),
                            at,
                        },
                    );
                }
            }
            _ => {}
        }
    }
}

struct Notice {
    id: String,
    status: TaskResultStatus,
    body: Option<String>,
}

fn strip_system_preamble(content: &str) -> &str {
    if let Some(after) = content.strip_prefix(SYSTEM_MESSAGE_PREAMBLE) {
        let trimmed = after.trim_start_matches(is_js_whitespace);
        if trimmed.starts_with("<SYSTEM_MESSAGE>") {
            return trimmed;
        }
    }
    content
}

fn take_non_ws(s: &str) -> Option<(&str, &str)> {
    let end = s
        .char_indices()
        .find(|&(_, ch)| is_js_whitespace(ch))
        .map_or(s.len(), |(idx, _)| idx);
    if end == 0 {
        None
    } else {
        Some((&s[..end], &s[end..]))
    }
}

fn take_htab_spaces(s: &str) -> Option<&str> {
    let trimmed = s.trim_start_matches([' ', '\t']);
    if trimmed.len() == s.len() {
        None
    } else {
        Some(trimmed)
    }
}

fn strip_trailing_system_close(s: &str) -> &str {
    let without_ws = s.trim_end_matches(is_js_whitespace);
    if let Some(before_tag) = without_ws.strip_suffix("</SYSTEM_MESSAGE>") {
        if let Some(before_crlf) = before_tag.strip_suffix("\r\n") {
            return before_crlf;
        }
        if let Some(before_lf) = before_tag.strip_suffix('\n') {
            return before_lf;
        }
    }
    s
}

/// Matches `^Command exited with code [1-9]\d*\b`.
fn is_nonzero_exit(body: &str) -> bool {
    let Some(rest) = body.strip_prefix("Command exited with code ") else {
        return false;
    };
    let bytes = rest.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !matches!(first, b'1'..=b'9') {
        return false;
    }
    let mut i = 1usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i == bytes.len() || !is_ascii_word(bytes[i])
}

/// Case-insensitive prefix match that checks a trailing word boundary (`\b`).
fn strip_ci_word_prefix<'a>(s: &'a str, word: &str) -> Option<&'a str> {
    if s.len() < word.len() {
        return None;
    }
    let head = s.get(..word.len())?;
    if !head.eq_ignore_ascii_case(word) {
        return None;
    }
    let rest = &s[word.len()..];
    if let Some(&next) = rest.as_bytes().first()
        && is_ascii_word(next)
    {
        return None;
    }
    Some(rest)
}

fn parse_notice(content: &str) -> Option<Notice> {
    let message = strip_system_preamble(content);
    let mut cur = message;
    if let Some(after_tag) = cur.strip_prefix("<SYSTEM_MESSAGE>") {
        cur = after_tag.trim_start_matches(is_js_whitespace);
    }
    cur = cur.strip_prefix("[Message]")?;
    cur = take_htab_spaces(cur)?;
    if let Some(after_ts) = cur.strip_prefix("timestamp=") {
        let (_, after_val) = take_non_ws(after_ts)?;
        cur = take_htab_spaces(after_val)?;
    }
    let after_sender = cur.strip_prefix("sender=")?;
    let (sender, after_val) = take_non_ws(after_sender)?;
    cur = take_htab_spaces(after_val)?;
    if let Some(after_prio) = cur.strip_prefix("priority=") {
        let (_, after_p_val) = take_non_ws(after_prio)?;
        cur = take_htab_spaces(after_p_val)?;
    }
    let after_content = cur.strip_prefix("content=")?;
    let text = strip_trailing_system_close(after_content);

    if is_task_sender(sender) {
        let prefix = format!("Task id \"{sender}\" finished with result:");
        let body = text.strip_prefix(&prefix).map(|s| js_trim(s).to_string());
        let status = match body.as_deref() {
            Some(b) if !b.is_empty() && is_nonzero_exit(b) => TaskResultStatus::Failed,
            _ => TaskResultStatus::Completed,
        };
        return Some(Notice {
            id: sender.to_string(),
            status,
            body,
        });
    }

    if sender != "system" {
        return None;
    }

    // `^Subagent (UUID) (has gone idle\b|(?:was |has been )?(killed|terminated|cancelled|canceled|failed|errored)\b)` (i)
    if text.len() < 9 || !text.get(..9)?.eq_ignore_ascii_case("subagent ") {
        return None;
    }
    let after_sub = &text[9..];
    let uuid = is_uuid_prefix(after_sub)?;
    let after_uuid = after_sub.get(36..)?.strip_prefix(' ')?;

    if let Some(rest) = strip_ci_word_prefix(after_uuid, "has gone idle") {
        let rest = rest.strip_prefix('.').unwrap_or(rest);
        let rest = rest
            .strip_prefix(" This was the subagent's most recent response:")
            .unwrap_or(rest);
        return Some(Notice {
            id: uuid.to_string(),
            status: TaskResultStatus::Completed,
            body: Some(js_trim(rest).to_string()),
        });
    }

    let after_aux = if after_uuid.len() >= 4 && after_uuid.get(..4)?.eq_ignore_ascii_case("was ") {
        &after_uuid[4..]
    } else if after_uuid.len() >= 9 && after_uuid.get(..9)?.eq_ignore_ascii_case("has been ") {
        &after_uuid[9..]
    } else {
        after_uuid
    };

    const VERBS: &[(&str, TaskResultStatus)] = &[
        ("killed", TaskResultStatus::Cancelled),
        ("terminated", TaskResultStatus::Cancelled),
        ("cancelled", TaskResultStatus::Cancelled),
        ("canceled", TaskResultStatus::Cancelled),
        ("failed", TaskResultStatus::Failed),
        ("errored", TaskResultStatus::Failed),
    ];

    for &(verb, status) in VERBS {
        if let Some(rest) = strip_ci_word_prefix(after_aux, verb) {
            let rest = rest
                .strip_prefix('.')
                .or_else(|| rest.strip_prefix(':'))
                .unwrap_or(rest);
            return Some(Notice {
                id: uuid.to_string(),
                status,
                body: Some(js_trim(rest).to_string()),
            });
        }
    }

    None
}

fn finish(state: &mut AgyTaskState, id: &str, status: TaskResultStatus, at: i64) {
    state.tasks.shift_remove(id);
    if let Some(rec) = state.agy_history.get_mut(id) {
        rec.status = status.into();
        rec.ended_at = Some(at);
    }
}

/// Matches `^Created the following subagent:\s*\{[\s\S]*?"conversationId"\s*:\s*"(UUID)"` (i).
fn parse_created_subagent_id(content: &str) -> Option<String> {
    let prefix = "Created the following subagent:";
    if content.len() < prefix.len() || !content.get(..prefix.len())?.eq_ignore_ascii_case(prefix) {
        return None;
    }
    let after_prefix = content[prefix.len()..].trim_start_matches(is_js_whitespace);
    let rest = after_prefix.strip_prefix('{')?;
    // Search for `"conversationId"` case-insensitively, followed by `\s*:\s*"(UUID)"`.
    let needle = "\"conversationid\"";
    let lower = rest.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(pos) = lower[search_from..].find(needle) {
        let abs = search_from + pos + needle.len();
        let after_key = rest[abs..].trim_start_matches(is_js_whitespace);
        if let Some(after_colon) = after_key.strip_prefix(':') {
            let after_colon = after_colon.trim_start_matches(is_js_whitespace);
            if let Some(after_quote) = after_colon.strip_prefix('"')
                && let Some(uuid) = is_uuid_prefix(after_quote)
                && after_quote.as_bytes().get(36) == Some(&b'"')
            {
                return Some(uuid.to_string());
            }
        }
        search_from = abs;
    }
    None
}

/// Matches `^Message sent(?:[.!]| to \S+[.!]?)?\s*$` (i).
fn is_message_sent(content: &str) -> bool {
    let prefix = "message sent";
    if content.len() < prefix.len() {
        return false;
    }
    let Some(head) = content.get(..prefix.len()) else {
        return false;
    };
    if !head.eq_ignore_ascii_case(prefix) {
        return false;
    }
    let mut rest = &content[prefix.len()..];
    if let Some(after_p) = rest.strip_prefix('.').or_else(|| rest.strip_prefix('!')) {
        rest = after_p;
    } else if rest.len() >= 4
        && rest
            .get(..4)
            .is_some_and(|h| h.eq_ignore_ascii_case(" to "))
    {
        let after_to = &rest[4..];
        let Some((_, after_target)) = take_non_ws(after_to) else {
            return false;
        };
        rest = after_target;
    }
    rest.chars().all(is_js_whitespace)
}

/// Parses `^Timer: ((?:\d+[hms]\s?)+)` and returns total delay in ms if matched.
fn parse_timer_delay_ms(desc: &str) -> Option<i64> {
    let rest = desc.strip_prefix("Timer: ")?;
    let mut cur = rest;
    let mut total: i64 = 0;
    let mut matched_any = false;
    while !cur.is_empty() {
        let bytes = cur.as_bytes();
        let mut digits = 0usize;
        while digits < bytes.len() && bytes[digits].is_ascii_digit() {
            digits += 1;
        }
        if digits == 0 || digits >= bytes.len() {
            break;
        }
        let unit_ms: i64 = match bytes[digits] {
            b'h' => 3_600_000,
            b'm' => 60_000,
            b's' => 1_000,
            _ => break,
        };
        let n = cur[..digits].parse::<i64>().ok()?;
        total = total.saturating_add(n.saturating_mul(unit_ms));
        matched_any = true;
        cur = &cur[digits + 1..];
        if let Some(first_ch) = cur.chars().next()
            && is_js_whitespace(first_ch)
        {
            cur = &cur[first_ch.len_utf8()..];
        }
    }
    matched_any.then_some(total)
}

/// Matches `^(?:Created At:[^\n]*\n)?Task: ([\w-]+/task-\d+)\s+Status: (\w+)`.
fn parse_checked_task(content: &str) -> Option<(&str, &str)> {
    let mut cur = content;
    if let Some(after_ca) = cur.strip_prefix("Created At:") {
        let nl = after_ca.find('\n')?;
        cur = &after_ca[nl + 1..];
    }
    let after_task = cur.strip_prefix("Task: ")?;
    let id = take_task_id_prefix(after_task)?;
    let after_id = &after_task[id.len()..];
    let after_ws = after_id.trim_start_matches(is_js_whitespace);
    if after_ws.len() == after_id.len() {
        return None;
    }
    let after_status = after_ws.strip_prefix("Status: ")?;
    let bytes = after_status.as_bytes();
    let mut status_len = 0usize;
    while status_len < bytes.len() && is_ascii_word(bytes[status_len]) {
        status_len += 1;
    }
    if status_len == 0 {
        return None;
    }
    Some((id, &after_status[..status_len]))
}

/// Processes a single agy transcript entry, updating `state` and returning an `OmoTaskResult`
/// when a confirmed task/subagent completion notice is observed.
pub fn read_agy_task(
    state: &mut AgyTaskState,
    entry: &Map<String, Value>,
) -> Option<OmoTaskResult> {
    let content = entry.get("content").and_then(Value::as_str).unwrap_or("");
    let at = parse_json_date_ms(entry.get("created_at"));
    let entry_type = entry.get("type").and_then(Value::as_str);
    let entry_status = entry.get("status").and_then(Value::as_str);

    if entry_type == Some("SYSTEM_MESSAGE") && entry_status == Some("DONE") {
        let result = parse_notice(content)?;
        if let Some(ts) = at {
            finish(state, &result.id, result.status, ts);
        }
        let body = result.body?;
        let rec = state.agy_history.get(&result.id);
        let command = result.id.contains("/task-");
        let title = rec.map_or_else(
            || {
                if command {
                    result
                        .id
                        .split('/')
                        .nth(1)
                        .unwrap_or(&result.id)
                        .to_string()
                } else {
                    "Subagent".to_string()
                }
            },
            |r| r.title.clone(),
        );
        let agent = rec.map_or_else(
            || Some(if command { "command" } else { "subagent" }.to_string()),
            |r| Some(r.category.clone()),
        );
        let model = rec.and_then(|r| r.model.clone());
        let duration_ms =
            rec.and_then(|r| at.filter(|&a| a >= r.started_at).map(|a| a - r.started_at));
        let body_utf16_len: usize = body.chars().map(char::len_utf16).sum();
        let cut_body = slice_utf16(&body, RESULT_MAX_UTF16).to_string();
        return Some(OmoTaskResult {
            id: result.id,
            title,
            agent,
            model,
            status: result.status,
            duration_ms,
            turns: None,
            tool_calls: None,
            tokens: None,
            result: cut_body,
            result_cut: (body_utf16_len > RESULT_MAX_UTF16).then_some(true),
        });
    }

    if entry_type == Some("PLANNER_RESPONSE") {
        remember_dispatch(state, entry, at);
        return None;
    }

    if entry_type == Some("USER_INPUT") {
        state.agy_dispatch.clear();
    }

    if entry_type != Some("GENERIC") {
        return None;
    }
    let at = at?;

    let mut rec: Option<TaskRecord> = None;
    if entry_status == Some("RUNNING") {
        let marker = "background task with task id: ";
        let pos = content.find(marker)?;
        let id = take_task_id_prefix(&content[pos + marker.len()..])?.to_string();
        let desc_marker = "Task Description: ";
        let desc = content.find(desc_marker).and_then(|p| {
            let tail = &content[p + desc_marker.len()..];
            let line_end = tail.find('\n').unwrap_or(tail.len());
            label_str(&tail[..line_end])
        });
        let delay = desc.as_deref().and_then(parse_timer_delay_ms);
        let title = desc.unwrap_or_else(|| id.split('/').nth(1).unwrap_or(&id).to_string());
        let category = if delay.is_some() { "timer" } else { "command" }.to_string();
        let due = delay.and_then(|d| (d <= TIMER_LIMIT_MS).then_some(at + d));
        rec = Some(TaskRecord {
            id,
            title,
            category,
            model: None,
            status: TaskStatus::Running,
            started_at: at,
            ended_at: None,
            due,
        });
    } else {
        let step_index = as_safe_integer(entry.get("step_index"));
        let call = step_index.and_then(|idx| state.agy_dispatch.shift_remove(&idx));
        if entry_status != Some("DONE") {
            return None;
        }
        match call {
            Some(Dispatch::Invoke {
                title,
                category,
                model,
            }) => {
                if let Some(id) = parse_created_subagent_id(content) {
                    rec = Some(TaskRecord {
                        id,
                        title,
                        category,
                        model,
                        status: TaskStatus::Running,
                        started_at: at,
                        ended_at: None,
                        due: None,
                    });
                }
            }
            Some(Dispatch::Send { id, at: send_at }) if is_message_sent(content) => {
                if let Some(old) = state.agy_history.get(&id)
                    && old.status != TaskStatus::Running
                    && let Some(call_at) = send_at
                    && old.ended_at.is_none_or(|ended| ended <= call_at)
                {
                    let mut restarted = old.clone();
                    restarted.started_at = call_at;
                    restarted.ended_at = None;
                    restarted.status = TaskStatus::Running;
                    rec = Some(restarted);
                }
            }
            _ => {
                if let Some((id, raw_status)) = parse_checked_task(content)
                    && raw_status != "RUNNING"
                {
                    let upper = raw_status.to_ascii_uppercase();
                    let mapped = match upper.as_str() {
                        "CANCELED" | "CANCELLED" | "KILLED" => TaskResultStatus::Cancelled,
                        "FAILED" | "ERROR" => TaskResultStatus::Failed,
                        _ => TaskResultStatus::Completed,
                    };
                    finish(state, id, mapped, at);
                }
            }
        }
    }

    if let Some(r) = rec {
        let active = ActiveTask {
            at: r.started_at,
            due: r.due,
        };
        let id = r.id.clone();
        state.agy_history.insert(id.clone(), r);
        state.tasks.insert(id, active);
    }
    None
}
