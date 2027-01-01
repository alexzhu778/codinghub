use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::ask_questions::AskedQuestion;
use crate::core_compat::shared::{
    AnswerStep, CardTextVar, CardWords, DialogReader, DialogReaderOptions, HashedOverrides,
    InteractivePromptAnswer, ListMode, NativeSteps, OmpFormChoiceWindow, OmpFormChoices,
    OmpFormOther, OwnText, ParsedPrompt, PromptDraft, PromptDraftOption, PromptDraftStep,
    PromptInternal, PromptKind, RereadMode, cached_regex, dialog_reader, find_last_index,
    finish_prompt, grapheme_width, graphemes_with_indices, key, key_steps, key_steps_str,
    navigation_keys, own, own_vars, strip_ansi,
};
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end};
use crate::omp_form_html::{form_choice_groups, starts_with_other_word};

const TAIL_ROWS: usize = 8;
const OTHER_PLACEHOLDER: &str = "type your own";

fn top_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^(?:╭─|\+-) Ask(?: · (\d+) of (\d+) answered)?(?: \(\d+s\))? (?:─+╮|-+\+)$",
    )
}

fn bottom_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:╰─+╯|\+-+\+)$")
}

fn row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^[│|] (.*) [│|]$")
}

fn cursor_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, "^[❯>\u{f054}] (.*)$")
}

fn option_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        "^(?:[❯>\u{f054}] | {2})(◉|○|\u{f192}|\u{f10c}|\\(o\\)|\\( \\)|☑|☐|\u{f14a}|\u{f096}|\\[x\\]|\\[ \\]) (.*)$",
    )
}

fn submit_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        "^(?:([❯>\u{f054}]) | {2})Submit(?: {2}(\\d+ to fix))?$",
    )
}

fn note_editor_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^ +Note for .* · enter save\b")
}

fn error_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^ {4}(Required|Select at least one|Enter a number|Must be at (?:least|most) .+|Needs at least .+|At most .+|Enter an email address|Enter a full URL|Must match .+)$",
    )
}

fn value_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^ {2}[│|](?: (.*))?$")
}

fn dropdown_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^‹ (.*) › {2}(\d+|—)/(\d+)(?: \*)?$")
}

fn overlay_edge_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^( +)(?:[╭╰]|\+)[─\-↑↓]+(?:[╮╯]|\+)$")
}

fn overlay_item_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, "^[│|] (?:([❯>\u{f054}]) | {2})(.*?)( ✓)? *[│|]$")
}

fn is_checked_marker(m: &str) -> bool {
    matches!(m, "◉" | "\u{f192}" | "(o)" | "☑" | "\u{f14a}" | "[x]")
}

fn is_box_marker(m: &str) -> bool {
    matches!(m, "☑" | "☐" | "\u{f14a}" | "\u{f096}" | "[x]" | "[ ]")
}

fn is_continuation(row: &str) -> bool {
    let bytes = row.as_bytes();
    let mut spaces = 0usize;
    while spaces < bytes.len() && bytes[spaces] == b' ' {
        spaces += 1;
    }
    if spaces < 4 {
        return false;
    }
    row[spaces..]
        .chars()
        .next()
        .is_some_and(|ch| !is_js_whitespace(ch))
}

fn parse_fold_head(row: &str) -> Option<(char, &str)> {
    let mut chars = row.chars();
    let mark = chars.next()?;
    if !matches!(mark, '✓' | '○' | '!') {
        return None;
    }
    if chars.next() != Some(' ') {
        return None;
    }
    let rest = chars.as_str();
    let first = rest.chars().next()?;
    if is_js_whitespace(first) {
        return None;
    }
    Some((mark, rest))
}

/// Strip trailing `  ✎ \S.*$` (JS whitespace).
fn strip_note_mark(s: &str) -> &str {
    const NEEDLE: &str = "  ✎ ";
    let mut search_from = 0;
    while let Some(rel) = s[search_from..].find(NEEDLE) {
        let pos = search_from + rel;
        let after = &s[pos + NEEDLE.len()..];
        if after.chars().next().is_some_and(|ch| !is_js_whitespace(ch)) {
            return &s[..pos];
        }
        search_from = pos + 1;
    }
    s
}

/// Parse `LABEL_SUFFIX_RE = /^(.*?)(?: \*)?(?: {2}(\S+–\S+|[≥≤] \S+))?$/u`.
fn split_label_suffix(label: &str) -> (&str, Option<&str>) {
    let mut base = label;
    let mut bounds: Option<&str> = None;

    if let Some(pos) = base.rfind("  ") {
        let tail = &base[pos + 2..];
        let is_bounds =
            if let Some(after) = tail.strip_prefix("≥ ").or_else(|| tail.strip_prefix("≤ ")) {
                !after.is_empty() && !after.chars().any(is_js_whitespace)
            } else if let Some((left, right)) = tail.split_once('–') {
                !left.is_empty()
                    && !right.is_empty()
                    && !left.chars().any(is_js_whitespace)
                    && !right.chars().any(is_js_whitespace)
            } else {
                false
            };
        if is_bounds {
            bounds = Some(tail);
            base = &base[..pos];
        }
    }

    if let Some(stripped) = base.strip_suffix(" *") {
        base = stripped;
    }

    (base, bounds)
}

struct FormBox {
    rows: Vec<String>,
    total: Option<usize>,
    scrolled: bool,
}

#[derive(Debug, Clone, Copy)]
struct Block {
    start: usize,
    end: usize,
}

struct Folded {
    block: usize,
    label: String,
    rows: Vec<String>,
    answered: bool,
    answer: Option<String>,
}

struct ChoiceOption {
    label: String,
    rows: Vec<String>,
    checked: bool,
}

