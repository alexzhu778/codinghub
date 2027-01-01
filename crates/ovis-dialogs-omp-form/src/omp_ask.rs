use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ask_questions::{AskedQuestion, asked_questions};
use crate::core_compat::shared::{
    InteractivePrompt, InteractivePromptOption, ParsedPrompt, TextFormat,
};
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end};
use crate::markdown::{MarkdownBlock, omp_drawn, parse_inline, parse_markdown, shown_text};
use crate::omp_form::{
    bind_form_choice_group, bind_legacy_form_choice_group, compact_ws, wrapped_rows_match,
};

/// An open `ask` tool call recorded in an omp session (decoupled from `omo-ask`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OmpAskCall {
    pub id: String,
    #[serde(default = "default_wait_true")]
    pub wait: bool,
    #[serde(default)]
    pub args: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}

fn default_wait_true() -> bool {
    true
}

#[derive(Debug, Clone)]
pub struct OmpCallPromptResult {
    pub prompt: ParsedPrompt,
    pub unverified: bool,
}

#[derive(Debug, Clone)]
pub struct OmpFormPromptResult {
    pub prompt: Option<ParsedPrompt>,
    pub unverified: bool,
}

/// Pure state transition matching `ompAsksAfter`:
/// omp records the call when its dialog opens and its `toolResult` when answered or cancelled.
/// A `user` message starts a new turn, so no call stays open past one.
#[must_use]
pub fn omp_asks_after(open: &[OmpAskCall], entry: &Value) -> Vec<OmpAskCall> {
    let Some(obj) = entry.as_object() else {
        return open.to_vec();
    };
    if obj.get("type").and_then(Value::as_str) != Some("message") {
        return open.to_vec();
    }
    let Some(message) = obj.get("message").and_then(Value::as_object) else {
        return open.to_vec();
    };
    let role = message.get("role").and_then(Value::as_str);

    if role == Some("user") {
        return Vec::new();
    }

    if role == Some("assistant") {
        let mut calls: Vec<OmpAskCall> = Vec::new();
        if let Some(parts) = message.get("content").and_then(Value::as_array) {
            for part in parts {
                let Some(p) = part.as_object() else {
                    continue;
                };
                if p.get("type").and_then(Value::as_str) == Some("toolCall")
                    && p.get("name").and_then(Value::as_str) == Some("ask")
                    && p.get("incomplete").and_then(Value::as_bool) != Some(true)
                    && let Some(id) = p.get("id").and_then(Value::as_str)
                {
                    calls.push(OmpAskCall {
                        id: id.to_string(),
                        wait: true,
                        args: p.get("arguments").cloned().unwrap_or(Value::Null),
                        tool: None,
                    });
                }
            }
        }
        if calls.is_empty() {
            return open.to_vec();
        }
        let ids: HashSet<&str> = calls.iter().map(|c| c.id.as_str()).collect();
        let mut next: Vec<OmpAskCall> = open
            .iter()
            .filter(|c| !ids.contains(c.id.as_str()))
            .cloned()
            .collect();
        next.extend(calls);
        return next;
    }

    if role == Some("toolResult")
        && let Some(tool_call_id) = message.get("toolCallId").and_then(Value::as_str)
    {
        if open.iter().any(|c| c.id == tool_call_id) {
            return open
                .iter()
                .filter(|c| c.id != tool_call_id)
                .cloned()
                .collect();
        }
        return open.to_vec();
    }

    open.to_vec()
}

/// Pure JSONL parser for omp session transcripts (accepts in-memory text, zero I/O).
#[must_use]
pub fn read_omp_asks_jsonl(jsonl: &str) -> Vec<OmpAskCall> {
    let mut open: Vec<OmpAskCall> = Vec::new();
    for line in jsonl.split('\n') {
        let trimmed = js_trim(line);
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<Value>(trimmed) {
            open = omp_asks_after(&open, &entry);
        }
    }
    open
}

#[must_use]
pub fn omp_open_call(open: &[OmpAskCall], session: &str) -> Option<String> {
    if open.len() == 1 && !session.is_empty() {
        serde_json::to_string(&(session, &open[0].id)).ok()
    } else {
        None
    }
}

