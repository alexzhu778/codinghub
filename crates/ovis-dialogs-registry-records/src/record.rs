use std::collections::HashSet;

use indexmap::IndexMap;
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::core_compat::shared::{
    CARD_BODY_MAX, ParsedPrompt, RecordRequest, clean_line, is_divider, plain_lines, sha256_hex_12,
    slice_utf16,
};
use crate::js_blank::{is_js_whitespace, js_trim};

pub use crate::core_compat::shared::RecordRequest as PendingRecordRequest;

/// Describes the screen layout of an agent's approval dialog for matching a recorded shell command.
#[derive(Debug, Clone, Default)]
pub struct DialogShape<'a> {
    pub dialog: Option<&'a Regex>,
    pub wrap_mark: Option<&'a Regex>,
    pub lead: Option<&'a Regex>,
    pub before: Option<&'a Regex>,
    pub after: Option<&'a Regex>,
    pub cut: Option<&'a Regex>,
}

/// Trait representing an agent's session record parser + dialog shape.
pub trait AgentRecord<Source: ?Sized = str> {
    fn pending(&self, source: &Source) -> Option<RecordRequest>;
    fn shape(&self) -> DialogShape<'_>;
}

/// Inclusive row span `[start, end]` where a command is drawn on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpan {
    pub start: usize,
    pub end: usize,
}

fn is_edge_char(c: char) -> bool {
    is_js_whitespace(c) || ('\u{2500}'..='\u{257f}').contains(&c)
}

/// Box drawing and JS whitespace at a row's ends: the borders, rules and indents a screen draws around a command's rows.
pub fn drawn_row(row: &str) -> &str {
    row.trim_matches(is_edge_char)
}

/// Where a command's text could go on after one of its rows, read from `from`: the row's characters in order, a tab
/// drawn as one or more of the spaces before the next character. Each (command, row) position is tried once.
fn row_ends(command: &[char], from: usize, row: &[char]) -> Vec<usize> {
    let mut ends: Vec<usize> = Vec::new();
    let mut ends_set: HashSet<usize> = HashSet::new();
    let mut seen: HashSet<(usize, usize)> = HashSet::new();
    let mut stack: Vec<(usize, usize)> = vec![(from, 0)];

    while let Some((position, at)) = stack.pop() {
        if !seen.insert((position, at)) {
            continue;
        }
        if at == row.len() {
            if ends_set.insert(position) {
                ends.push(position);
            }
            continue;
        }
        if command.get(position) == Some(&row[at]) {
            stack.push((position + 1, at + 1));
        } else if command.get(position) == Some(&'\t') {
            let mut next = at;
            while next < row.len() && row[next] == ' ' {
                stack.push((position + 1, next + 1));
                next += 1;
            }
        }
    }
    ends
}

/// Where the text goes on after a row break: right there (a word cut in two), or past the whitespace it broke at.
fn break_ends(command: &[char], at: usize) -> Vec<usize> {
    let mut end = at;
    while end < command.len() && is_js_whitespace(command[end]) {
        end += 1;
    }
    if end == at { vec![at] } else { vec![at, end] }
}

/// The rows that draw the whole command, after `first` (the row the dialog starts with).
pub fn command_rows<F>(
    command: &str,
    rows: &[String],
    mut bounded: F,
    first: usize,
    lead: Option<&Regex>,
) -> Option<CommandSpan>
where
    F: FnMut(usize, usize) -> bool,
{
    let wanted = js_trim(command);
    if wanted.is_empty() {
        return None;
    }
    let wanted_chars: Vec<char> = wanted.chars().collect();
    for start in first..rows.len() {
        let opening = drawn_row(&rows[start]);
        let led_owned: String;
        let led: &str = match lead {
            None => opening,
            Some(re) => {
                led_owned = re.replace(opening, "").into_owned();
                if led_owned == opening {
                    continue;
                }
                &led_owned
            }
        };
        if led.is_empty() {
            continue;
        }
        let mut positions: Vec<usize> = vec![0];
        let mut at = start;
        while at < rows.len() && !positions.is_empty() {
            let row_str = if at == start {
                led
            } else {
                drawn_row(&rows[at])
            };
            let row_chars: Vec<char> = row_str.chars().collect();
            let mut ends_set: HashSet<usize> = HashSet::new();
            let mut ends: Vec<usize> = Vec::new();
            for &from in &positions {
                for end_pos in row_ends(&wanted_chars, from, &row_chars) {
                    if ends_set.insert(end_pos) {
                        ends.push(end_pos);
                    }
                }
            }
            if !row_str.is_empty() && ends_set.contains(&wanted_chars.len()) && bounded(start, at) {
                return Some(CommandSpan { start, end: at });
            }
            let mut next_set: HashSet<usize> = HashSet::new();
            let mut next_positions: Vec<usize> = Vec::new();
            for &end_pos in &ends {
                for next_pos in break_ends(&wanted_chars, end_pos) {
                    if next_set.insert(next_pos) {
                        next_positions.push(next_pos);
                    }
                }
            }
            positions = next_positions;
            at += 1;
        }
    }
    None
}