fn form_box(screen: &str) -> Option<FormBox> {
    let stripped = strip_ansi(screen);
    let mut lines: Vec<&str> = stripped
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    while lines.last().is_some_and(|l| is_js_blank(l)) {
        lines.pop();
    }
    let top_regex = top_re()?;
    let bottom_regex = bottom_re()?;
    let row_regex = row_re()?;

    let top = find_last_index(&lines, |line, _| top_regex.is_match(js_trim(line)))?;
    let bottom = lines
        .iter()
        .enumerate()
        .skip(top + 1)
        .find(|(_, line)| bottom_regex.is_match(js_trim(line)))
        .map(|(idx, _)| idx)?;

    let tail_non_blank = lines[bottom + 1..]
        .iter()
        .filter(|line| !is_js_blank(line))
        .count();
    if tail_non_blank > TAIL_ROWS {
        return None;
    }

    let mut raw: Vec<&str> = Vec::with_capacity(bottom.saturating_sub(top + 1));
    for line in &lines[top + 1..bottom] {
        let caps = row_regex.captures(js_trim(line))?;
        let inner = caps.get(1)?.as_str();
        raw.push(inner);
    }
    if raw.is_empty() {
        return None;
    }
    let scrolled = raw.iter().all(|row| row.ends_with(['█', '│', '|']));
    let top_caps = top_regex.captures(js_trim(lines[top]))?;
    let total = top_caps
        .get(2)
        .and_then(|m| m.as_str().parse::<usize>().ok());

    let rows = raw
        .into_iter()
        .map(|row| {
            let sliced = if scrolled {
                let last_len = row.chars().next_back().map_or(0, char::len_utf8);
                &row[..row.len() - last_len]
            } else {
                row
            };
            js_trim_end(sliced).to_string()
        })
        .collect();

    Some(FormBox {
        rows,
        total,
        scrolled,
    })
}

#[must_use]
pub fn omp_form_on_screen(screen: &str) -> bool {
    form_box(screen).is_some()
}

