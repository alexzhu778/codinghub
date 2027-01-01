//! Port of `ovis/server/codex-queue.ts` (self-contained, with no `omo` dependency or branch).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end, js_trim_start};
use crate::protocol::{
    CardText, CardTextVar, InteractivePrompt, InteractivePromptOption, PromptKind, PromptOwnText,
    QueuedState,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedQuestion {
    pub key: String,
    pub title: String,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueFront {
    pub question: String,
    pub options: Vec<String>,
}

/// Strips ANSI CSI escape sequences (`\x1b\[[0-?]*[ -/]*[@-~]`).
#[must_use]
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut last_copied = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            let mut j = i + 2;
            while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
                j += 1;
            }
            while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
                out.push_str(&input[last_copied..i]);
                i = j + 1;
                last_copied = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[last_copied..]);
    out
}

/// Strips ANSI sequences, trims JS whitespace, and strips leading/trailing box-drawing `│`.
#[must_use]
pub fn clean_line(raw_line: &str) -> String {
    let stripped = strip_ansi(raw_line);
    let mut line = js_trim(&stripped);
    if let Some(rest) = line.strip_prefix('│') {
        line = js_trim_start(rest);
    }
    if let Some(rest) = line.strip_suffix('│') {
        line = js_trim_end(rest);
    }
    js_trim(line).to_string()
}

/// Collapses runs of JS whitespace into a single ASCII space and trims both ends.
#[must_use]
pub fn normalize_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_ws = false;
    for ch in value.chars() {
        if is_js_whitespace(ch) {
            if !in_ws && !out.is_empty() {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn comparable(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out
}

/// Compares a displayed prompt/option string against a full question/option string,
/// allowing ellipsis truncation (`…`) when at least 24 comparable UTF-16 units match.
#[must_use]
pub fn same_text(shown: &str, asked: &str) -> bool {
    let a = comparable(shown);
    let b = comparable(asked);
    a == b
        || (js_trim_end(shown).ends_with('…')
            && a.encode_utf16().count() >= 24
            && b.starts_with(&a))
}

/// Matches `^(?:•\s*)?Queued follow-up inputs$`.
fn is_codex_queue_header(line: &str) -> bool {
    let rest = if let Some(after_bullet) = line.strip_prefix('•') {
        js_trim_start(after_bullet)
    } else {
        line
    };
    rest == "Queued follow-up inputs"
}

/// Matches `/(?:enter|return).*submit.*(?:ctrl\s*\+\s*\]|skip)/i`.
fn is_codex_async_ask_hint(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let start = match (lower.find("enter"), lower.find("return")) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return false,
    };
    let after_key = &lower[start..];
    let key_len = if after_key.starts_with("enter") { 5 } else { 6 };
    let after_enter = &after_key[key_len..];
    let Some(submit_pos) = after_enter.find("submit") else {
        return false;
    };
    let after_submit = &after_enter[submit_pos + 6..];
    if after_submit.contains("skip") {
        return true;
    }
    // Check `ctrl\s*\+\s*\]`
    let mut search = after_submit;
    while let Some(pos) = search.find("ctrl") {
        let rest = js_trim_start(&search[pos + 4..]);
        if let Some(after_plus) = rest.strip_prefix('+') {
            let after_ws = js_trim_start(after_plus);
            if after_ws.starts_with(']') {
                return true;
            }
        }
        search = &search[pos + 4..];
    }
    false
}

/// Matches `/^\?\s*(\d+)\s+questions?\b/`.
fn parse_queue_count_line(line: &str) -> Option<usize> {
    let after_q = line.strip_prefix('?')?;
    let after_ws = js_trim_start(after_q);
    let bytes = after_ws.as_bytes();
    let mut digits = 0usize;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits == 0 {
        return None;
    }
    let count = after_ws[..digits].parse::<usize>().ok()?;
    let after_num = &after_ws[digits..];
    let after_gap = js_trim_start(after_num);
    if after_gap.len() == after_num.len() {
        return None;
    }
    let after_word = after_gap
        .strip_prefix("questions")
        .or_else(|| after_gap.strip_prefix("question"))?;
    if let Some(&next) = after_word.as_bytes().first()
        && (next.is_ascii_alphanumeric() || next == b'_')
    {
        return None;
    }
    Some(count)
}

/// Matches `/\bto answer$/i`.
fn ends_with_to_answer(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let Some(before) = lower.strip_suffix("to answer") else {
        return false;
    };
    match before.as_bytes().last() {
        None => true,
        Some(&b) => !(b.is_ascii_alphanumeric() || b == b'_'),
    }
}

/// Matches `/^[›»]\s(?!\d+\.)/`.
fn is_main_prompt_line(line: &str) -> bool {
    let rest = if let Some(r) = line.strip_prefix('›') {
        r
    } else if let Some(r) = line.strip_prefix('»') {
        r
    } else {
        return false;
    };
    let mut chars = rest.chars();
    let Some(ws) = chars.next() else {
        return false;
    };
    if !is_js_whitespace(ws) {
        return false;
    }
    let after_ws = chars.as_str();
    let bytes = after_ws.as_bytes();
    let mut digits = 0usize;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    !(digits > 0 && bytes.get(digits) == Some(&b'.'))
}

/// Counts collapsed queued questions shown on a Codex terminal screen.
#[must_use]
pub fn queued_question_count(screen: &str) -> usize {
    let plain = strip_ansi(screen);
    let lines: Vec<String> = plain
        .split('\n')
        .map(|l| clean_line(l.strip_suffix('\r').unwrap_or(l)))
        .filter(|l| !l.is_empty())
        .collect();

    let Some(header) = lines.iter().rposition(|line| is_codex_queue_header(line)) else {
        return 0;
    };
    if lines.len() - header > 16 {
        return 0;
    }

    let blocked = lines[header..].iter().any(|line| {
        let arrow_blocked = line
            .strip_prefix('↳')
            .and_then(|r| r.chars().next())
            .is_some_and(is_js_whitespace);
        let msg_blocked = line
            .to_ascii_lowercase()
            .contains("messages to be submitted");
        arrow_blocked || msg_blocked || is_codex_async_ask_hint(line)
    });
    if blocked {
        return 0;
    }

    let max_idx = (header + 7).min(lines.len().saturating_sub(1));
    let mut found: Option<(usize, usize)> = None;
    for (idx, line) in lines.iter().enumerate().take(max_idx + 1).skip(header + 1) {
        if let Some(count) = parse_queue_count_line(line) {
            found = Some((idx, count));
            break;
        }
    }
    let Some((at, count)) = found else {
        return 0;
    };
    let next1 = lines.get(at + 1).map_or("", String::as_str);
    let next2 = lines.get(at + 2).map_or("", String::as_str);
    if !ends_with_to_answer(next1) || !is_main_prompt_line(next2) {
        return 0;
    }
    count
}

#[derive(Serialize)]
struct HashableOption<'a> {
    label: &'a str,
    description: Option<&'a str>,
}

#[derive(Serialize)]
struct HashablePrompt<'a> {
    agent: &'a str,
    kind: &'a str,
    title: &'a str,
    question: &'a str,
    body: Option<&'a str>,
    options: Vec<HashableOption<'a>>,
    multi_select: bool,
    custom_option_index: usize,
    queued: &'a str,
}