fn screen_dialog_rows(screen: &str, dialog: &Regex) -> Option<Vec<String>> {
    let lines: Vec<String> = plain_lines(screen, false)
        .into_iter()
        .map(|l| clean_line(&l))
        .collect();
    let start = lines.iter().rposition(|line| dialog.is_match(line))?;
    Some(lines[start..].to_vec())
}

/// The rows of the screen's last approval dialog, from its last `dialog` line to the screen's end,
/// or the card's own body when the agent draws no such line.
fn dialog_rows(card: &ParsedPrompt, screen: &str, shape: &DialogShape<'_>) -> Option<Vec<String>> {
    match shape.dialog {
        None => Some(
            card.prompt
                .body
                .as_deref()
                .unwrap_or("")
                .split('\n')
                .map(ToString::to_string)
                .collect(),
        ),
        Some(re) => screen_dialog_rows(screen, re),
    }
}

/// The generic keys card's body reaching back to the dialog's start line when the dialog is taller
/// than those rows.
fn keys_body(card: &ParsedPrompt, rows: &[String]) -> Option<Vec<String>> {
    if card.responder != "fallback-keys" {
        return None;
    }
    let body_str = card.prompt.body.as_deref()?;
    let shown: Vec<String> = rows
        .iter()
        .filter(|row| !row.is_empty() && !is_divider(row))
        .cloned()
        .collect();
    let asked = shown.iter().rposition(|row| row == &card.prompt.question);
    let dialog: Vec<String> = match asked {
        None => shown,
        Some(idx) => {
            let mut out = Vec::with_capacity(shown.len().saturating_sub(1));
            out.extend_from_slice(&shown[..idx]);
            out.extend_from_slice(&shown[idx + 1..]);
            out
        }
    };
    let body: Vec<String> = body_str.split('\n').map(ToString::to_string).collect();
    if dialog.len() > body.len()
        && body
            .iter()
            .enumerate()
            .all(|(i, row)| &dialog[dialog.len() - body.len() + i] == row)
    {
        Some(dialog)
    } else {
        None
    }
}

#[derive(Serialize)]
struct RecordIdHash<'a> {
    card: &'a str,
    record: &'a str,
    command: &'a str,
}

/// Replaces the screen-drawn rows of a command with the exact recorded command and updates the card's id.
pub fn with_record(
    card: &ParsedPrompt,
    request: Option<&RecordRequest>,
    screen: &str,
    record: &DialogShape<'_>,
) -> ParsedPrompt {
    let Some(req) = request else {
        return card.clone();
    };
    let Some(rows) = dialog_rows(card, screen, record) else {
        return card.clone();
    };
    let unmarked: Vec<String> = rows
        .iter()
        .map(|row| match record.wrap_mark {
            Some(re) => re.replace(row, "").into_owned(),
            None => row.clone(),
        })
        .collect();

    let own = |row: Option<&String>, also: Option<&Regex>| -> bool {
        let Some(r) = row else {
            return true;
        };
        let d = drawn_row(r);
        d.is_empty()
            || record.dialog.is_some_and(|re| re.is_match(r))
            || also.is_some_and(|re| re.is_match(d))
    };
    let opening = |start: usize| -> bool {
        record.dialog.is_some() || start <= usize::from(record.before.is_some())
    };
    let first = usize::from(record.dialog.is_some());
    let Some(drawn) = command_rows(
        &req.command,
        &unmarked,
        |start, end| {
            let prev = if start > 0 {
                unmarked.get(start - 1)
            } else {
                None
            };
            let next = unmarked.get(end + 1);
            opening(start) && own(prev, record.before) && own(next, record.after)
        },
        first,
        record.lead,
    ) else {
        return card.clone();
    };

    let body: Vec<String> = keys_body(card, &rows).unwrap_or_else(|| {
        card.prompt
            .body
            .as_deref()
            .unwrap_or("")
            .split('\n')
            .map(ToString::to_string)
            .collect()
    });
    let shown = &rows[drawn.start..=drawn.end];
    if body.len() < shown.len() {
        return card.clone();
    }
    let mut at_opt: Option<usize> = None;
    let mut at = body.len() - shown.len();
    loop {
        if body[at..at + shown.len()] == *shown {
            at_opt = Some(at);
            break;
        }
        if at == 0 {
            break;
        }
        at -= 1;
    }
    let Some(at) = at_opt else {
        return card.clone();
    };

    let hash_payload = RecordIdHash {
        card: &card.prompt.id,
        record: &req.id,
        command: &req.command,
    };
    let id = match serde_json::to_string(&hash_payload) {
        Ok(json) => sha256_hex_12(&json),
        Err(_) => return card.clone(),
    };

    let mut words_vec: Vec<&str> = Vec::with_capacity(body.len() - shown.len() + 1);
    for row in &body[..at] {
        words_vec.push(row.as_str());
    }
    words_vec.push(req.command.as_str());
    for row in &body[at + shown.len()..] {
        words_vec.push(row.as_str());
    }
    let words = words_vec.join("\n");

    let mut out = card.clone();
    out.prompt.id = id;
    out.prompt.body = Some(slice_utf16(&words, CARD_BODY_MAX));
    out.record = Some(req.clone());
    out
}