fn blocks_of(rows: &[String]) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut start: Option<usize> = None;
    for index in 0..=rows.len() {
        let blank = index == rows.len() || is_js_blank(&rows[index]);
        if blank {
            if let Some(s) = start.take() {
                blocks.push(Block {
                    start: s,
                    end: index,
                });
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    blocks
}

fn joined(rows: &[String]) -> String {
    rows.iter()
        .map(|row| js_trim(row))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn folded_field(rows: &[String], block: usize) -> Option<Folded> {
    let first = rows.first()?;
    let (mark, head_text) = parse_fold_head(first)?;
    let rest = &rows[1..];
    let error_rows = usize::from(mark == '!');
    if rest.len() < 1 + error_rows {
        return None;
    }
    let summary_at = rest.len() - 1 - error_rows;
    let summary = strip_note_mark(&rest[summary_at]);
    let mut label_rows: Vec<String> = Vec::with_capacity(1 + summary_at);
    let trimmed_head = js_trim(head_text);
    if !trimmed_head.is_empty() {
        label_rows.push(trimmed_head.to_string());
    }
    for row in &rest[..summary_at] {
        let t = js_trim(row);
        if !t.is_empty() {
            label_rows.push(t.to_string());
        }
    }
    let label = label_rows.join(" ");
    let chosen = if summary.starts_with("   ") {
        js_trim(summary)
            .split("   ")
            .filter_map(|pill| pill.strip_prefix("✓ "))
            .collect::<Vec<_>>()
            .join(", ")
    } else if mark == '✓' {
        js_trim(summary).to_string()
    } else {
        String::new()
    };
    let answer = if !chosen.is_empty() {
        Some(chosen)
    } else if mark == '✓' {
        Some("…".to_string())
    } else {
        None
    };
    Some(Folded {
        block,
        label,
        rows: label_rows,
        answered: mark == '✓',
        answer,
    })
}

fn typed_steps(text: &str, multiline: bool) -> Vec<AnswerStep> {
    let lines = if multiline {
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        // text.replace(/\s*[\r\n]+\s*/gu, " ")
        let mut out = String::with_capacity(text.len());
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if is_js_whitespace(chars[i]) {
                let start = i;
                let mut has_newline = false;
                while i < chars.len() && is_js_whitespace(chars[i]) {
                    if chars[i] == '\r' || chars[i] == '\n' {
                        has_newline = true;
                    }
                    i += 1;
                }
                if has_newline {
                    out.push(' ');
                } else {
                    for &c in &chars[start..i] {
                        out.push(c);
                    }
                }
            } else {
                out.push(chars[i]);
                i += 1;
            }
        }
        out
    };

    let clean: String = lines
        .chars()
        .filter(|&ch| {
            let cp = ch as u32;
            !((cp <= 0x09) || (0x0B..=0x1F).contains(&cp) || (0x7F..=0x9F).contains(&cp))
        })
        .collect();

    let mut steps = key_steps_str(&["ctrl+k", "ctrl+u"]);
    steps.push(AnswerStep::text(format!("\x1b[200~{clean}\x1b[201~")));
    steps.extend(key_steps_str(&[key::ENTER]));
    steps
}

fn toggle_keys(checked: &[bool], desired: &HashSet<usize>, from: usize) -> (Vec<String>, usize) {
    let mut keys = Vec::new();
    let mut cursor = from;
    for (index, &ticked) in checked.iter().enumerate() {
        if desired.contains(&index) == ticked {
            continue;
        }
        keys.extend(navigation_keys(index as isize - cursor as isize));
        keys.push(key::SPACE.to_string());
        cursor = index;
    }
    (keys, cursor)
}

struct Field {
    question: CardWords,
    draft: PromptDraft,
    internal: PromptInternal,
}

fn choice_field(
    rows: &[String],
    at: usize,
    block: Block,
    context: Option<&str>,
    scrolled: bool,
) -> Option<Field> {
    let opt_re = option_re()?;
    let err_re = error_re()?;
    let belongs = |index: usize| -> bool {
        opt_re.is_match(&rows[index])
            || (is_continuation(&rows[index]) && !err_re.is_match(&rows[index]))
    };

    let mut first = at;
    while first > block.start && belongs(first - 1) {
        first -= 1;
    }
    while first < rows.len() && !opt_re.is_match(&rows[first]) {
        first += 1;
    }
    if first >= rows.len() {
        return None;
    }
    let mut last = at;
    while last + 1 < block.end && belongs(last + 1) {
        last += 1;
    }

    let mut options: Vec<ChoiceOption> = Vec::new();
    let mut markers: Vec<String> = Vec::new();
    let mut cursor: usize = 0;

    for (index, row) in rows.iter().enumerate().take(last + 1).skip(first) {
        if let Some(caps) = opt_re.captures(row) {
            let marker = caps.get(1)?.as_str();
            let text = caps.get(2)?.as_str();
            markers.push(marker.to_string());
            options.push(ChoiceOption {
                label: text.to_string(),
                rows: vec![text.to_string()],
                checked: is_checked_marker(marker),
            });
        } else {
            let trimmed = js_trim(row);
            if let Some(prev) = options.last_mut() {
                prev.label.push(' ');
                prev.label.push_str(trimmed);
                prev.rows.push(trimmed.to_string());
            } else {
                return None;
            }
        }
        if index == at {
            cursor = options.len().saturating_sub(1);
        }
    }

    let first_marker = markers.first()?;
    let multi = is_box_marker(first_marker);
    if markers.iter().any(|m| is_box_marker(m) != multi) {
        return None;
    }

    for option in &mut options {
        option.label = strip_note_mark(&option.label).to_string();
        if let Some(last_row) = option.rows.last_mut() {
            *last_row = strip_note_mark(last_row).to_string();
        }
    }

    let top = scrolled && block.start == 0 && rows[..first].iter().all(|row| is_continuation(row));
    let bottom_edge = scrolled && last + 1 == rows.len();
    if multi && (top || bottom_edge) {
        return None;
    }

    let last_is_other = options.last()?.label.starts_with("Other: ");
    let bottom = bottom_edge && !last_is_other;
    let is_other_row = (options.len() > 2 || top) && !bottom && last_is_other;

    let (choices, other) = if is_other_row {
        let last_opt = options.pop()?;
        let other_val = last_opt.label.strip_prefix("Other: ").unwrap_or("");
        let text = if !other_val.starts_with(' ')
            && (other_val != OTHER_PLACEHOLDER || last_opt.checked)
        {
            other_val.to_string()
        } else {
            String::new()
        };
        let other_struct = OmpFormOther {
            label: last_opt.label,
            rows: Some(last_opt.rows),
            text,
            ticked: last_opt.checked,
        };
        (options, Some(other_struct))
    } else {
        (options, None)
    };

    let caption_rows: Vec<String> = if top {
        Vec::new()
    } else {
        rows[block.start..first]
            .iter()
            .map(|row| js_trim(row))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    let caption = if top {
        String::new()
    } else {
        joined(&rows[block.start..first])
    };

    let shown = OmpFormChoices {
        labels: choices.iter().map(|o| o.label.clone()).collect(),
        rows: Some(choices.iter().map(|o| o.rows.clone()).collect()),
        checked: choices.iter().map(|o| o.checked).collect(),
        multi,
        cursor,
        other,
        caption,
        caption_rows: Some(caption_rows),
    };

    let error = rows
        .get(last + 1)
        .and_then(|r| err_re.captures(r))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str());

    let mut body_parts = Vec::new();
    if let Some(ctx) = context
        && !ctx.is_empty()
    {
        body_parts.push(ctx);
    }
    if let Some(err) = error
        && !err.is_empty()
    {
        body_parts.push(err);
    }
    let body = if body_parts.is_empty() {
        None
    } else {
        Some(body_parts.join("\n\n"))
    };

    let mut field = choice_card(&shown, body, top || bottom);
    field.internal.omp_form_choices = Some(OmpFormChoiceWindow { shown, top, bottom });
    Some(field)
}

fn choice_card(group: &OmpFormChoices, body: Option<String>, cut: bool) -> Field {
    let other_index = group.other.as_ref().map(|_| group.labels.len());
    let question: CardWords = if !group.caption.is_empty() {
        CardWords::Plain(group.caption.clone())
    } else if group.labels.len() == 1 {
        CardWords::Plain(group.labels[0].clone())
    } else {
        CardWords::Owned(own("Choose an option"))
    };

    let draft_question = if cut {
        let q_var = match &question {
            CardWords::Plain(s) => CardTextVar::Str(s.clone()),
            CardWords::Owned(ct) => CardTextVar::Text(ct.clone()),
        };
        CardWords::Owned(own_vars(
            "{question}. More options are listed in the terminal.",
            vec![("question", q_var)],
        ))
    } else {
        question.clone()
    };

    let checked_indices: Vec<usize> = group
        .checked
        .iter()
        .enumerate()
        .filter_map(|(idx, &ticked)| ticked.then_some(idx))
        .collect();

    let default_option_index = if group.multi {
        None
    } else {
        group.checked.iter().position(|&ticked| ticked)
    };
    let default_option_index_explicit_null = !group.multi && default_option_index.is_none();

    let default_option_indices = if group.multi {
        Some(checked_indices.clone())
    } else {
        None
    };

    let default_custom_text = group
        .other
        .as_ref()
        .filter(|o| !o.text.is_empty())
        .map(|o| o.text.clone());

    let checks_with_text = if group.multi && other_index.is_some() {
        Some(true)
    } else {
        None
    };

    let mut menu_labels = group.labels.clone();
    if other_index.is_some() {
        menu_labels.push("Other".to_string());
    }

    let custom_steps = other_index.map(|other_idx| {
        let checked_clone = group.checked.clone();
        let cursor = group.cursor;
        Arc::new(
            move |text: &str, picked: Option<&[usize]>| -> Vec<AnswerStep> {
                let (mut keys, from) = match picked {
                    None => (Vec::new(), cursor),
                    Some(p) => {
                        let desired: HashSet<usize> = p.iter().copied().collect();
                        toggle_keys(&checked_clone, &desired, cursor)
                    }
                };
                keys.extend(navigation_keys(other_idx as isize - from as isize));
                let mut steps = key_steps(&keys);
                steps.extend(typed_steps(text, false));
                steps
            },
        ) as crate::core_compat::shared::CustomStepsFn
    });

    let multi_steps = if group.multi {
        let checked_clone = group.checked.clone();
        let cursor = group.cursor;
        let other_ticked = group.other.as_ref().is_some_and(|o| o.ticked);
        Some(Arc::new(move |picked: &[usize]| -> Vec<AnswerStep> {
            let desired: HashSet<usize> = picked.iter().copied().collect();
            let (mut keys, from) = toggle_keys(&checked_clone, &desired, cursor);
            if let Some(other_idx) = other_index
                && other_ticked
            {
                keys.extend(navigation_keys(other_idx as isize - from as isize));
                keys.push("ctrl+k".to_string());
                keys.push("ctrl+u".to_string());
            }
            keys.push(key::ENTER.to_string());
            key_steps(&keys)
        }) as crate::core_compat::shared::MultiStepsFn)
    } else {
        None
    };

    let draft = PromptDraft {
        kind: PromptKind::Question,
        title: CardWords::Owned(own(if group.multi {
            "Multiple choice"
        } else {
            "Question"
        })),
        question: draft_question,
        body: body.map(CardWords::Plain),
        options: group
            .labels
            .iter()
            .map(|label| PromptDraftOption::new(label.clone(), None))
            .collect(),
        multi_select: group.multi,
        custom_option_index: other_index,
        default_option_index,
        default_option_index_explicit_null,
        default_option_indices,
        default_custom_text,
        checks_with_text,
        hash_checks_with_text_after_defaults: true,
        ..Default::default()
    };

    let internal = PromptInternal {
        menu_labels,
        selected_index: group.cursor as isize,
        checked_option_indices: checked_indices,
        custom_menu_index: other_index,
        custom_steps,
        multi_steps,
        ..Default::default()
    };

    Field {
        question,
        draft,
        internal,
    }
}

pub(crate) fn compact_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_ws = false;
    for ch in text.chars() {
        if is_js_whitespace(ch) {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    js_trim(&out).to_string()
}

fn bare_ws(text: &str) -> String {
    text.chars().filter(|&ch| !is_js_whitespace(ch)).collect()
}

/// Whether wrapped terminal rows match `expected`: spaces inside a row still count, while a wrap break
/// may come from either a dropped space or a mid-word split of a token wider than the pane.
#[must_use]
pub fn wrapped_rows_match(rows: &[String], expected: &str) -> bool {
    let target = compact_ws(expected);
    let mut positions: HashSet<usize> = HashSet::new();
    positions.insert(0);

    for (index, raw) in rows.iter().enumerate() {
        let row = compact_ws(raw);
        if row.is_empty() {
            continue;
        }
        let mut next: HashSet<usize> = HashSet::new();
        for &start in &positions {
            if let Some(tail) = target.get(start..) {
                if tail.starts_with(&row) {
                    next.insert(start + row.len());
                }
                if index > 0
                    && let Some(after_space) = tail.strip_prefix(' ')
                    && after_space.starts_with(&row)
                {
                    next.insert(start + 1 + row.len());
                }
            }
        }
        if next.is_empty() {
            return false;
        }
        positions = next;
    }

    positions.contains(&target.len())
}

fn merge_own_text_without_question_labels(
    parsed_own: Option<&OwnText>,
    whole_own: Option<&OwnText>,
) -> Option<OwnText> {
    let mut merged = parsed_own.cloned().unwrap_or_default();
    merged.question = None;
    merged.labels = None;
    if let Some(w) = whole_own {
        if w.title.is_some() {
            merged.title = w.title.clone();
        }
        if w.question.is_some() {
            merged.question = w.question.clone();
        }
        if w.body.is_some() {
            merged.body = w.body.clone();
        }
        if w.labels.is_some() {
            merged.labels = w.labels.clone();
        }
        if w.descriptions.is_some() {
            merged.descriptions = w.descriptions.clone();
        }
        if w.steps.is_some() {
            merged.steps = w.steps.clone();
        }
    }
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

/// Match a complete displayed choice group to the legacy `questions` shape omp 19 converts to a form.
#[must_use]
pub fn bind_legacy_form_choice_group(
    parsed: &ParsedPrompt,
    asked: &AskedQuestion,
    question_index: usize,
) -> Option<ParsedPrompt> {
    let Some(window) = &parsed.omp_form_choices else {
        return Some(parsed.clone());
    };
    if window.shown.labels.is_empty() {
        return Some(parsed.clone());
    }
    if window.top || window.bottom {
        return None;
    }
    let shown = &window.shown;
    let display: Vec<String> = asked
        .options
        .iter()
        .map(|opt| match &opt.description {
            None => opt.label.clone(),
            Some(desc) => format!("{} — {desc}", opt.label),
        })
        .collect();
    let adds_other = asked.options.len() > 1
        && !asked
            .options
            .iter()
            .any(|opt| starts_with_other_word(&opt.label));
    if adds_other && shown.other.is_none() {
        return None;
    }
    let fixed_other = if !adds_other {
        shown.other.as_ref()
    } else {
        None
    };

    let mut shown_rows: Vec<Vec<String>> = shown
        .labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            shown
                .rows
                .as_ref()
                .and_then(|r| r.get(index))
                .cloned()
                .unwrap_or_else(|| vec![label.clone()])
        })
        .collect();
    if let Some(fo) = fixed_other {
        shown_rows.push(fo.rows.clone().unwrap_or_else(|| vec![fo.label.clone()]));
    }

    let mut shown_checks = shown.checked.clone();
    if let Some(fo) = fixed_other {
        shown_checks.push(fo.ticked);
    }

    let caption_rows: Vec<String> = match &shown.caption_rows {
        Some(cr) if !cr.is_empty() => cr.clone(),
        _ => vec![parsed.prompt.question.clone()],
    };

    let unique_bare: HashSet<String> = display.iter().map(|d| bare_ws(d)).collect();
    if unique_bare.len() != display.len()
        || asked.multi != shown.multi
        || !wrapped_rows_match(&caption_rows, &asked.question)
        || shown_rows.len() != display.len()
        || shown_rows
            .iter()
            .enumerate()
            .any(|(index, rows)| !wrapped_rows_match(rows, &display[index]))
    {
        return None;
    }

    let rebuilt = OmpFormChoices {
        labels: asked.options.iter().map(|o| o.label.clone()).collect(),
        rows: None,
        checked: shown_checks,
        multi: asked.multi,
        cursor: shown.cursor,
        other: if fixed_other.is_some() {
            None
        } else {
            shown.other.clone()
        },
        caption: asked.question.clone(),
        caption_rows: None,
    };

    let mut field = choice_card(&rebuilt, None, false);
    field.internal.responder = "omp-form".to_string();
    let whole = finish_prompt(
        "omp",
        field.draft,
        field.internal,
        HashedOverrides::default(),
    );

    let restored_options = whole
        .prompt
        .options
        .iter()
        .enumerate()
        .map(|(index, opt)| {
            let mut o = opt.clone();
            o.description = asked.options.get(index).and_then(|a| a.description.clone());
            o
        })
        .collect();

    let own_text = merge_own_text_without_question_labels(
        parsed.prompt.own_text.as_ref(),
        whole.prompt.own_text.as_ref(),
    );

    let mut out = parsed.clone();
    if !asked.multi {
        out.omp_form_radio_group = Some(question_index);
    }
    out.prompt.id = format!("{}@{}", parsed.prompt.id, whole.prompt.id);
    out.prompt.question = whole.prompt.question;
    out.prompt.options = restored_options;
    out.prompt.custom_option_index = whole.prompt.custom_option_index;
    out.prompt.default_option_index = whole.prompt.default_option_index;
    out.prompt.default_option_indices = whole.prompt.default_option_indices;
    out.prompt.default_custom_text = whole.prompt.default_custom_text;
    out.prompt.checks_with_text = whole.prompt.checks_with_text;
    out.prompt.own_text = own_text;
    out.menu_labels = whole.menu_labels;
    out.selected_index = whole.selected_index;
    out.checked_option_indices = whole.checked_option_indices;
    out.custom_menu_index = whole.custom_menu_index;
    out.custom_steps = whole.custom_steps;
    out.multi_steps = whole.multi_steps;
    Some(out)
}

/// Match the displayed group to its `ask` call's HTML.
#[must_use]
pub fn bind_form_choice_group(parsed: &ParsedPrompt, html: &str) -> Option<ParsedPrompt> {
    let Some(window) = &parsed.omp_form_choices else {
        return Some(parsed.clone());
    };
    if window.shown.labels.is_empty() {
        return Some(parsed.clone());
    }
    let shown = &window.shown;
    let top = window.top;
    let bottom = window.bottom;
    let ends = !bottom || shown.other.is_some();
    let mut clipped_label = false;

    let html_groups = form_choice_groups(html);
    struct Found<'a> {
        group: &'a crate::omp_form_html::FormChoiceGroup,
        index: usize,
        offset: usize,
        fixed_other: Option<&'a OmpFormOther>,
    }
    let mut found: Vec<Found<'_>> = Vec::new();

    for (index, group) in html_groups.iter().enumerate() {
        if group.multi != shown.multi {
            continue;
        }
        if ends && group.other && shown.other.is_none() {
            continue;
        }
        let fixed_other = if !group.other {
            shown.other.as_ref()
        } else {
            None
        };
        let mut wanted: Vec<String> = shown.labels.iter().map(|l| bare_ws(l)).collect();
        if let Some(fo) = fixed_other {
            wanted.push(bare_ws(&fo.label));
        }
        let labels: Vec<String> = group.labels.iter().map(|l| bare_ws(l)).collect();
        let last = wanted.last().map_or("", String::as_str);

        let mut offset = 0usize;
        while offset + wanted.len() <= labels.len() && (top || offset == 0) {
            if ends && offset + wanted.len() != labels.len() {
                offset += 1;
                continue;
            }
            let prefix_matches = wanted[..wanted.len().saturating_sub(1)]
                .iter()
                .enumerate()
                .all(|(i, label)| labels[offset + i] == *label);
            if !prefix_matches {
                offset += 1;
                continue;
            }
            let full = &labels[offset + wanted.len() - 1];
            if full == last && !group.disabled {
                found.push(Found {
                    group,
                    index,
                    offset,
                    fixed_other,
                });
            }
            if !ends && full != last && full.starts_with(last) {
                clipped_label = true;
            }
            offset += 1;
        }
    }

    if clipped_label {
        return None;
    }
    if found.len() != 1 {
        return Some(parsed.clone());
    }

    let matched = &found[0];
    let group = matched.group;
    let index = matched.index;
    let offset = matched.offset;
    let fixed_other = matched.fixed_other;

    let mut bound = parsed.clone();
    if !group.multi {
        bound.omp_form_radio_group = Some(index);
    }
    if ((!top && !bottom) || group.multi) && fixed_other.is_none() {
        return Some(bound);
    }

    let mut shown_checks = shown.checked.clone();
    if let Some(fo) = fixed_other {
        shown_checks.push(fo.ticked);
    }
    let labels = if group.multi {
        let mut l = shown.labels.clone();
        if let Some(fo) = fixed_other {
            l.push(fo.label.clone());
        }
        l
    } else {
        group.labels.clone()
    };

    let checked = if group.multi {
        shown_checks
    } else {
        (0..labels.len())
            .map(|i| {
                i.checked_sub(offset)
                    .and_then(|rel| shown_checks.get(rel).copied())
                    .unwrap_or(false)
            })
            .collect()
    };

    let cursor = if group.multi {
        shown.cursor
    } else if group.other && shown.cursor == shown.labels.len() {
        labels.len()
    } else {
        offset + shown.cursor
    };

    let other = if group.other {
        Some(shown.other.clone().unwrap_or(OmpFormOther {
            label: String::new(),
            rows: None,
            text: String::new(),
            ticked: false,
        }))
    } else {
        None
    };

    let rebuilt = OmpFormChoices {
        labels,
        rows: None,
        checked,
        multi: group.multi,
        cursor,
        other,
        caption: shown.caption.clone(),
        caption_rows: None,
    };

    let mut field = choice_card(&rebuilt, None, false);
    field.internal.responder = "omp-form".to_string();
    let whole = finish_prompt(
        "omp",
        field.draft,
        field.internal,
        HashedOverrides::default(),
    );

    let own_text = merge_own_text_without_question_labels(
        parsed.prompt.own_text.as_ref(),
        whole.prompt.own_text.as_ref(),
    );

    bound.prompt.id = format!("{}@{}", parsed.prompt.id, whole.prompt.id);
    bound.prompt.question = whole.prompt.question;
    bound.prompt.options = whole.prompt.options;
    bound.prompt.custom_option_index = whole.prompt.custom_option_index;
    bound.prompt.default_option_index = whole.prompt.default_option_index;
    bound.prompt.default_option_indices = whole.prompt.default_option_indices;
    bound.prompt.default_custom_text = whole.prompt.default_custom_text;
    bound.prompt.checks_with_text = whole.prompt.checks_with_text;
    bound.prompt.own_text = own_text;
    bound.menu_labels = whole.menu_labels;
    bound.selected_index = whole.selected_index;
    bound.checked_option_indices = whole.checked_option_indices;
    bound.custom_menu_index = whole.custom_menu_index;
    bound.custom_steps = whole.custom_steps;
    bound.multi_steps = whole.multi_steps;
    Some(bound)
}

/// The characters of `row` from display column `start`, `width` columns long.
fn columns(row: &str, start: usize, width: usize) -> String {
    let mut column = 0usize;
    let mut cell = String::new();
    for (_, segment) in graphemes_with_indices(row) {
        if column >= start + width {
            break;
        }
        if column >= start {
            cell.push_str(segment);
        }
        column += grapheme_width(segment);
    }
    cell
}

#[allow(clippy::too_many_arguments)]
fn dropdown_field(
    rows: &[String],
    at: usize,
    block: Block,
    context: Option<&str>,
    label: &str,
    value_label: &str,
    value_pos: &str,
    value_total: &str,
    value_row: usize,
) -> Option<Field> {
    let question: CardWords = if !label.is_empty() {
        CardWords::Plain(label.to_string())
    } else {
        let j = joined(&rows[block.start..at]);
        if !j.is_empty() {
            CardWords::Plain(j)
        } else {
            CardWords::Owned(own("Choose an option"))
        }
    };
    let body = context
        .filter(|c| !c.is_empty())
        .map(|c| CardWords::Plain(c.to_string()));
    let edge_re = overlay_edge_re()?;
    let edges: Vec<usize> = (block.start..block.end)
        .filter(|&index| edge_re.is_match(&rows[index]))
        .collect();

    if edges.is_empty() {
        let draft = PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Owned(own("Question")),
            question: question.clone(),
            body,
            options: vec![
                PromptDraftOption::new(
                    value_label.to_string(),
                    Some(CardWords::Plain(format!("{value_pos}/{value_total}"))),
                ),
                PromptDraftOption::new(CardWords::Owned(own("Show all choices")), None),
            ],
            multi_select: false,
            custom_option_index: None,
            default_option_index: Some(0),
            ..Default::default()
        };
        let internal = PromptInternal {
            menu_labels: vec![value_label.to_string(), "Show all choices".to_string()],
            selected_index: 0,
            option_steps: Some(vec![
                key_steps_str(&[key::ENTER]),
                key_steps_str(&[key::SPACE]),
            ]),
            ..Default::default()
        };
        return Some(Field {
            question,
            draft,
            internal,
        });
    }

    if edges.len() != 2 || (edges[0] < value_row) != (edges[1] < value_row) {
        return None;
    }
    let top = edges[0];
    let bottom = edges[1];
    let top_caps = edge_re.captures(&rows[top])?;
    let left = top_caps.get(1)?.as_str().len();
    let width = js_trim(&rows[top]).chars().count();

    let item_re = overlay_item_re()?;
    struct DropOpt {
        label: String,
        highlight: bool,
        current: bool,
    }
    let mut options: Vec<DropOpt> = Vec::new();
    for row in rows.iter().take(bottom).skip(top + 1) {
        let cell = columns(row, left, width);
        let caps = item_re.captures(&cell)?;
        let raw_label = caps.get(2)?.as_str();
        let clean_label = js_trim(strip_note_mark(raw_label)).to_string();
        options.push(DropOpt {
            label: clean_label,
            highlight: caps.get(1).is_some(),
            current: caps.get(3).is_some(),
        });
    }

    let highlight_count = options.iter().filter(|o| o.highlight).count();
    let highlight = options.iter().position(|o| o.highlight)?;
    if highlight_count != 1 {
        return None;
    }
    let current = options.iter().position(|o| o.current);

    let draft = PromptDraft {
        kind: PromptKind::Question,
        title: CardWords::Owned(own("Question")),
        question: question.clone(),
        body,
        options: options
            .iter()
            .map(|o| PromptDraftOption::new(o.label.clone(), None))
            .collect(),
        multi_select: false,
        custom_option_index: None,
        default_option_index: current,
        default_option_index_explicit_null: current.is_none(),
        ..Default::default()
    };
    let internal = PromptInternal {
        menu_labels: options.into_iter().map(|o| o.label).collect(),
        selected_index: highlight as isize,
        ..Default::default()
    };
    Some(Field {
        question,
        draft,
        internal,
    })
}