fn sha256_hex_12(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(12);
    for b in &digest[..6] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Builds the public `InteractivePrompt` for a collapsed Codex question queue if one is visible
/// and backed by matching unanswered rollout questions.
#[must_use]
pub fn codex_queued_prompt(
    screen: &str,
    unanswered: &[QueuedQuestion],
    front: Option<&QueueFront>,
) -> Option<InteractivePrompt> {
    let count = queued_question_count(screen);
    if count == 0 {
        return None;
    }
    let waiting = if count >= unanswered.len() {
        unanswered
    } else {
        &unanswered[unanswered.len() - count..]
    };

    let matched_front = front.and_then(|f| {
        unanswered.iter().rev().find(|q| {
            same_text(&f.question, &q.title)
                && q.options.len() == f.options.len()
                && q.options
                    .iter()
                    .zip(&f.options)
                    .all(|(opt, front_opt)| same_text(front_opt, opt))
        })
    });
    let first = matched_front.or_else(|| waiting.first())?;
    if waiting.len() != count || is_js_blank(&first.title) {
        return None;
    }

    let (title, title_card) = if count > 1 {
        let mut vars = IndexMap::new();
        vars.insert("n".to_string(), CardTextVar::Num(1));
        vars.insert("total".to_string(), CardTextVar::Num(count as i64));
        (
            format!("Question 1 of {count}"),
            CardText {
                key: "Question {n} of {total}".to_string(),
                vars: Some(vars),
            },
        )
    } else {
        (
            "Question".to_string(),
            CardText {
                key: "Question".to_string(),
                vars: None,
            },
        )
    };

    let question = normalize_text(&first.title);
    let options: Vec<InteractivePromptOption> = first
        .options
        .iter()
        .map(|label| InteractivePromptOption {
            action: None,
            label: label.clone(),
            description: None,
            recommended: None,
        })
        .collect();
    let custom_option_index = first.options.len();

    let hash_payload = HashablePrompt {
        agent: "codex",
        kind: "question",
        title: &title,
        question: &question,
        body: None,
        options: options
            .iter()
            .map(|o| HashableOption {
                label: &o.label,
                description: None,
            })
            .collect(),
        multi_select: false,
        custom_option_index,
        queued: "collapsed",
    };
    let serialized = serde_json::to_string(&hash_payload).unwrap_or_default();
    let id = sha256_hex_12(serialized.as_bytes());

    Some(InteractivePrompt {
        id,
        agent: "codex".to_string(),
        kind: PromptKind::Question,
        title,
        question,
        body: None,
        options,
        multi_select: false,
        text_format: None,
        optional: None,
        checks_with_text: None,
        drafts_saved: None,
        custom_option_index: Some(custom_option_index),
        queued: Some(QueuedState::Collapsed),
        steps: None,
        answers: None,
        can_step_back: None,
        can_step_next: None,
        default_option_index: None,
        default_option_indices: None,
        default_custom_text: None,
        fallback: None,
        plan_file: None,
        own_text: Some(PromptOwnText {
            title: Some(title_card),
            ..PromptOwnText::default()
        }),
        screen_words: None,
        option_preview: None,
    })
}