/// Whether the screen's last approval dialog says it left part of its command out (`cut`).
pub fn command_cut(screen: &str, record: &DialogShape<'_>) -> bool {
    let (Some(cut_re), Some(dialog_re)) = (record.cut, record.dialog) else {
        return false;
    };
    let Some(rows) = screen_dialog_rows(screen, dialog_re) else {
        return false;
    };
    rows.get(1..)
        .is_some_and(|rest| rest.iter().any(|line| cut_re.is_match(line)))
}

/// Returns `Some(&Map)` when `value` is a JSON object, `None` otherwise.
pub fn json_object(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

/// A record's JSON lines that parse to objects: a first line read from its middle, or a last one half written, does not.
pub fn json_lines(text: &str) -> Vec<Map<String, Value>> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(line) {
            out.push(map);
        }
    }
    out
}

/// Tracks open requests in order; yields the single pending request only when exactly one is open.
#[derive(Debug, Default, Clone)]
pub struct OpenRequests {
    open: IndexMap<String, Option<RecordRequest>>,
}

impl OpenRequests {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(&mut self, id: impl Into<String>, command: Option<String>) {
        let id = id.into();
        self.open.shift_remove(&id);
        let req = command.map(|cmd| RecordRequest {
            id: id.clone(),
            command: cmd,
        });
        self.open.insert(id, req);
    }

    pub fn close(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            self.open.shift_remove(id);
        }
    }

    pub fn clear(&mut self) {
        self.open.clear();
    }

    pub fn only(&self) -> Option<RecordRequest> {
        if self.open.len() == 1 {
            self.open.values().next().and_then(Clone::clone)
        } else {
            None
        }
    }
}

/// The shell call a pi-shaped session file holds open (`{"type":"message","message":{...}}` lines).
pub fn pending_tool_call(text: &str, tools: &HashSet<&str>) -> Option<RecordRequest> {
    let mut calls = OpenRequests::new();
    for entry in json_lines(text) {
        let Some(message) = entry.get("message").and_then(json_object) else {
            continue;
        };
        let role = message.get("role").and_then(Value::as_str);
        if role == Some("toolResult") {
            calls.close(message.get("toolCallId").and_then(Value::as_str));
        }
        if role == Some("user") {
            calls.clear();
        }
        if role != Some("assistant") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for item in content {
            let Some(part) = json_object(item) else {
                continue;
            };
            if part.get("type").and_then(Value::as_str) != Some("toolCall") {
                continue;
            }
            let Some(id) = part.get("id").and_then(Value::as_str) else {
                continue;
            };
            let name_ok = part
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| tools.contains(n));
            let command = part
                .get("arguments")
                .and_then(json_object)
                .and_then(|args| args.get("command"))
                .and_then(Value::as_str);
            calls.open(
                id,
                if name_ok {
                    command.map(ToString::to_string)
                } else {
                    None
                },
            );
        }
    }
    calls.only()
}