fn text_field(
    rows: &[String],
    at: usize,
    block: Block,
    context: Option<&str>,
    label: &str,
    allow_multiline_draft: bool,
) -> Option<Field> {
    let val_re = value_re()?;
    let err_re = error_re()?;
    let mut end = at + 1;
    while end < block.end && val_re.is_match(&rows[end]) {
        end += 1;
    }
    let mut lines: Vec<&str> = rows[at + 1..end]
        .iter()
        .map(|row| {
            val_re
                .captures(row)
                .and_then(|c| c.get(1))
                .map_or("", |m| m.as_str())
        })
        .collect();
    while lines.len() > 1 && lines.last() == Some(&"") {
        lines.pop();
    }
    let multiline = end.saturating_sub(at + 1) > 1;
    let value = if lines.first().is_some_and(|l| l.starts_with(' ')) {
        String::new()
    } else {
        lines.join("\n")
    };
    if value.contains('\n') && !allow_multiline_draft {
        return None;
    }

    let (name, bounds) = split_label_suffix(label);
    let name_trimmed = js_trim(name);
    let caption = joined(&rows[block.start..at]);
    let question: CardWords = if !name_trimmed.is_empty() {
        CardWords::Plain(name_trimmed.to_string())
    } else if !caption.is_empty() {
        CardWords::Plain(caption.clone())
    } else {
        CardWords::Owned(own("Type your answer"))
    };

    let error = rows
        .get(end)
        .and_then(|r| err_re.captures(r))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str());

    let mut body_parts: Vec<&str> = Vec::new();
    if let Some(ctx) = context
        && !ctx.is_empty()
    {
        body_parts.push(ctx);
    }
    if !name_trimmed.is_empty() && !caption.is_empty() {
        body_parts.push(&caption);
    }
    if let Some(b) = bounds
        && !b.is_empty()
    {
        body_parts.push(b);
    }
    if let Some(err) = error
        && !err.is_empty()
    {
        body_parts.push(err);
    }
    let body = if body_parts.is_empty() {
        None
    } else {
        Some(CardWords::Plain(body_parts.join("\n\n")))
    };

    let draft = PromptDraft {
        kind: PromptKind::Question,
        title: CardWords::Owned(own("Question")),
        question: question.clone(),
        body,
        options: vec![PromptDraftOption::new(
            CardWords::Owned(own("Type your answer")),
            None,
        )],
        multi_select: false,
        custom_option_index: Some(0),
        default_custom_text: if value.is_empty() { None } else { Some(value) },
        ..Default::default()
    };

    let internal = PromptInternal {
        menu_labels: vec!["Type your answer".to_string()],
        selected_index: 0,
        custom_menu_index: Some(0),
        custom_steps: Some(Arc::new(move |text: &str, _| typed_steps(text, multiline))),
        ..Default::default()
    };

    Some(Field {
        question,
        draft,
        internal,
    })
}