#[must_use]
pub fn omp_call_prompt(
    parsed: &ParsedPrompt,
    open: &[OmpAskCall],
    session: &str,
) -> OmpCallPromptResult {
    let Some(call) = omp_open_call(open, session) else {
        return OmpCallPromptResult {
            prompt: parsed.clone(),
            unverified: false,
        };
    };
    let asked = asked_questions("ask", &open[0].args).unwrap_or_default();
    let shown: Vec<usize> = if parsed.responder == "omp-submit" {
        Vec::new()
    } else {
        asked
            .iter()
            .enumerate()
            .filter_map(|(index, q)| question_shown(&parsed.prompt, q).then_some(index))
            .collect()
    };
    let drawn_ok = if parsed.responder == "omp-submit" {
        let expected_labels = call_labels(&open[0].args, &asked);
        let actual_labels: Vec<Option<String>> = parsed
            .prompt
            .answers
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|a| a.question.clone())
            .collect();
        let expected_opts: Vec<Option<String>> = expected_labels.into_iter().map(Some).collect();
        expected_opts == actual_labels
    } else {
        !shown.is_empty()
    };
    if !drawn_ok {
        return OmpCallPromptResult {
            prompt: parsed.clone(),
            unverified: false,
        };
    }
    let at = parsed.native_steps.as_ref().map(|ns| ns.index);
    if shown.len() > 1 && at.is_none_or(|idx| !shown.contains(&idx)) {
        return OmpCallPromptResult {
            prompt: parsed.clone(),
            unverified: true,
        };
    }
    let mut out = parsed.clone();
    if shown.len() > 1
        && let Some(idx) = at
    {
        out.prompt.id = format!("{}@{idx}", parsed.prompt.id);
    }
    out.omp_call = Some(call);
    OmpCallPromptResult {
        prompt: out,
        unverified: false,
    }
}

#[must_use]
pub fn omp_form_prompt(
    parsed: &ParsedPrompt,
    open: &[OmpAskCall],
    session: &str,
) -> OmpFormPromptResult {
    let call = omp_open_call(open, session);
    let args = open.first().map(|c| &c.args);
    let Some(call_str) = call else {
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    };
    let Some(args_val) = args.filter(|v| v.is_object()) else {
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    };
    if parsed.omp_form_position_unverified == Some(true) {
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    }

    if let Some(html) = args_val.get("html").and_then(Value::as_str) {
        return match bind_form_choice_group(parsed, html) {
            Some(mut bound) => {
                bound.omp_call = Some(call_str);
                OmpFormPromptResult {
                    prompt: Some(bound),
                    unverified: false,
                }
            }
            None => OmpFormPromptResult {
                prompt: None,
                unverified: true,
            },
        };
    }

    let Some(questions) = asked_questions("ask", args_val) else {
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    };
    let Some(steps) = parsed.native_steps.as_ref() else {
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    };
    let Some(prompt_steps) = parsed.prompt.steps.as_ref() else {
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    };
    if steps.count != questions.len() + 1 {
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    }
    let any_sibling_mismatch = questions.iter().enumerate().any(|(index, each)| {
        index != steps.index
            && !legacy_step_matches(
                args_val,
                each,
                index,
                prompt_steps.get(index).map_or("", |s| s.label.as_str()),
                parsed
                    .omp_form_step_rows
                    .as_ref()
                    .and_then(|r| r.get(index))
                    .map(Vec::as_slice),
            )
    });
    if any_sibling_mismatch {
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    }

    let restored_steps: Vec<_> = prompt_steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            let Some(each) = questions.get(index) else {
                return step.clone();
            };
            let rows: Option<&[String]> = if index == steps.index {
                parsed
                    .omp_form_choices
                    .as_ref()
                    .and_then(|c| c.shown.caption_rows.as_deref())
            } else {
                parsed
                    .omp_form_step_rows
                    .as_ref()
                    .and_then(|r| r.get(index))
                    .map(Vec::as_slice)
            };
            if let Some(r) = rows
                && !r.is_empty()
                && wrapped_rows_match(r, &each.question)
            {
                let mut s = step.clone();
                s.label = each.question.clone();
                s
            } else {
                step.clone()
            }
        })
        .collect();

    if steps.index == questions.len() {
        let mut out = parsed.clone();
        if let Some(answers) = parsed.prompt.answers.as_ref() {
            let restored_answers = answers
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    let each = questions.get(index);
                    let rows = parsed
                        .omp_form_step_rows
                        .as_ref()
                        .and_then(|r| r.get(index))
                        .map(Vec::as_slice);
                    if let (Some(q), Some(r)) = (each, rows)
                        && !r.is_empty()
                        && wrapped_rows_match(r, &q.question)
                    {
                        let mut e = entry.clone();
                        e.question = Some(q.question.clone());
                        e
                    } else {
                        entry.clone()
                    }
                })
                .collect();
            out.prompt.answers = Some(restored_answers);
        }
        out.prompt.steps = Some(restored_steps);
        out.omp_call = Some(call_str);
        return OmpFormPromptResult {
            prompt: Some(out),
            unverified: false,
        };
    }

    let Some(asked) = questions.get(steps.index) else {
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    };

    if parsed.omp_form_choices.is_some() {
        if let Some(mut bound) = bind_legacy_form_choice_group(parsed, asked, steps.index)
            && bound.prompt.id != parsed.prompt.id
        {
            bound.prompt.steps = Some(restored_steps);
            bound.omp_call = Some(call_str);
            return OmpFormPromptResult {
                prompt: Some(bound),
                unverified: false,
            };
        }
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    }

    if !legacy_textarea_matches(args_val, asked, steps.index, parsed) {
        return OmpFormPromptResult {
            prompt: Some(parsed.clone()),
            unverified: true,
        };
    }

    let mut out = parsed.clone();
    out.prompt.steps = Some(restored_steps);
    out.omp_call = Some(call_str);
    OmpFormPromptResult {
        prompt: Some(out),
        unverified: false,
    }
}