#[must_use]
pub fn parse_omp_form(screen: &str, allow_multiline_draft: bool) -> Option<ParsedPrompt> {
    let form = form_box(screen)?;
    let rows = &form.rows;
    let cur_re = cursor_row_re()?;
    let note_re = note_editor_re()?;
    let sub_re = submit_re()?;
    let opt_re = option_re()?;
    let dd_re = dropdown_re()?;
    let val_re = value_re()?;

    let cursors: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| cur_re.is_match(row).then_some(index))
        .collect();
    if cursors.len() != 1 || rows.iter().any(|row| note_re.is_match(row)) {
        return None;
    }
    let at = cursors[0];
    let blocks = blocks_of(rows);
    let focused_block = blocks
        .iter()
        .position(|block| block.start <= at && at < block.end)?;
    let block = blocks[focused_block];

    let mut folded: Vec<Folded> = Vec::new();
    let mut submit_block: Option<usize> = None;
    let mut context_blocks: HashSet<usize> = HashSet::new();

    for (index, each) in blocks.iter().enumerate() {
        if index == focused_block {
            continue;
        }
        if let Some(fold) = folded_field(&rows[each.start..each.end], index) {
            folded.push(fold);
        } else if each.end - each.start == 1 && sub_re.is_match(&rows[each.start]) {
            submit_block = Some(index);
        } else {
            context_blocks.insert(index);
        }
    }

    let mut before: Vec<String> = Vec::new();
    let mut idx = focused_block;
    while idx > 0 {
        idx -= 1;
        if !context_blocks.contains(&idx) {
            break;
        }
        before.push(joined(&rows[blocks[idx].start..blocks[idx].end]));
    }
    before.reverse();
    let intro_str = before.join("\n\n");
    let intro = if intro_str.is_empty() {
        None
    } else {
        Some(intro_str.as_str())
    };

    let cursor_text = cur_re.captures(&rows[at])?.get(1)?.as_str();
    let submit_caps = sub_re.captures(&rows[at]);
    let on_submit = submit_caps.is_some() && block.end - block.start == 1;
    let mut field: Option<Field> = None;
    let mut dropdown_open = false;

    if on_submit {
        submit_block = Some(focused_block);
    } else if opt_re.is_match(&rows[at]) {
        field = choice_field(rows, at, block, intro, form.scrolled);
    } else {
        let bare = dd_re.captures(cursor_text);
        let value_row_caps = rows.get(at + 1).and_then(|r| val_re.captures(r));
        let labelled = if let Some(ref vc) = value_row_caps
            && at + 1 < block.end
        {
            dd_re.captures(vc.get(1).map_or("", |m| m.as_str()))
        } else {
            None
        };

        if let Some(b) = bare {
            field = dropdown_field(
                rows,
                at,
                block,
                intro,
                "",
                b.get(1)?.as_str(),
                b.get(2)?.as_str(),
                b.get(3)?.as_str(),
                at,
            );
            dropdown_open = field
                .as_ref()
                .is_some_and(|f| f.internal.option_steps.is_none());
        } else if let Some(l) = labelled {
            let clean_label = cursor_text.strip_suffix(" *").unwrap_or(cursor_text);
            field = dropdown_field(
                rows,
                at,
                block,
                intro,
                clean_label,
                l.get(1)?.as_str(),
                l.get(2)?.as_str(),
                l.get(3)?.as_str(),
                at + 1,
            );
            dropdown_open = field
                .as_ref()
                .is_some_and(|f| f.internal.option_steps.is_none());
        } else if value_row_caps.is_some() && at + 1 < block.end {
            field = text_field(rows, at, block, intro, cursor_text, allow_multiline_draft);
        }
    }

    if !on_submit && field.is_none() {
        return None;
    }

    let mut labels: Vec<(CardWords, bool)> = Vec::new();
    let mut step_rows: Vec<Vec<String>> = Vec::new();
    let mut current: usize = 0;

    for index in 0..blocks.len() {
        if let Some(fold) = folded.iter().find(|entry| entry.block == index) {
            labels.push((CardWords::Plain(fold.label.clone()), fold.answered));
            step_rows.push(fold.rows.clone());
        } else if index == focused_block
            && let Some(ref f) = field
        {
            current = labels.len();
            labels.push((f.question.clone(), false));
            step_rows.push(
                f.internal
                    .omp_form_choices
                    .as_ref()
                    .and_then(|c| c.shown.caption_rows.clone())
                    .unwrap_or_default(),
            );
        }
    }
    let fields_count = labels.len();
    if on_submit {
        current = fields_count;
    }

    let submit_last = submit_block.is_some_and(|sb| {
        folded.iter().all(|entry| entry.block < sb) && (on_submit || focused_block < sb)
    });
    let navigable = submit_last
        && !dropdown_open
        && match form.total {
            Some(total) => fields_count == total,
            None => !form.scrolled && fields_count == 1,
        };

    let steps: Option<Vec<PromptDraftStep>> = if navigable {
        let mut all = labels;
        all.push((CardWords::Owned(own("Submit")), false));
        Some(
            all.into_iter()
                .enumerate()
                .map(|(index, (label, answered))| PromptDraftStep {
                    label,
                    answered,
                    current: index == current,
                    can_navigate: Some(index != current),
                })
                .collect(),
        )
    } else {
        None
    };

    let native_steps = if navigable {
        Some(NativeSteps {
            identity: format!(r#"["omp-form",{fields_count}]"#),
            index: current,
            count: fields_count + 1,
            next: key::TAB.to_string(),
            previous: key::BACKTAB.to_string(),
        })
    } else {
        None
    };

    let hashed = HashedOverrides {
        steps: Some(None),
        can_step_back: Some(None),
        can_step_next: Some(None),
        call: if navigable {
            Some(current.to_string())
        } else {
            None
        },
        ..Default::default()
    };

    if on_submit {
        let answers: Vec<InteractivePromptAnswer> = folded
            .iter()
            .map(|entry| InteractivePromptAnswer {
                question: Some(entry.label.clone()),
                answer: entry.answer.clone(),
                note: None,
            })
            .collect();
        let body = submit_caps
            .and_then(|c| c.get(2))
            .map(|m| CardWords::Plain(m.as_str().to_string()));
        let draft = PromptDraft {
            kind: PromptKind::Menu,
            title: CardWords::Owned(own("Review answers")),
            question: CardWords::Owned(own("Submit these answers?")),
            body,
            answers: if answers.is_empty() {
                None
            } else {
                Some(answers)
            },
            options: vec![PromptDraftOption::new(
                CardWords::Owned(own("Submit")),
                None,
            )],
            multi_select: false,
            custom_option_index: None,
            steps,
            can_step_back: if navigable { Some(current > 0) } else { None },
            can_step_next: if navigable {
                Some(current < fields_count)
            } else {
                None
            },
            hash_answers_before_options: true,
            ..Default::default()
        };
        let internal = PromptInternal {
            native_steps,
            omp_form_step_rows: if navigable { Some(step_rows) } else { None },
            responder: "omp-form".to_string(),
            menu_labels: vec!["Submit".to_string()],
            selected_index: 0,
            option_steps: Some(vec![key_steps_str(&[key::ENTER])]),
            ..Default::default()
        };
        return Some(finish_prompt("omp", draft, internal, hashed));
    }

    let mut f = field?;
    let position_unverified =
        form.total.is_some() && !navigable && f.internal.omp_form_choices.is_none();
    if navigable {
        f.draft.steps = steps;
        f.draft.can_step_back = Some(current > 0);
        f.draft.can_step_next = Some(current < fields_count);
        f.internal.native_steps = native_steps;
        f.internal.omp_form_step_rows = Some(step_rows);
    }
    f.internal.responder = "omp-form".to_string();
    if position_unverified {
        f.internal.omp_form_position_unverified = Some(true);
    }
    Some(finish_prompt("omp", f.draft, f.internal, hashed))
}

/// A pasted textarea can prove it still holds the keys even when its draft is too tall to offer a new card.
#[must_use]
pub fn omp_form_textarea_focus(screen: &str) -> Option<ParsedPrompt> {
    let field = parse_omp_form(screen, true)?;
    if field
        .prompt
        .default_custom_text
        .as_deref()
        .is_some_and(|t| t.contains('\n'))
        && field.omp_form_choices.is_none()
        && field.omp_form_position_unverified != Some(true)
    {
        Some(field)
    } else {
        None
    }
}

#[must_use]
pub fn readers() -> Vec<DialogReader> {
    vec![dialog_reader(
        "omp-form",
        &["omp"],
        25,
        |screen, _| parse_omp_form(screen, false),
        DialogReaderOptions {
            reread: Some(RereadMode::None),
            list: Some(ListMode::None),
            ..Default::default()
        },
    )]
}