fn legacy_textarea_label(args: &Value, index: usize) -> String {
    let raw_id = args
        .get("questions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.get(index))
        .and_then(|v| v.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let id_owned;
    let id = match raw_id {
        Some(s) => s,
        None => {
            id_owned = format!("q{}", index + 1);
            &id_owned
        }
    };
    // id.replace(/[_-]+/gu, " ")
    let mut out = String::with_capacity(id.len());
    let mut in_sep = false;
    for ch in id.chars() {
        if ch == '_' || ch == '-' {
            if !in_sep {
                out.push(' ');
                in_sep = true;
            }
        } else {
            out.push(ch);
            in_sep = false;
        }
    }
    out
}

fn legacy_step_matches(
    args: &Value,
    each: &AskedQuestion,
    index: usize,
    shown_label: &str,
    shown_rows: Option<&[String]>,
) -> bool {
    let fallback;
    let rows: &[String] = match shown_rows {
        Some(r) if !r.is_empty() => r,
        _ => {
            fallback = vec![shown_label.to_string()];
            &fallback
        }
    };
    if wrapped_rows_match(rows, &each.question) {
        return true;
    }
    if !each.options.is_empty() {
        return false;
    }
    let expected_label = flat(&legacy_textarea_label(args, index));
    !expected_label.is_empty() && wrapped_rows_match(rows, &expected_label)
}

fn legacy_textarea_matches(
    args: &Value,
    asked: &AskedQuestion,
    index: usize,
    parsed: &ParsedPrompt,
) -> bool {
    if !asked.options.is_empty() || parsed.custom_steps.is_none() {
        return false;
    }
    let question = flat(&asked.question);
    match &parsed.prompt.body {
        None => flat(&parsed.prompt.question) == question,
        Some(body) => {
            let expected_label = flat(&legacy_textarea_label(args, index));
            !expected_label.is_empty()
                && flat(&parsed.prompt.question) == expected_label
                && flat(body) == question
        }
    }
}

#[must_use]
pub fn omp_step_prompt(parsed: &ParsedPrompt, open: &[OmpAskCall], session: &str) -> ParsedPrompt {
    let Some(form) = parsed.native_steps.as_ref() else {
        return parsed.clone();
    };
    let call = if open.len() == 1 { open.first() } else { None };
    let questions = call.and_then(|c| asked_questions("ask", &c.args));
    let active = questions.as_ref().and_then(|qs| qs.get(form.index));
    let labels = call
        .zip(questions.as_ref())
        .map(|(c, qs)| call_labels(&c.args, qs));
    let matches = labels.as_ref().is_some_and(|ls| {
        ls.len() + 1 == form.count
            && ls.iter().enumerate().all(|(index, lbl)| {
                parsed
                    .prompt
                    .steps
                    .as_ref()
                    .and_then(|ss| ss.get(index))
                    .is_some_and(|s| s.label == *lbl)
            })
    }) && parsed.responder != "omp-submit"
        && active.is_some_and(|a| question_shown(&parsed.prompt, a));

    let identity = if let Some(c) = call
        && matches
        && !session.is_empty()
    {
        serde_json::to_string(&(session, &c.id, &c.args)).ok()
    } else {
        None
    };

    let mut out = parsed.clone();
    out.native_steps = identity.as_ref().map(|id| {
        let mut ns = form.clone();
        ns.identity = id.clone();
        ns
    });
    let has_identity = identity.is_some();
    if let Some(ref mut steps) = out.prompt.steps {
        for step in steps.iter_mut() {
            step.can_navigate = Some(if has_identity {
                step.can_navigate.unwrap_or(false)
            } else {
                false
            });
        }
    }
    out.prompt.can_step_back = if has_identity {
        parsed.prompt.can_step_back
    } else {
        Some(false)
    };
    out.prompt.can_step_next = if has_identity {
        parsed.prompt.can_step_next
    } else {
        Some(false)
    };
    out
}

#[must_use]
pub fn omp_markdown_prompt(parsed: &ParsedPrompt, open: &[OmpAskCall]) -> ParsedPrompt {
    if parsed.responder != "omp-question" || open.len() != 1 {
        return parsed.clone();
    }
    let asked_list = asked_questions("ask", &open[0].args).unwrap_or_default();
    let matches: Vec<&AskedQuestion> = asked_list
        .iter()
        .filter(|asked| question_shown(&parsed.prompt, asked))
        .collect();
    if matches.len() != 1 {
        return parsed.clone();
    }
    let asked = matches[0];
    let options: Vec<InteractivePromptOption> = asked
        .options
        .iter()
        .map(|opt| InteractivePromptOption {
            action: None,
            label: strip_recommended_suffix(&opt.label).to_string(),
            description: opt
                .description
                .as_deref()
                .filter(|d| !is_js_blank(d))
                .map(str::to_string),
            recommended: None,
        })
        .collect();

    let shown: Vec<String> = options
        .iter()
        .map(|opt| {
            let rendered = card_drawn(&opt.label, false).unwrap_or_else(|| opt.label.clone());
            alike(&rendered)
        })
        .collect();
    let unique: HashSet<&str> = shown.iter().map(String::as_str).collect();
    if unique.len() != shown.len() {
        return parsed.clone();
    }

    let mut out = parsed.clone();
    out.prompt.question = asked.question.clone();
    out.prompt.options = options;
    out.prompt.text_format = Some(TextFormat::Markdown);
    out
}

fn call_labels(input: &Value, questions: &[AskedQuestion]) -> Vec<String> {
    let raw_questions = input
        .get("questions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    questions
        .iter()
        .enumerate()
        .map(|(index, question)| {
            if let Some(h) = question.header.as_deref() {
                let t = js_trim(h);
                if !t.is_empty() {
                    return t.to_string();
                }
            }
            if let Some(id) = raw_questions
                .get(index)
                .and_then(|v| v.get("id"))
                .and_then(Value::as_str)
                && !id.is_empty()
            {
                return id.to_string();
            }
            format!("Q{}", index + 1)
        })
        .collect()
}

fn question_shown(prompt: &InteractivePrompt, asked: &AskedQuestion) -> bool {
    if asked.multi != prompt.multi_select || asked.options.len() != prompt.options.len() {
        return false;
    }
    let options_ok = asked.options.iter().enumerate().all(|(index, option)| {
        let Some(shown) = prompt.options.get(index) else {
            return false;
        };
        if option.preview.is_some() {
            return false;
        }
        let desc = option.description.as_deref().filter(|d| !is_js_blank(d));
        let label_drawn = drawn(strip_recommended_suffix(&option.label), false);
        if !shows(&shown.label, label_drawn.as_deref(), false) {
            return false;
        }
        match desc {
            None => shown.description.is_none(),
            Some(d) => {
                let Some(shown_desc) = shown.description.as_deref() else {
                    return false;
                };
                let desc_drawn = drawn(d, false);
                shows(shown_desc, desc_drawn.as_deref(), false)
            }
        }
    });
    if !options_ok {
        return false;
    }
    let q_drawn = drawn(&asked.question, true);
    shows(&prompt.question, q_drawn.as_deref(), false)
}

fn is_default_ignorable_or_cf(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x00AD
            | 0x034F
            | 0x061C
            | 0x115F..=0x1160
            | 0x17B4..=0x17B5
            | 0x180B..=0x180F
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x3164
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xFFA0
            | 0xFFF0..=0xFFF8
            | 0xFFF9..=0xFFFB
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0000..=0xE0FFF
    )
}

fn nfkc_char(ch: char, out: &mut String) {
    let cp = ch as u32;
    match cp {
        0x00A0 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000 => out.push(' '),
        0xFF01..=0xFF5E => {
            if let Some(c) = char::from_u32(cp - 0xFEE0) {
                out.push(c);
            } else {
                out.push(ch);
            }
        }
        0xFB00 => out.push_str("ff"),
        0xFB01 => out.push_str("fi"),
        0xFB02 => out.push_str("fl"),
        0xFB03 => out.push_str("ffi"),
        0xFB04 => out.push_str("ffl"),
        _ => out.push(ch),
    }
}

#[must_use]
pub fn alike(text: &str) -> String {
    let mut norm = String::with_capacity(text.len());
    for ch in text.chars() {
        nfkc_char(ch, &mut norm);
    }
    let filtered: String = norm
        .chars()
        .filter(|&ch| !is_default_ignorable_or_cf(ch))
        .collect();
    flat(&filtered).to_lowercase()
}

fn strip_recommended_suffix(text: &str) -> &str {
    const SUFFIX: &str = " (Recommended)";
    if text.len() >= SUFFIX.len()
        && let Some(tail) = text.get(text.len() - SUFFIX.len()..)
        && tail.eq_ignore_ascii_case(SUFFIX)
    {
        return &text[..text.len() - SUFFIX.len()];
    }
    text
}

fn flat(text: &str) -> String {
    compact_ws(text)
}

#[must_use]
pub fn shows(screen: &str, drawn_text: Option<&str>, cut: bool) -> bool {
    let Some(drawn_str) = drawn_text else {
        return false;
    };
    let shown = flat(screen);
    let asked = flat(drawn_str);
    if shown == asked {
        return true;
    }
    if !cut {
        return false;
    }
    let Some(before_ellipsis) = shown.strip_suffix('…') else {
        return false;
    };
    let start = js_trim_end(before_ellipsis);
    start.len() != shown.len() && asked.len() > start.len() && asked.starts_with(start)
}

#[must_use]
pub fn drawn(markdown: &str, question: bool) -> Option<String> {
    let omp = omp_drawn(markdown, question)?;
    let card = card_drawn(markdown, question)?;
    if flat(&omp) == flat(&card) {
        Some(omp)
    } else {
        None
    }
}

#[must_use]
pub fn card_drawn(markdown: &str, question: bool) -> Option<String> {
    if question {
        let blocks = parse_markdown(markdown, 0);
        let mut rendered = Vec::with_capacity(blocks.len());
        for block in &blocks {
            rendered.push(card_block(block)?);
        }
        Some(rendered.join("\n"))
    } else {
        shown_text(&parse_inline(markdown, false, 0), false)
    }
}

fn card_block(block: &MarkdownBlock) -> Option<String> {
    match block {
        MarkdownBlock::Paragraph { lines } => {
            let mut out = Vec::with_capacity(lines.len());
            for line in lines {
                out.push(shown_text(line, true)?);
            }
            Some(out.join("\n"))
        }
        MarkdownBlock::Heading { level, content } => {
            let text = shown_text(content, true)?;
            if *level > 2 {
                Some(format!("{} {text}", "#".repeat(*level)))
            } else {
                Some(text)
            }
        }
        MarkdownBlock::Code { language, value } => {
            let first_word = language.split(is_js_whitespace).next().unwrap_or("");
            if first_word == "mermaid"
                || first_word == "math"
                || first_word.eq_ignore_ascii_case("svg")
            {
                None
            } else {
                Some(value.clone())
            }
        }
        MarkdownBlock::List {
            ordered,
            start,
            items,
        } => {
            let base = start.unwrap_or(1);
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                if item.checked.is_some() {
                    return None;
                }
                let content = shown_text(&item.content, true)?;
                let mut nested = Vec::with_capacity(item.blocks.len());
                for b in &item.blocks {
                    nested.push(card_block(b)?);
                }
                let prefix = if *ordered {
                    format!("{}. ", item.number.unwrap_or(base + index))
                } else {
                    "- ".to_string()
                };
                out.push(format!("{prefix}{content}\n{}", nested.join("\n")));
            }
            Some(out.join("\n"))
        }
        MarkdownBlock::Math(_)
        | MarkdownBlock::Blockquote { .. }
        | MarkdownBlock::Table
        | MarkdownBlock::Hr => None,
    }
}
