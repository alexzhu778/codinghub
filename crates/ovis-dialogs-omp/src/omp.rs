use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::core_compat::pi_ask_tabs::pi_active_tab;
use crate::core_compat::shared::{
    AnswerStep, CardTextVar, CardWords, DialogReader, DialogReaderOptions, HashedOverrides,
    InteractivePromptAnswer, InteractivePromptStep, MenuRow, NativeSteps, ParsedPrompt,
    PromptDraft, PromptDraftOption, PromptDraftStep, PromptInternal, PromptKind, ReaderContext,
    RereadMode, byte_to_utf16_index, cached_regex, clean_line, dialog_reader, editor_rows_match,
    find_last_index, finish_prompt, is_divider, key, key_steps, menu_picker_interaction,
    navigation_keys, nearest_question, normalize_text, own, own_vars, plain_lines, strip_ansi,
    toggle_multi_select_keys, wrapped,
};
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end, js_trim_start};

/// The option markers: unicode, and the Nerd Font preset's icons (checkbox \uf096/\uf14a, radio \uf10c/\uf192, cursor \uf054) (#3282)
const OMP_MARKERS: &str = "○●◉◯☐☑☒✓\u{f096}\u{f14a}\u{f10c}\u{f192}";
const OMP_CURSOR: &str = "❯›>\u{f054}";

fn is_omp_marker(c: char) -> bool {
    OMP_MARKERS.contains(c)
}

fn is_omp_checked(c: char) -> bool {
    matches!(c, '☑' | '☒' | '✓' | '\u{f14a}')
}

fn is_omp_cursor(c: char) -> bool {
    OMP_CURSOR.contains(c)
}

/// The footer's keys as each symbol preset draws them: words (ascii), keycaps (unicode), Nerd Font icons (nerd, #3282)
pub const OMP_SINGLE_HINT_PATTERN: &str =
    r"(?i)(?:enter|⏎|\u{f0311})\s+select.*↑/↓\s*move.*(?:esc|⎋|\u{f12b7})\s*cancel";

/// A legacy single-question footer can clip after the Tab keys or inside the cancel label.
pub const OMP_SINGLE_CLIPPED_HINT_PATTERN: &str = r"(?i)(?:enter|\u{f0311}) select.*n note.*↑/↓ move.*(?:(?:tab|\u{f0312})/←/→|(?:esc|\u{f12b7})(?: c(?:a(?:n(?:c(?:e(?:l)?)?)?)?)?)?)(?:…|\.{3})$";

/// A narrow footer can cut the question-navigation word at any letter, followed by an ellipsis.
pub const OMP_CLIPPED_SINGLE_HINT_PATTERN: &str = r"(?i)(?:enter|⏎|\u{f0311})\s+select.*\bn\s+note.*↑/↓\s*move.*(?:tab|⇥|\u{f0312}).*\b(?:question…?|(?:q|qu|que|ques|quest|questi|questio)…)(?:\s|$)";

pub const OMP_MULTI_HINT_PATTERN: &str = r"(?i)(?:space/enter toggle|(?:space|␠|␣|\u{f1050})\s+toggle.*(?:enter|⏎|\u{f0311})\s+(?:submit|next)).*↑/↓\s*move.*(?:esc|⎋|\u{f12b7})\s*cancel";

/// A narrow multi-select footer clips inside the cancel label after its question keys (omp 18.12.6 at 60 columns: `⎋ cance…`).
pub const OMP_MULTI_CLIPPED_HINT_PATTERN: &str = r"(?i)(?:space|␠|␣|\u{f1050})\s+toggle.*(?:enter|⏎|\u{f0311})\s+(?:submit|next).*↑/↓\s*move.*(?:esc|⎋|\u{f12b7})(?:\s+c(?:a(?:n(?:c(?:e(?:l)?)?)?)?)?)?(?:…|\.{3})(?:\s|$)";

pub const OMP_REVIEW_HINT_PATTERN: &str =
    r"(?i)(?:enter|⏎|\u{f0311})\s+submit.*↑/↓\s*scroll.*(?:esc|⎋|\u{f12b7})\s*cancel";

pub const OMP_TABS_HINT_PATTERN: &str = r"(?i)(?:tab|⇥|\u{f0312}).*?(?:←|left).*?(?:→|right)|(?:←|left).*?(?:→|right).*?(?:tab|⇥|\u{f0312})";

/// omp shows a question in at most this many rows, the last one cut with `…` (pi-tui ask-dialog.ts `MAX_HEADER_ROWS`)
const OMP_QUESTION_ROWS: usize = 4;

pub fn omp_single_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, OMP_SINGLE_HINT_PATTERN)
}

pub fn omp_single_clipped_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, OMP_SINGLE_CLIPPED_HINT_PATTERN)
}

pub fn omp_clipped_single_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, OMP_CLIPPED_SINGLE_HINT_PATTERN)
}

pub fn omp_multi_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, OMP_MULTI_HINT_PATTERN)
}

pub fn omp_multi_clipped_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, OMP_MULTI_CLIPPED_HINT_PATTERN)
}

pub fn omp_review_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, OMP_REVIEW_HINT_PATTERN)
}

pub fn omp_tabs_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, OMP_TABS_HINT_PATTERN)
}

fn omp_expand_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"\s\u{00b7}\s\S+\sexpand(?:\s\u{00b7}|$)")
}

fn strip_box_edges(line: &str) -> String {
    let stripped = strip_ansi(line);
    let s = js_trim_start(&stripped);
    let after_left = s.strip_prefix('│').unwrap_or(&stripped);
    let trimmed_right = js_trim_end(after_left);
    trimmed_right
        .strip_suffix('│')
        .unwrap_or(after_left)
        .to_string()
}

fn leading_js_ws_count(s: &str) -> usize {
    s.chars().take_while(|&c| is_js_whitespace(c)).count()
}

/// Find the char column of the marker in a line matching `^\s*[OMP_CURSOR]\s*[OMP_MARKERS]`.
fn cursor_marker_column(raw: &str) -> Option<usize> {
    let mut chars = raw.chars().enumerate();
    let mut found_cursor = false;
    for (idx, ch) in chars.by_ref() {
        if is_js_whitespace(ch) {
            continue;
        }
        if !found_cursor {
            if is_omp_cursor(ch) {
                found_cursor = true;
                continue;
            }
            return None;
        }
        if is_omp_marker(ch) {
            return Some(idx);
        }
        return None;
    }
    None
}

fn is_cursor_prefix(prefix: &str) -> bool {
    let trimmed = js_trim(prefix);
    let mut chars = trimmed.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if is_omp_cursor(c))
}

fn ends_with_cursor(prefix: &str) -> bool {
    let trimmed = js_trim_end(prefix);
    trimmed.chars().next_back().is_some_and(is_omp_cursor)
}

/// Slice a string by char index `[0..col]`, char at `col`, and `[col+1..]`.
fn split_at_char_col(s: &str, col: usize) -> (&str, Option<char>, &str) {
    let mut iter = s.char_indices();
    for (i, (byte_idx, ch)) in iter.by_ref().enumerate() {
        if i == col {
            let after = byte_idx + ch.len_utf8();
            return (&s[..byte_idx], Some(ch), &s[after..]);
        }
    }
    (s, None, "")
}

/// OMP options have a marker; their descriptions and wrapped labels are indented below them.
fn parse_omp_rows(
    lines: &[String],
    start_divider: usize,
    end_divider: usize,
) -> Option<Vec<MenuRow>> {
    let mut selected_columns: Vec<usize> = Vec::new();
    for line in &lines[start_divider + 1..end_divider] {
        let raw = strip_box_edges(line);
        if let Some(col) = cursor_marker_column(&raw) {
            selected_columns.push(col);
        }
    }
    if selected_columns.len() != 1 {
        return None;
    }
    let marker_column = selected_columns[0];
    let mut rows: Vec<MenuRow> = Vec::new();

    for (offset, line) in lines[start_divider + 1..end_divider].iter().enumerate() {
        let index = start_divider + 1 + offset;
        let raw = strip_box_edges(line);
        let (prefix, glyph_opt, rest) = split_at_char_col(&raw, marker_column);
        let option = glyph_opt.is_some_and(is_omp_marker)
            && (is_js_blank(prefix) || is_cursor_prefix(prefix));
        if option {
            let label = normalize_text(rest);
            if !label.is_empty() {
                rows.push(MenuRow {
                    label,
                    selected: ends_with_cursor(prefix),
                    checked: glyph_opt.is_some_and(is_omp_checked),
                    description: None,
                    line_index: index,
                });
            }
            continue;
        }
        let Some(row) = rows.last_mut() else {
            continue;
        };
        let trimmed_start = js_trim_start(&raw);
        let description_rest = trimmed_start.strip_prefix('↳').map(js_trim_start);
        let indentation = leading_js_ws_count(&raw);
        let continuation = js_trim(&raw);
        if let Some(desc_part) = description_rest {
            let mut parts: Vec<&str> = Vec::new();
            if let Some(existing) = row.description.as_deref()
                && !existing.is_empty()
            {
                parts.push(existing);
            }
            if !desc_part.is_empty() {
                parts.push(desc_part);
            }
            row.description = Some(normalize_text(&parts.join(" ")));
        } else if let Some(existing) = row.description.as_deref()
            && !existing.is_empty()
            && indentation >= marker_column + 4
            && !continuation.is_empty()
        {
            row.description = Some(normalize_text(&format!("{existing} {continuation}")));
        } else if row.description.as_deref().is_none_or(str::is_empty)
            && indentation >= marker_column + 4
            && !continuation.is_empty()
        {
            row.description = Some(normalize_text(continuation));
        } else if row.description.as_deref().is_none_or(str::is_empty)
            && indentation >= marker_column + 2
            && !continuation.is_empty()
        {
            row.label = normalize_text(&format!("{} {continuation}", row.label));
        } else if !continuation.is_empty() {
            return None;
        }
    }

    Some(rows)
}

fn omp_tab_row_text(raw_line: &str) -> String {
    strip_box_edges(raw_line)
}

/// The panel adds one space; TabBar cells start with one space, plus a wrapped separator when present.
fn is_omp_tab_strip_row(raw_line: &str) -> bool {
    let raw = omp_tab_row_text(raw_line);
    let indentation = leading_js_ws_count(&raw);
    (indentation == 2 || indentation == 4) && !is_js_blank(&raw)
}

/// Stop at the final visible tab so following indented question text is never consumed as tabs.
fn is_omp_submit_tab_row(raw_line: &str) -> bool {
    static MULTI_WS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let text = omp_tab_row_text(raw_line);
    let trimmed = js_trim(&text);
    let Some(re) = cached_regex(&MULTI_WS_RE, r"\s{2,}") else {
        return false;
    };
    re.split(trimmed).last().map(js_trim) == Some("Submit")
}

struct QuestionText {
    text: Option<String>,
    rows: usize,
}

fn omp_question_text(
    lines: &[String],
    start_divider: usize,
    has_question_tabs: bool,
) -> QuestionText {
    static ARROWS_SUBMIT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CHECKBOX_LINE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static QUESTION_NUM_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let panel_top = find_last_index(&lines[..start_divider], |line, _| {
        js_trim_start(line).starts_with('╭')
    });
    let header_divider =
        panel_top.or_else(|| find_last_index(&lines[..start_divider], |line, _| is_divider(line)));
    let Some(header_divider) = header_divider else {
        return QuestionText {
            text: nearest_question(lines, start_divider),
            rows: 0,
        };
    };

    let header_rows = &lines[header_divider + 1..start_divider];
    let first_header_row = header_rows
        .iter()
        .position(|line| !clean_line(line).is_empty());
    let mut tab_rows = 0usize;
    if has_question_tabs && let Some(first) = first_header_row {
        for line in &header_rows[first..] {
            if !is_omp_tab_strip_row(line) {
                break;
            }
            tab_rows += 1;
            if is_omp_submit_tab_row(line) {
                break;
            }
        }
    }

    let arrows_re = cached_regex(&ARROWS_SUBMIT_RE, r"(?i)^[←→].*Submit");
    let checkbox_re = cached_regex(&CHECKBOX_LINE_RE, r"^[☐☑✔\u{f096}\u{f14a}]\s+\S");
    let question_num_re = cached_regex(&QUESTION_NUM_RE, r"(?i)^Question \d+/\d+");

    let header: Vec<String> = header_rows
        .iter()
        .enumerate()
        .filter_map(|(index, raw)| {
            let line = clean_line(raw);
            if line.is_empty() {
                return None;
            }
            if has_question_tabs
                && let Some(first) = first_header_row
                && index >= first
                && index < first + tab_rows
            {
                return None;
            }
            if arrows_re.is_some_and(|re| re.is_match(&line))
                || checkbox_re.is_some_and(|re| re.is_match(&line))
                || question_num_re.is_some_and(|re| re.is_match(&line))
            {
                return None;
            }
            Some(line)
        })
        .collect();

    if header.is_empty() {
        return QuestionText {
            text: nearest_question(lines, start_divider),
            rows: 0,
        };
    }

    let shown_start = first_header_row.unwrap_or(0) + tab_rows;
    let mut shown_end = header_rows.len();
    while shown_end > shown_start && clean_line(&header_rows[shown_end - 1]).is_empty() {
        shown_end -= 1;
    }

    QuestionText {
        text: Some(normalize_text(&header.join(" "))),
        rows: shown_end.saturating_sub(shown_start),
    }
}

struct OmpStepsResult {
    steps: Vec<InteractivePromptStep>,
    can_step_back: bool,
    can_step_next: bool,
    native_steps: NativeSteps,
}

fn omp_steps(screen: &str, before: usize) -> Option<OmpStepsResult> {
    static CELL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let cell_re = cached_regex(
        &CELL_RE,
        r"(?:\x1b\[[0-9;]*m)+ ([^\x1b\r\n]+?) (?:\x1b\[[0-9;]*m)+",
    )?;

    let lines: Vec<&str> = screen
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let limit = before.min(lines.len());
    let top = find_last_index(&lines[..limit], |line, _| {
        js_trim_start(&strip_ansi(line)).starts_with('╭')
    })?;

    let mut strip: Vec<&str> = Vec::new();
    for line in &lines[top + 1..limit] {
        if !is_omp_tab_strip_row(line) {
            break;
        }
        let slice = match (line.find('│'), line.rfind('│')) {
            (Some(first), Some(last)) => {
                let start = first + '│'.len_utf8();
                if start <= last {
                    &line[start..last]
                } else {
                    ""
                }
            }
            _ => {
                // Match JS `line.slice(0, -1)` when `│` is absent.
                line.char_indices()
                    .next_back()
                    .map_or("", |(idx, _)| &line[..idx])
            }
        };
        strip.push(slice);
        if is_omp_submit_tab_row(line) {
            break;
        }
    }

    let raw = strip.join("\n");
    let residual = strip_ansi(&cell_re.replace_all(&raw, ""));
    if !is_js_blank(&residual) {
        return None;
    }

    let labels: Vec<String> = cell_re
        .captures_iter(&raw)
        .map(|caps| js_trim(caps.get(1).map_or("", |m| m.as_str())).to_string())
        .collect();

    if labels.len() < 2
        || labels.last().map(String::as_str) != Some("Submit")
        || labels
            .iter()
            .any(|l| l.is_empty() || l.contains('…') || l.contains("..."))
    {
        return None;
    }
    let unique: HashSet<&str> = labels.iter().map(String::as_str).collect();
    if unique.len() != labels.len() {
        return None;
    }

    let plain = strip_ansi(&raw);
    let mut byte_offset = 0usize;
    let mut markers: Vec<usize> = Vec::with_capacity(labels.len());
    for label in &labels {
        let needle = format!(" {label} ");
        let rel = plain[byte_offset..].find(&needle)?;
        let byte_at = byte_offset + rel + 1;
        markers.push(byte_to_utf16_index(&plain, byte_at));
        byte_offset = byte_at + label.len();
    }

    let index = pi_active_tab(&raw, &markers, false)?;
    let count = labels.len();
    let steps: Vec<InteractivePromptStep> = labels
        .iter()
        .enumerate()
        .map(|(at, label)| InteractivePromptStep {
            label: label.clone(),
            answered: false,
            current: at == index,
            can_navigate: Some(at != index && at < count - 1),
        })
        .collect();
    let identity = serde_json::to_string(&labels).unwrap_or_default();

    Some(OmpStepsResult {
        steps,
        can_step_back: index > 0,
        can_step_next: index + 2 < count,
        native_steps: NativeSteps {
            identity,
            index,
            count,
            next: key::TAB.to_string(),
            previous: key::BACKTAB.to_string(),
        },
    })
}

fn omp_review_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^\d+\.\s+(.*?):(?:\s+(.*))?$")
}

fn omp_review_note_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^Note:\s*(.*)$")
}

/// omp's review: a row per question (`1. Transport: Remote relay`), a `Note: …` under an answer
/// given one. omp cuts a long row at the pane's edge instead of wrapping it.
fn omp_review_answers(panel: &[String]) -> Option<Vec<InteractivePromptAnswer>> {
    let row_re = omp_review_row_re()?;
    let note_re = omp_review_note_re()?;
    let mut answers: Vec<InteractivePromptAnswer> = Vec::new();
    for line in panel {
        if let Some(row) = row_re.captures(line) {
            let question = js_trim(row.get(1).map_or("", |m| m.as_str())).to_string();
            let ans_raw = row.get(2).map_or("", |m| js_trim(m.as_str()));
            let answer = if ans_raw.is_empty() {
                None
            } else {
                Some(ans_raw.to_string())
            };
            answers.push(InteractivePromptAnswer {
                question: Some(question),
                answer,
                note: None,
            });
        } else if let Some(note) = note_re.captures(line)
            && let Some(last) = answers.last_mut()
            && last.note.is_none()
        {
            last.note = Some(js_trim(note.get(1).map_or("", |m| m.as_str())).to_string());
        } else if !answers.is_empty() {
            return None;
        }
    }
    if answers.is_empty() {
        None
    } else {
        Some(answers)
    }
}

/// The Submit tab is a separate review state: Enter submits, Esc cancels the native dialog.
pub fn parse_omp_submit(screen: &str) -> Option<ParsedPrompt> {
    static SUBMIT_ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let review_re = omp_review_hint_re()?;
    let submit_row_re = cached_regex(&SUBMIT_ROW_RE, r"(?i)^\s*[❯›>\u{f054}]\s*Submit\s*$")?;
    let row_re = omp_review_row_re()?;
    let note_re = omp_review_note_re()?;

    let lines = plain_lines(screen, false);
    let hint_index = find_last_index(&lines, |_, index| {
        review_re.is_match(&wrapped(&lines, index, 3))
    })?;
    let panel_top = find_last_index(&lines[..hint_index], |line, _| {
        js_trim_start(line).starts_with('╭')
    })?;
    let heading = (panel_top + 1..hint_index)
        .rev()
        .find(|&index| clean_line(&lines[index]) == "Review answers")?;

    let submit_rows: Vec<usize> = (heading + 1..hint_index)
        .filter(|&index| submit_row_re.is_match(&clean_line(&lines[index])))
        .collect();
    if submit_rows.len() != 1 {
        return None;
    }
    let submit_row = submit_rows[0];

    let panel: Vec<String> = lines[heading + 1..submit_row]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty() && !is_divider(l))
        .collect();

    let answers = omp_review_answers(&panel);
    let body_str = if answers.is_some() {
        panel
            .iter()
            .filter(|line| !row_re.is_match(line) && !note_re.is_match(line))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        panel.join("\n")
    };
    let body = if body_str.is_empty() {
        None
    } else {
        Some(CardWords::Plain(body_str))
    };

    let navigation = omp_steps(screen, heading);
    let (steps, can_step_back, can_step_next, native_steps) = match navigation {
        Some(nav) => {
            let mapped: Vec<PromptDraftStep> = nav
                .steps
                .into_iter()
                .map(|step| {
                    let answered = answers.as_ref().is_some_and(|ans_list| {
                        ans_list.iter().any(|ans| {
                            ans.question.as_deref() == Some(step.label.as_str())
                                && ans.answer.as_deref().is_some_and(|a| {
                                    a != "unanswered" && !a.contains('…') && !a.contains("...")
                                })
                        })
                    });
                    PromptDraftStep {
                        label: CardWords::Plain(step.label),
                        answered,
                        current: step.current,
                        can_navigate: step.can_navigate,
                    }
                })
                .collect();
            (
                Some(mapped),
                Some(nav.can_step_back),
                Some(nav.can_step_next),
                Some(nav.native_steps),
            )
        }
        None => (None, None, None, None),
    };

    Some(finish_prompt(
        "omp",
        PromptDraft {
            kind: PromptKind::Menu,
            title: CardWords::Owned(own("Review answers")),
            question: CardWords::Owned(own("Submit these answers?")),
            body,
            options: vec![
                PromptDraftOption::new(own("Submit"), None),
                PromptDraftOption::new(own("Cancel"), None),
            ],
            multi_select: false,
            custom_option_index: None,
            steps,
            answers,
            can_step_back,
            can_step_next,
            hash_answers_before_options: true,
            ..Default::default()
        },
        PromptInternal {
            native_steps,
            responder: "omp-submit".to_string(),
            menu_labels: vec!["Submit".to_string(), "Cancel".to_string()],
            selected_index: 0,
            reject_with_escape_index: Some(1),
            ..Default::default()
        },
        HashedOverrides {
            steps: Some(None),
            can_step_back: Some(None),
            can_step_next: Some(None),
            ..Default::default()
        },
    ))
}

fn omp_rows_have_aligned_markers(lines: &[String], rows: &[MenuRow]) -> bool {
    let marker_column = |line_index: usize| -> Option<usize> {
        let stripped = lines
            .get(line_index)
            .map(|l| strip_ansi(l))
            .unwrap_or_default();
        let line = stripped.strip_prefix('│').unwrap_or(&stripped);
        let mut chars = line.chars().enumerate().peekable();
        // Leading [ \t]*
        while let Some(&(_, ch)) = chars.peek() {
            if ch == ' ' || ch == '\t' {
                chars.next();
            } else {
                break;
            }
        }
        // Optional [OMP_CURSOR]\s*
        if let Some(&(_, ch)) = chars.peek()
            && is_omp_cursor(ch)
        {
            chars.next();
            while let Some(&(_, ws)) = chars.peek() {
                if is_js_whitespace(ws) {
                    chars.next();
                } else {
                    break;
                }
            }
        }
        // Marker char
        if let Some((col, ch)) = chars.next()
            && is_omp_marker(ch)
        {
            return Some(col);
        }
        None
    };

    let selected: Vec<&MenuRow> = rows.iter().filter(|r| r.selected).collect();
    if selected.len() != 1 {
        return false;
    }
    let Some(selected_col) = marker_column(selected[0].line_index) else {
        return false;
    };
    rows.iter()
        .all(|row| marker_column(row.line_index) == Some(selected_col))
}

fn find_menu_dividers(lines: &[String], hint_index: usize) -> Option<(usize, usize)> {
    let mut end: Option<usize> = None;
    for index in (0..hint_index).rev() {
        if !is_divider(&lines[index]) {
            continue;
        }
        match end {
            None => end = Some(index),
            Some(e) => return Some((index, e)),
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct TypedEditorAnswer {
    pub prompt: crate::core_compat::shared::InteractivePrompt,
    pub text: String,
}

/// Other opens a HookEditor panel in place of Ask, with the active question in its title.
pub fn omp_custom_editor_matches(screen: &str, answer: &TypedEditorAnswer) -> bool {
    static TAIL_STATUS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BOTTOM_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TITLE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PANEL_ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static HINT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FOOTER_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let Some(tail_status_re) = cached_regex(&TAIL_STATUS_RE, r"^(?:[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏] \S+|π) · ")
    else {
        return false;
    };
    let Some(bottom_re) = cached_regex(&BOTTOM_RE, r"^\s*╰─+╯\s*$") else {
        return false;
    };
    let Some(title_re) = cached_regex(&TITLE_RE, r"^\s*╭─ Custom answer: (.*?) ─+╮\s*$")
    else {
        return false;
    };
    let Some(panel_row_re) = cached_regex(&PANEL_ROW_RE, r"^\s*│ (.*) │\s*$") else {
        return false;
    };
    let Some(hint_re) = cached_regex(&HINT_RE, r"(?i)^(?:enter|⏎|\u{f0311})(?: or \S+)? submit\b")
    else {
        return false;
    };
    let Some(footer_re) = cached_regex(
        &FOOTER_RE,
        r"(?i)submit +(?:esc|⎋|\u{f12b7}) cancel +\S+ external editor$",
    ) else {
        return false;
    };

    let stripped = strip_ansi(screen);
    let trimmed = js_trim_end(&stripped);
    let mut lines: Vec<&str> = trimmed
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if let Some(last) = lines.last()
        && tail_status_re.is_match(js_trim(last))
    {
        lines.pop();
    }
    while lines.last().is_some_and(|l| is_js_blank(l)) {
        lines.pop();
    }
    let Some(bottom) = lines.pop() else {
        return false;
    };
    if !bottom_re.is_match(bottom) {
        return false;
    }
    let Some(top) = find_last_index(&lines, |line, _| js_trim_start(line).starts_with('╭'))
    else {
        return false;
    };
    let Some(title_caps) = title_re.captures(lines[top]) else {
        return false;
    };
    let title_text = title_caps.get(1).map_or("", |m| m.as_str());
    if title_text.is_empty() {
        return false;
    }

    let mut panel: Vec<String> = Vec::with_capacity(lines.len().saturating_sub(top + 1));
    for line in &lines[top + 1..] {
        let Some(caps) = panel_row_re.captures(line) else {
            return false;
        };
        let inner = caps.get(1).map_or("", |m| m.as_str());
        panel.push(js_trim_end(inner).to_string());
    }

    let Some(field) = panel
        .iter()
        .position(|line| line == ">" || line.starts_with("> "))
    else {
        return false;
    };
    let Some(hint) = panel
        .iter()
        .enumerate()
        .skip(field + 1)
        .find_map(|(idx, line)| {
            if hint_re.is_match(line) {
                Some(idx)
            } else {
                None
            }
        })
    else {
        return false;
    };

    let footer = panel[hint..]
        .iter()
        .filter(|line| !line.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    if !footer_re.is_match(&footer) {
        return false;
    }

    let mut question_rows = vec![title_text.to_string()];
    for line in &panel[..field] {
        if !line.is_empty() {
            question_rows.push(line.clone());
        }
    }
    if !editor_rows_match(&question_rows, &normalize_text(&answer.prompt.question)) {
        return false;
    }

    let first = panel[field].get(2..).unwrap_or("").to_string();
    let continuation = &panel[field + 1..hint];
    if !continuation
        .iter()
        .all(|line| line.is_empty() || line.starts_with("  "))
    {
        return false;
    }
    let content = if continuation.last().is_some_and(String::is_empty) {
        &continuation[..continuation.len() - 1]
    } else {
        continuation
    };

    let mut rows = vec![first];
    for line in content {
        rows.push(line.get(2..).unwrap_or("").to_string());
    }
    if let Some(last) = rows.last_mut()
        && let Some(stripped_caret) = last.strip_suffix('▏')
    {
        *last = stripped_caret.to_string();
    }

    editor_rows_match(&rows, &answer.text) && !editor_rows_match(&rows, "Type your answer")
}

pub fn parse_omp_question(screen: &str) -> Option<ParsedPrompt> {
    static OTHER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CURRENT_MULTI_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static RECOMMENDED_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let single_re = omp_single_hint_re()?;
    let clipped_single_re = omp_clipped_single_hint_re()?;
    let single_clipped_re = omp_single_clipped_hint_re()?;
    let multi_re = omp_multi_hint_re()?;
    let multi_clipped_re = omp_multi_clipped_hint_re()?;
    let tabs_re = omp_tabs_hint_re()?;
    let expand_re = omp_expand_hint_re()?;
    let other_re = cached_regex(&OTHER_RE, r"(?i)^Other \(type your own\)$")?;
    let current_multi_re = cached_regex(
        &CURRENT_MULTI_RE,
        r"(?i)(?:space|␠|␣|\u{f1050})\s+toggle.*(?:enter|⏎|\u{f0311})\s+(?:submit|next)",
    )?;
    let recommended_re = cached_regex(&RECOMMENDED_RE, r"(?i) \(Recommended\)$")?;

    let lines = plain_lines(screen, false);
    let clipped_hint_index = find_last_index(&lines, |_, index| {
        single_clipped_re.is_match(&wrapped(&lines, index, 3))
    });
    let hint_index = find_last_index(&lines, |_, index| {
        let w = wrapped(&lines, index, 3);
        single_re.is_match(&w)
            || clipped_single_re.is_match(&w)
            || single_clipped_re.is_match(&w)
            || multi_re.is_match(&w)
            || multi_clipped_re.is_match(&w)
    })?;

    let (start_divider, end_divider) = find_menu_dividers(&lines, hint_index)?;
    let rows = parse_omp_rows(&lines, start_divider, end_divider)?;
    let selected_count = rows.iter().filter(|r| r.selected).count();
    if selected_count != 1 {
        return None;
    }
    let selected_index = rows.iter().position(|r| r.selected)?;
    let custom_index = rows.iter().position(|r| other_re.is_match(&r.label))?;
    if custom_index + 1 != rows.len() {
        return None;
    }

    let option_rows: Vec<&MenuRow> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            if index != custom_index {
                Some(row)
            } else {
                None
            }
        })
        .collect();
    if option_rows.is_empty() {
        return None;
    }

    let hint = wrapped(&lines, hint_index, 3);
    let multi_select = multi_re.is_match(&hint) || multi_clipped_re.is_match(&hint);
    let current_multi = current_multi_re.is_match(&hint);
    let has_tabs = tabs_re.is_match(&hint);
    let QuestionText {
        text: question_opt,
        rows: question_rows,
    } = omp_question_text(&lines, start_divider, has_tabs);
    let question = question_opt?;
    if question.is_empty() {
        return None;
    }
    if clipped_hint_index == Some(hint_index) && !omp_rows_have_aligned_markers(&lines, &rows) {
        return None;
    }

    let navigation = if has_tabs {
        omp_steps(screen, start_divider)
    } else {
        None
    };

    let (steps, can_step_back, can_step_next, native_steps) = match navigation {
        Some(nav) => (
            Some(
                nav.steps
                    .into_iter()
                    .map(|s| PromptDraftStep {
                        label: CardWords::Plain(s.label),
                        answered: s.answered,
                        current: s.current,
                        can_navigate: s.can_navigate,
                    })
                    .collect(),
            ),
            Some(nav.can_step_back),
            Some(nav.can_step_next),
            Some(nav.native_steps),
        ),
        None => (None, None, None, None),
    };

    let checked_option_indices: Vec<usize> = option_rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| if row.checked { Some(index) } else { None })
        .collect();

    let options: Vec<PromptDraftOption> = option_rows
        .iter()
        .map(|row| {
            let label = recommended_re.replace(&row.label, "").into_owned();
            PromptDraftOption::new(
                CardWords::Plain(label),
                row.description.clone().map(CardWords::Plain),
            )
        })
        .collect();

    let menu_labels: Vec<String> = rows.iter().map(|r| r.label.clone()).collect();
    let option_count = option_rows.len();

    let custom_steps = if !multi_select {
        let delta = custom_index as isize - selected_index as isize;
        Some(Arc::new(move |text: &str, _picked: Option<&[usize]>| {
            let mut steps = key_steps(&navigation_keys(delta));
            steps.extend(key_steps(&[key::ENTER.to_string()]));
            steps.push(AnswerStep::text(text));
            steps.extend(key_steps(&[key::ENTER.to_string()]));
            steps
        })
            as Arc<
                dyn Fn(&str, Option<&[usize]>) -> Vec<AnswerStep> + Send + Sync,
            >)
    } else {
        None
    };

    let multi_steps = if current_multi {
        let checked_clone = checked_option_indices.clone();
        Some(Arc::new(move |choices: &[usize]| {
            let (mut keys, cursor) =
                toggle_multi_select_keys(option_count, selected_index, &checked_clone, choices);
            if cursor == custom_index {
                keys.push(key::UP.to_string());
            }
            keys.push(key::ENTER.to_string());
            key_steps(&keys)
        })
            as Arc<dyn Fn(&[usize]) -> Vec<AnswerStep> + Send + Sync>)
    } else {
        None
    };

    let omp_question_cut = if question_rows == OMP_QUESTION_ROWS && expand_re.is_match(&hint) {
        Some(true)
    } else {
        None
    };

    Some(finish_prompt(
        "omp",
        PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Owned(own(if multi_select {
                "Multiple choice"
            } else {
                "Question"
            })),
            question: CardWords::Plain(question),
            body: None,
            options,
            multi_select,
            custom_option_index: if multi_select {
                None
            } else {
                Some(option_count)
            },
            steps,
            can_step_back,
            can_step_next,
            ..Default::default()
        },
        PromptInternal {
            native_steps,
            responder: "omp-question".to_string(),
            menu_labels,
            selected_index: selected_index as isize,
            omp_question_cut,
            checked_option_indices,
            custom_menu_index: Some(custom_index),
            custom_steps,
            multi_steps,
            ..Default::default()
        },
        HashedOverrides {
            steps: Some(None),
            can_step_back: Some(None),
            can_step_next: Some(None),
            ..Default::default()
        },
    ))
}

// ---------------------------------------------------------------------------
// omp tool approval & composer shapes
// ---------------------------------------------------------------------------

const OMP_APPROVAL_DETAIL_ROWS: usize = 8;
const OMP_BASH_TITLE: &str = "Allow tool: bash";
const OMP_COMMAND_PREFIX: &str = "Command: ";

fn omp_detail_cut_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"…|\bin the tool call$|(?:^|· )\+\d+ more ops?(?: ·|$)",
    )
}

fn omp_approval_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^(?:(\S+) choose · (\S.*?) select · )?(\S.*?) approve · (\S.*?) deny(?: · \S.*? (?:details|less))?( · \S.*? scroll)?( · type to deny and steer)?$",
    )
}

fn omp_approval_clipped_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^(\S+) choose · (\S.*?) select · (\S.*?) approve · .*…$",
    )
}

fn omp_approval_top_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^(?:╭─|\+-) (Allow tool: .*?\S)(?: \(\d+s\))? (?:─+╮|-+\+)$",
    )
}

fn omp_panel_rule_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:├─+┤|╰─+╯|\+-+\+)$")
}

fn omp_panel_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^[│|] ?(.*?)\s*[│|]$")
}

fn omp_status_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:[\u{e0b0}-\u{e0d4}] | +|─+|-+< )\S")
}

#[derive(Clone, Copy)]
enum ComposerRowMatcher {
    Status,
    Empty,
    BandPrompt,
    BoxTop,
    BoxBottomPrompt,
    BoxImePrompt,
    BoxBottom,
    StatusRule,
    Prompt,
    Rule,
    PiPrompt,
    FieldPrompt,
    RailPrompt,
}

impl ComposerRowMatcher {
    fn matches(self, trimmed: &str, raw: &str) -> bool {
        static BAND_PROMPT: OnceLock<Option<Regex>> = OnceLock::new();
        static BOX_TOP: OnceLock<Option<Regex>> = OnceLock::new();
        static BOX_BOTTOM_PROMPT: OnceLock<Option<Regex>> = OnceLock::new();
        static BOX_IME_PROMPT: OnceLock<Option<Regex>> = OnceLock::new();
        static BOX_BOTTOM: OnceLock<Option<Regex>> = OnceLock::new();
        static STATUS_RULE: OnceLock<Option<Regex>> = OnceLock::new();
        static PROMPT: OnceLock<Option<Regex>> = OnceLock::new();
        static RULE: OnceLock<Option<Regex>> = OnceLock::new();
        static PI_PROMPT: OnceLock<Option<Regex>> = OnceLock::new();
        static FIELD_PROMPT: OnceLock<Option<Regex>> = OnceLock::new();
        static RAIL_PROMPT: OnceLock<Option<Regex>> = OnceLock::new();

        match self {
            Self::Status => omp_status_row_re().is_some_and(|re| re.is_match(raw)),
            Self::Empty => trimmed.is_empty(),
            Self::BandPrompt => {
                cached_regex(&BAND_PROMPT, r"^╰─(?: [▏|])?$").is_some_and(|re| re.is_match(trimmed))
            }
            Self::BoxTop => cached_regex(&BOX_TOP, r"^(?:╭─.*─╮|\+-.*-\+)$")
                .is_some_and(|re| re.is_match(trimmed)),
            Self::BoxBottomPrompt => cached_regex(
                &BOX_BOTTOM_PROMPT,
                r"^(?:╰─? +(?:[▏|] *)?─?╯|\+-? +(?:[▏|] *)?-?\+)$",
            )
            .is_some_and(|re| re.is_match(trimmed)),
            Self::BoxImePrompt => cached_regex(&BOX_IME_PROMPT, r"^[│|](?: [▏|])?$")
                .is_some_and(|re| re.is_match(trimmed)),
            Self::BoxBottom => cached_regex(&BOX_BOTTOM, r"^(?:╰─+╯|\+-+\+)$")
                .is_some_and(|re| re.is_match(trimmed)),
            Self::StatusRule => {
                cached_regex(&STATUS_RULE, r"^(?:─{4,}(?:[^─].*)?─|-{4,}(?:[^-].*)?-)$")
                    .is_some_and(|re| re.is_match(trimmed))
            }
            Self::Prompt => {
                cached_regex(&PROMPT, r"^❯(?: [▏|])?$").is_some_and(|re| re.is_match(trimmed))
            }
            Self::Rule => {
                cached_regex(&RULE, r"^(?:─{4,}|-{4,})$").is_some_and(|re| re.is_match(trimmed))
            }
            Self::PiPrompt => {
                cached_regex(&PI_PROMPT, r"^[▏|]?$").is_some_and(|re| re.is_match(trimmed))
            }
            Self::FieldPrompt => cached_regex(&FIELD_PROMPT, r"^▐(?: +(?:[▏|] *)?▌| [▏|])?$")
                .is_some_and(|re| re.is_match(trimmed)),
            Self::RailPrompt => {
                cached_regex(&RAIL_PROMPT, r"^▎(?: [▏|])?$").is_some_and(|re| re.is_match(trimmed))
            }
        }
    }
}

struct ComposerPattern {
    rows: &'static [ComposerRowMatcher],
    prompt: usize,
}

const OMP_COMPOSERS: &[ComposerPattern] = &[
    // band (the default): the status band (an empty row without one), then the prompt's gutter
    ComposerPattern {
        rows: &[ComposerRowMatcher::Status, ComposerRowMatcher::BandPrompt],
        prompt: 1,
    },
    ComposerPattern {
        rows: &[ComposerRowMatcher::Empty, ComposerRowMatcher::BandPrompt],
        prompt: 1,
    },
    // box: the status in the top border, then the prompt row merged into the bottom border; with IME-safe cursor
    // layout, the prompt row on its own over a whole bottom border
    ComposerPattern {
        rows: &[
            ComposerRowMatcher::BoxTop,
            ComposerRowMatcher::BoxBottomPrompt,
        ],
        prompt: 1,
    },
    ComposerPattern {
        rows: &[
            ComposerRowMatcher::BoxTop,
            ComposerRowMatcher::BoxImePrompt,
            ComposerRowMatcher::BoxBottom,
        ],
        prompt: 1,
    },
    // claude: a top rule, the prompt, a closing rule, the status' left group
    ComposerPattern {
        rows: &[
            ComposerRowMatcher::StatusRule,
            ComposerRowMatcher::Prompt,
            ComposerRowMatcher::Rule,
            ComposerRowMatcher::Status,
        ],
        prompt: 1,
    },
    ComposerPattern {
        rows: &[
            ComposerRowMatcher::StatusRule,
            ComposerRowMatcher::Prompt,
            ComposerRowMatcher::Rule,
        ],
        prompt: 1,
    },
    // rule: a top rule, the prompt, a gap, the status' left group
    ComposerPattern {
        rows: &[
            ComposerRowMatcher::StatusRule,
            ComposerRowMatcher::Prompt,
            ComposerRowMatcher::Empty,
            ComposerRowMatcher::Status,
        ],
        prompt: 1,
    },
    ComposerPattern {
        rows: &[ComposerRowMatcher::StatusRule, ComposerRowMatcher::Prompt],
        prompt: 1,
    },
    // pi: the prompt between two rules, then the status
    ComposerPattern {
        rows: &[
            ComposerRowMatcher::Rule,
            ComposerRowMatcher::PiPrompt,
            ComposerRowMatcher::Rule,
            ComposerRowMatcher::Status,
        ],
        prompt: 1,
    },
    ComposerPattern {
        rows: &[
            ComposerRowMatcher::Rule,
            ComposerRowMatcher::PiPrompt,
            ComposerRowMatcher::Rule,
        ],
        prompt: 1,
    },
    // borderless: never without its status, as a bare `❯` is also a shell's prompt
    ComposerPattern {
        rows: &[ComposerRowMatcher::Prompt, ComposerRowMatcher::Status],
        prompt: 0,
    },
    // field (its right cap left off with IME-safe layout), then rail: one filled row, a gap, the status
    ComposerPattern {
        rows: &[
            ComposerRowMatcher::FieldPrompt,
            ComposerRowMatcher::Empty,
            ComposerRowMatcher::Status,
        ],
        prompt: 0,
    },
    ComposerPattern {
        rows: &[ComposerRowMatcher::FieldPrompt],
        prompt: 0,
    },
    ComposerPattern {
        rows: &[
            ComposerRowMatcher::RailPrompt,
            ComposerRowMatcher::Empty,
            ComposerRowMatcher::Status,
        ],
        prompt: 0,
    },
    ComposerPattern {
        rows: &[ComposerRowMatcher::RailPrompt],
        prompt: 0,
    },
];

fn omp_empty_composer(lines: &[String], raw: &[String]) -> Option<(usize, usize)> {
    let last = find_last_index(lines, |line, _| !line.is_empty())?;
    for pattern in OMP_COMPOSERS {
        if last < pattern.rows.len() {
            continue;
        }
        let top = last + 1 - pattern.rows.len();
        if top > 0
            && pattern
                .rows
                .iter()
                .enumerate()
                .all(|(idx, matcher)| matcher.matches(&lines[top + idx], &raw[top + idx]))
        {
            return Some((top, top + pattern.prompt));
        }
    }
    None
}

fn omp_above_composer(lines: &[String], raw: &[String]) -> Option<usize> {
    match omp_empty_composer(lines, raw) {
        Some((top, _)) => top.checked_sub(1),
        None => find_last_index(lines, |line, _| !line.is_empty()),
    }
}

/// `lines` are the rows trimmed, `raw` the same rows untrimmed (the status row is read by its leading space).
pub fn omp_composer_prompt_row(lines: &[String], raw: &[String]) -> Option<usize> {
    omp_empty_composer(lines, raw).map(|(_, prompt)| prompt)
}

fn omp_bash_command(details: &[String], cut: bool) -> Option<Option<String>> {
    let at = details
        .iter()
        .position(|row| row.starts_with(OMP_COMMAND_PREFIX))?;
    if cut {
        Some(None)
    } else {
        let mut parts = vec![details[at][OMP_COMMAND_PREFIX.len()..].to_string()];
        parts.extend(details[at + 1..].iter().cloned());
        Some(Some(parts.join("\n")))
    }
}

fn omp_hint_key(drawn: &str) -> Option<String> {
    static CTRL_MOD: OnceLock<Option<Regex>> = OnceLock::new();
    static ALT_MOD: OnceLock<Option<Regex>> = OnceLock::new();
    static SHIFT_MOD: OnceLock<Option<Regex>> = OnceLock::new();
    static ALNUM_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let ctrl_re = cached_regex(&CTRL_MOD, r"^(?:Ctrl\+|[⌃\u{f0634}] ?)")?;
    let alt_re = cached_regex(&ALT_MOD, r"^(?:Alt\+|Option\+|[⌥\u{f0635}] ?)")?;
    let shift_re = cached_regex(&SHIFT_MOD, r"^(?:Shift\+|[⇧\u{f0636}] ?)")?;
    let alnum_re = cached_regex(&ALNUM_RE, r"^[A-Za-z0-9]$")?;

    let mut modifiers: Vec<&str> = Vec::new();
    let mut rest = drawn;
    for (re, name) in [(ctrl_re, "ctrl"), (alt_re, "alt"), (shift_re, "shift")] {
        if let Some(m) = re.find(rest) {
            modifiers.push(name);
            rest = &rest[m.end()..];
        }
    }
    let base: String = match rest {
        "⏎" | "Enter" | "\u{f0311}" => key::ENTER.to_string(),
        "⎋" | "Esc" | "\u{f12b7}" => key::ESCAPE.to_string(),
        "⇥" | "Tab" | "\u{f0312}" => key::TAB.to_string(),
        "␣" | "Space" | "\u{f1050}" => key::SPACE.to_string(),
        "↑" | "Up" => key::UP.to_string(),
        "↓" | "Down" => key::DOWN.to_string(),
        _ if alnum_re.is_match(rest) => rest.to_ascii_lowercase(),
        _ => return None,
    };
    if modifiers.is_empty() {
        Some(base)
    } else {
        Some(format!("{}+{base}", modifiers.join("+")))
    }
}

fn omp_direct_key_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:esc|ctrl\+[a-gkln-z])$")
}

fn omp_select_key_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:enter|space|ctrl\+[a-gkln-z])$")
}

fn omp_hint_keys(drawn: &str) -> Option<Vec<String>> {
    let mut keys = Vec::new();
    for part in drawn.split('/') {
        keys.push(omp_hint_key(part)?);
    }
    Some(keys)
}

struct OmpChoice {
    label: String,
    cursor: bool,
    toggle: bool,
}

struct OmpChoicesResult {
    choices: Vec<OmpChoice>,
    first: usize,
    approve: usize,
}

fn omp_choices(rows: &[String]) -> Option<OmpChoicesResult> {
    static CHOICE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static REMEMBER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let choice_re = cached_regex(&CHOICE_RE, r"^(?:([❯\u{f054}>])|  )\s?(\S.*)$")?;
    let remember_re = cached_regex(
        &REMEMBER_RE,
        r"^(?:[☐☑\u{f096}\u{f14a}]|\[[ x]\]) Remember across sessions$",
    )?;

    let mut choices: Vec<OmpChoice> = Vec::new();
    let mut once = false;
    for index in (0..rows.len()).rev() {
        if choices.len() >= 16 {
            break;
        }
        let caps = choice_re.captures(&rows[index])?;
        let label = caps.get(2)?.as_str().to_string();
        let cursor = caps.get(1).is_some();
        let toggle = remember_re.is_match(&label);
        let choice = OmpChoice {
            label,
            cursor,
            toggle,
        };
        choices.insert(0, choice);
        if choices.len() == 1 && choices[0].label != "Deny" {
            return None;
        }
        if choices.len() > 1 && choices.len() <= 3 && choices[0].label == "Approve Once" {
            once = true;
        }
        let done = if once {
            choices[0].toggle
        } else {
            choices.len() > 1 && choices.len() <= 3 && choices[0].label == "Approve"
        };
        if !done {
            continue;
        }
        let approve = if once {
            choices
                .iter()
                .rposition(|row| row.label == "Approve Once")?
        } else {
            0
        };
        if choices.iter().filter(|row| row.cursor).count() == 1 {
            return Some(OmpChoicesResult {
                choices,
                first: index,
                approve,
            });
        }
        return None;
    }
    None
}

pub fn parse_omp_approval_panel(screen: &str) -> Option<ParsedPrompt> {
    static REMEMBERED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let rule_re = omp_panel_rule_re()?;
    let row_re = omp_panel_row_re()?;
    let hint_re = omp_approval_hint_re()?;
    let clipped_re = omp_approval_clipped_hint_re()?;
    let top_re = omp_approval_top_re()?;
    let detail_cut_re = omp_detail_cut_re()?;
    let direct_key_re = omp_direct_key_re()?;
    let select_key_re = omp_select_key_re()?;
    let remembered_re = cached_regex(&REMEMBERED_RE, r"^(?:[☑\u{f14a}]|\[x\]) ")?;

    let raw = plain_lines(screen, false);
    let lines: Vec<String> = raw.iter().map(|l| js_trim(l).to_string()).collect();
    let bottom = omp_above_composer(&lines, &raw)?;
    if bottom < 4 || !rule_re.is_match(&lines[bottom]) || !rule_re.is_match(&lines[bottom - 2]) {
        return None;
    }
    let hint_row = row_re.captures(&lines[bottom - 1])?;
    let hint_text = hint_row.get(1)?.as_str();
    let full = hint_re.captures(hint_text);
    let clipped = if full.is_none() {
        clipped_re.captures(hint_text)
    } else {
        None
    };
    if let Some(ref f) = full
        && f.get(5).is_some()
    {
        return None;
    }
    if full.is_none() && clipped.is_none() {
        return None;
    }
    let matched = full.as_ref().or(clipped.as_ref())?;
    let choose_keys = matched.get(1).map(|m| m.as_str());
    let select_drawn = matched.get(2).map(|m| m.as_str());
    let approve_drawn = matched.get(3)?.as_str();

    let approve_keys = omp_hint_keys(approve_drawn)?;
    let deny_key = match &full {
        Some(f) => omp_hint_key(f.get(4)?.as_str()),
        None => None,
    };
    if full.is_some() {
        let dk = deny_key.as_deref()?;
        if approve_keys.iter().any(|k| k == dk) {
            return None;
        }
    }
    let plain_key = approve_keys
        .iter()
        .find(|k| k.as_str() != key::ESCAPE && direct_key_re.is_match(k))
        .cloned();
    let direct_deny = deny_key
        .as_deref()
        .filter(|k| direct_key_re.is_match(k))
        .map(ToString::to_string);

    let mut top = (bottom - 3) as isize;
    while top >= 0 && row_re.is_match(&lines[top as usize]) {
        top -= 1;
    }
    if top < 0 {
        return None;
    }
    let top = top as usize;
    let title_caps = top_re.captures(&lines[top])?;
    let title_str = title_caps.get(1)?.as_str().to_string();

    let mut rows: Vec<String> = Vec::new();
    for line in &lines[top + 1..bottom - 2] {
        let caps = row_re.captures(line)?;
        rows.push(caps.get(1)?.as_str().to_string());
    }

    if choose_keys.is_none() {
        // 18.10 has no rows to move to: both answers need a key that arrives as drawn
        let pk = plain_key?;
        let dd = direct_deny?;
        if rows.is_empty() || rows.iter().any(|r| detail_cut_re.is_match(r)) {
            return None;
        }
        let body_str = js_trim(&rows.join("\n")).to_string();
        return Some(finish_prompt(
            "omp",
            PromptDraft {
                kind: PromptKind::Approval,
                title: CardWords::Plain(title_str.clone()),
                question: CardWords::Plain(title_str),
                body: if body_str.is_empty() {
                    None
                } else {
                    Some(CardWords::Plain(body_str))
                },
                options: vec![
                    PromptDraftOption::new(own("Approve"), None),
                    PromptDraftOption::new(own("Deny"), None),
                ],
                multi_select: false,
                custom_option_index: None,
                hash_body_options_after_custom: true,
                ..Default::default()
            },
            PromptInternal {
                responder: "omp-approval".to_string(),
                menu_labels: vec!["Approve".to_string(), "Deny".to_string()],
                selected_index: -1,
                option_steps: Some(vec![key_steps(&[pk]), key_steps(&[dd])]),
                ..Default::default()
            },
            HashedOverrides::default(),
        ));
    }

    let choose_keys = choose_keys?;
    let select_key = omp_hint_key(select_drawn?)?;
    if (choose_keys != "↑/↓" && choose_keys != "Up/Down") || !select_key_re.is_match(&select_key)
    {
        return None;
    }
    // omp takes the approve and deny keys before moving or selecting: bound to one of those, a move would answer
    let moves = [key::UP, key::DOWN, select_key.as_str()];
    if approve_keys.iter().any(|k| moves.contains(&k.as_str()))
        || deny_key.as_deref().is_some_and(|k| moves.contains(&k))
    {
        return None;
    }

    let OmpChoicesResult {
        choices,
        first,
        approve,
    } = omp_choices(&rows)?;
    if choices
        .iter()
        .any(|c| c.toggle && remembered_re.is_match(&c.label))
    {
        return None;
    }
    let cut = (clipped.is_some() && first >= OMP_APPROVAL_DETAIL_ROWS)
        || rows[..first].iter().any(|r| detail_cut_re.is_match(r));
    let command = if title_str == OMP_BASH_TITLE {
        omp_bash_command(&rows[..first], cut)
    } else {
        None
    };
    if cut && command.is_none() {
        return None;
    }

    let cursor = choices.iter().position(|c| c.cursor)?;
    let last_choice_row = choices.len() - 1;
    let offered: Vec<(usize, &OmpChoice)> = choices
        .iter()
        .enumerate()
        .filter(|&(row, choice)| {
            !(choice.toggle || (cut && row != approve && row != last_choice_row))
        })
        .collect();

    let body_str = js_trim(&rows[..first].join("\n")).to_string();
    let options: Vec<PromptDraftOption> = offered
        .iter()
        .map(|(_, c)| PromptDraftOption::new(CardWords::Plain(c.label.clone()), None))
        .collect();
    let menu_labels: Vec<String> = offered.iter().map(|(_, c)| c.label.clone()).collect();
    let selected_index = offered
        .iter()
        .position(|(_, c)| c.cursor)
        .map_or(-1, |idx| idx as isize);

    let option_steps: Vec<Vec<AnswerStep>> = offered
        .iter()
        .map(|&(row, _)| {
            if row == approve
                && let Some(ref pk) = plain_key
            {
                key_steps(std::slice::from_ref(pk))
            } else if row == last_choice_row
                && let Some(ref dd) = direct_deny
            {
                key_steps(std::slice::from_ref(dd))
            } else {
                let mut keys = navigation_keys(row as isize - cursor as isize);
                keys.push(select_key.clone());
                key_steps(&keys)
            }
        })
        .collect();

    Some(finish_prompt(
        "omp",
        PromptDraft {
            kind: PromptKind::Approval,
            title: CardWords::Plain(title_str.clone()),
            question: CardWords::Plain(title_str),
            body: if body_str.is_empty() {
                None
            } else {
                Some(CardWords::Plain(body_str))
            },
            options,
            multi_select: false,
            custom_option_index: None,
            hash_body_options_after_custom: true,
            ..Default::default()
        },
        PromptInternal {
            responder: "omp-approval".to_string(),
            menu_labels,
            selected_index,
            option_steps: Some(option_steps),
            approval_command: command,
            approval_held_only: if cut { Some(true) } else { None },
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

pub fn omp_approval_panel_shown(screen: &str) -> bool {
    parse_omp_approval_panel(screen).is_some()
}

pub fn parse_omp_approval(screen: &str) -> Option<ParsedPrompt> {
    if let Some(panel) = parse_omp_approval_panel(screen) {
        return Some(panel);
    }
    static HEADER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LEGACY_ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let header_re = cached_regex(&HEADER_RE, r"(?i)^\s*Allow tool:\s*\S+")?;
    let legacy_row_re = cached_regex(&LEGACY_ROW_RE, r"(?i)^([›>❯•])?\s*(Approve|Deny)$")?;

    let lines = plain_lines(screen, false);
    let header_index = find_last_index(&lines, |line, _| header_re.is_match(&clean_line(line)))?;
    let mut rows: Vec<MenuRow> = Vec::new();
    for (offset, line) in lines[header_index + 1..].iter().enumerate() {
        let index = header_index + 1 + offset;
        let cleaned = clean_line(line);
        if let Some(caps) = legacy_row_re.captures(&cleaned) {
            rows.push(MenuRow {
                label: caps.get(2)?.as_str().to_string(),
                selected: caps.get(1).is_some(),
                checked: false,
                description: None,
                line_index: index,
            });
        }
    }
    if rows.len() != 2 || rows.iter().filter(|r| r.selected).count() != 1 {
        return None;
    }
    let title = clean_line(&lines[header_index]);
    let body_str = lines[header_index + 1..rows[0].line_index]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let selected_index = rows.iter().position(|r| r.selected)? as isize;
    let menu_labels: Vec<String> = rows.iter().map(|r| r.label.clone()).collect();
    let options: Vec<PromptDraftOption> = rows
        .into_iter()
        .map(|r| PromptDraftOption::new(CardWords::Plain(r.label), None))
        .collect();

    Some(finish_prompt(
        "omp",
        PromptDraft {
            kind: PromptKind::Approval,
            title: CardWords::Plain(title.clone()),
            question: CardWords::Plain(title),
            body: if body_str.is_empty() {
                None
            } else {
                Some(CardWords::Plain(body_str))
            },
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "omp-approval".to_string(),
            menu_labels,
            selected_index,
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

// ---------------------------------------------------------------------------
// omp model picker
// ---------------------------------------------------------------------------

struct OmpModelRow {
    label: String,
    cursor: bool,
    current: bool,
    over_context: Option<String>,
}

struct OmpModelList {
    rows: Vec<OmpModelRow>,
    more: bool,
}

fn omp_model_picker(lines: &[String]) -> Option<OmpModelList> {
    static TOP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static STATUS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SEARCH_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static HINT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BOTTOM_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static OVER_CONTEXT_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let top_re = cached_regex(&TOP_RE, r"^╭─ Switch Model ─")?;
    let status_re = cached_regex(&STATUS_RE, r"^Session-only switch\b")?;
    let search_re = cached_regex(&SEARCH_RE, r"^\S+ >(?: .*)?$")?;
    let hint_re = cached_regex(
        &HINT_RE,
        r"^\S+ models · \S+ use for this session(?: ·|…|$)",
    )?;
    let bottom_re = cached_regex(&BOTTOM_RE, r"^╰─+╯$")?;
    let row_re = cached_regex(&ROW_RE, r"^(❯ )?(\S+/\S+)( ●)?(?: |$)")?;
    let over_context_re = cached_regex(&OVER_CONTEXT_RE, r"⦸ context>(\S+)")?;

    let bottom = find_last_index(lines, |line, _| !is_js_blank(line))?;
    if bottom < 5 || !bottom_re.is_match(js_trim(&lines[bottom])) {
        return None;
    }
    let hint = bottom - 1;
    if !hint_re.is_match(&clean_line(&lines[hint])) {
        return None;
    }
    let top = find_last_index(&lines[..hint], |line, _| top_re.is_match(js_trim(line)))?;
    if !status_re.is_match(&clean_line(lines.get(top + 1).map_or("", String::as_str)))
        || !search_re.is_match(&clean_line(lines.get(top + 2).map_or("", String::as_str)))
    {
        return None;
    }
    let win_start = top + 4;
    let win_end = hint.checked_sub(3)?;
    if win_start >= win_end
        || !clean_line(&lines[top + 3]).is_empty()
        || !clean_line(&lines[win_end]).is_empty()
    {
        return None;
    }

    let mut rows: Vec<OmpModelRow> = Vec::new();
    let mut more = false;
    let mut padding = false;
    for raw in &lines[win_start..win_end] {
        let shown = clean_line(raw);
        let stripped_sb = shown
            .strip_suffix('█')
            .or_else(|| shown.strip_suffix('│'))
            .unwrap_or(&shown);
        let line = js_trim_end(stripped_sb);
        if line != shown {
            more = true;
        }
        if line.is_empty() {
            padding = true;
            continue;
        }
        if padding {
            return None;
        }
        if is_divider(line) {
            continue;
        }
        let caps = row_re.captures(line)?;
        let over_context = over_context_re
            .captures(line)
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
        rows.push(OmpModelRow {
            label: caps.get(2)?.as_str().to_string(),
            cursor: caps.get(1).is_some(),
            current: caps.get(3).is_some(),
            over_context,
        });
    }
    if rows.iter().filter(|r| r.cursor).count() == 1 {
        Some(OmpModelList { rows, more })
    } else {
        None
    }
}

pub fn parse_omp_model(screen: &str) -> Option<ParsedPrompt> {
    let list = omp_model_picker(&plain_lines(screen, false))?;
    let labels: Vec<String> = list.rows.iter().map(|r| r.label.clone()).collect();
    let current = list.rows.iter().find(|r| r.current);
    let asked = match current {
        Some(c) => own_vars(
            "Select model for this session (currently {model})",
            vec![("model", CardTextVar::Str(c.label.clone()))],
        ),
        None => own("Select model for this session"),
    };
    let question = if list.more {
        CardWords::Owned(own_vars(
            "{question}. More models are listed in the terminal.",
            vec![("question", CardTextVar::Text(asked))],
        ))
    } else {
        CardWords::Owned(asked)
    };
    let selected_index = list.rows.iter().position(|r| r.cursor)? as isize;
    let options: Vec<PromptDraftOption> = list
        .rows
        .into_iter()
        .map(|row| {
            let description = row.over_context.map(|ctx| {
                CardWords::Owned(own_vars(
                    "The conversation is over its {context} context: omp compacts it first",
                    vec![("context", CardTextVar::Str(ctx))],
                ))
            });
            PromptDraftOption::new(CardWords::Plain(row.label), description)
        })
        .collect();

    Some(finish_prompt(
        "omp",
        PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Plain(String::new()),
            question,
            body: None,
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "omp-model".to_string(),
            menu_labels: labels,
            selected_index,
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

// ---------------------------------------------------------------------------
// omp /handoff
// ---------------------------------------------------------------------------

pub fn parse_omp_handoff(screen: &str) -> Option<ParsedPrompt> {
    static HANDOFF_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let handoff_re = cached_regex(
        &HANDOFF_RE,
        r"(?i)^\S\s+(Generating handoff…)\s+\((?:⎋|esc|escape)\s+to cancel\)$",
    )?;

    let lines: Vec<String> = plain_lines(screen, false)
        .into_iter()
        .map(|l| js_trim(&l).to_string())
        .collect();
    let index = find_last_index(&lines, |line, _| handoff_re.is_match(line))?;
    let below: Vec<&str> = lines[index + 1..]
        .iter()
        .map(String::as_str)
        .filter(|l| !l.is_empty())
        .collect();
    if below.len() < 2
        || !below[0].starts_with("π >")
        || !below[1..].iter().all(|l| l.starts_with("╰─"))
    {
        return None;
    }
    let question = handoff_re
        .captures(&lines[index])?
        .get(1)?
        .as_str()
        .to_string();

    Some(finish_prompt(
        "omp",
        PromptDraft {
            kind: PromptKind::Menu,
            title: CardWords::Owned(own("Handoff")),
            question: CardWords::Plain(question),
            body: None,
            options: vec![PromptDraftOption::new(own("Cancel"), None)],
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "omp-handoff".to_string(),
            menu_labels: vec!["Cancel".to_string()],
            selected_index: 0,
            reject_with_escape_index: Some(0),
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

// ---------------------------------------------------------------------------
// Reader registry & live-tail helpers for omp
// ---------------------------------------------------------------------------

pub fn readers() -> Vec<DialogReader> {
    vec![
        dialog_reader(
            "omp-question",
            &["omp"],
            10,
            |screen, _| parse_omp_question(screen),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "omp-submit",
            &["omp"],
            20,
            |screen, _| parse_omp_submit(screen),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "omp-approval",
            &["omp"],
            30,
            |screen, _| parse_omp_approval(screen),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "omp-model",
            &["omp"],
            40,
            |screen, _| parse_omp_model(screen),
            DialogReaderOptions {
                reread: Some(RereadMode::EachMove),
                interaction: Some(menu_picker_interaction(parse_omp_model)),
                ..Default::default()
            },
        ),
        dialog_reader(
            "omp-handoff",
            &["omp"],
            40,
            |screen, _| parse_omp_handoff(screen),
            DialogReaderOptions {
                reread: Some(RereadMode::BeforeCommit),
                ..Default::default()
            },
        ),
    ]
}

fn without_omp_status_row<'a>(visible: &'a [String], clean_lines: &[String]) -> &'a [String] {
    static STATUS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BOTTOM_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(status_re) = cached_regex(&STATUS_RE, r"^(?:[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏] \S+|π) · ")
    else {
        return visible;
    };
    let Some(bottom_re) = cached_regex(&BOTTOM_RE, r"^╰─+╯$") else {
        return visible;
    };
    let Some(end) = find_last_index(clean_lines, |line, _| !line.is_empty()) else {
        return visible;
    };
    let border = if end >= 1 && clean_lines[end - 1].is_empty() {
        end.checked_sub(2)
    } else {
        end.checked_sub(1)
    };
    let Some(border) = border else {
        return visible;
    };
    if border < 1
        || !status_re.is_match(&clean_lines[end])
        || !bottom_re.is_match(&clean_lines[border])
        || visible.len() < 2
        || clean_lines[border - 1] != visible[visible.len() - 2]
    {
        return visible;
    }
    &visible[..visible.len() - 1]
}

/// Live-tail check for omp responders (matching `server/dialogs/live.ts:promptTailIsActive`).
pub fn omp_prompt_tail_is_active(prompt: &ParsedPrompt, screen: &str) -> bool {
    static LEGACY_APPROVAL_TAIL_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let clean_lines: Vec<String> = strip_ansi(screen)
        .split('\n')
        .map(|l| clean_line(l.strip_suffix('\r').unwrap_or(l)))
        .collect();
    let visible: Vec<String> = clean_lines
        .iter()
        .filter(|line| !line.is_empty() && !is_divider(line))
        .cloned()
        .collect();
    let shown: &[String] = if prompt.responder == "omp-question" || prompt.responder == "omp-submit"
    {
        without_omp_status_row(&visible, &clean_lines)
    } else {
        &visible
    };

    let ends = |re: Option<&Regex>| -> bool {
        let Some(re) = re else {
            return false;
        };
        [1usize, 2, 3].iter().any(|&span| {
            let start = shown.len().saturating_sub(span);
            let joined = shown[start..].join(" ");
            if !re.is_match(&joined) {
                return false;
            }
            if span == 1 {
                return true;
            }
            let prev_end = shown.len().saturating_sub(1);
            let prev_joined = shown[start..prev_end].join(" ");
            !re.is_match(&prev_joined)
        })
    };

    match prompt.responder.as_str() {
        "omp-question" => {
            ends(omp_single_hint_re())
                || ends(omp_clipped_single_hint_re())
                || ends(omp_single_clipped_hint_re())
                || ends(omp_multi_hint_re())
                || ends(omp_multi_clipped_hint_re())
        }
        "omp-submit" => ends(omp_review_hint_re()),
        "omp-approval" => {
            omp_approval_panel_shown(screen)
                || ends(cached_regex(
                    &LEGACY_APPROVAL_TAIL_RE,
                    r"(?i)^(?:[›>❯•]\s*)?(?:Approve|Deny)$|esc.*cancel",
                ))
        }
        "omp-model" | "omp-handoff" => true,
        _ => false,
    }
}

/// Runs all omp readers in priority order and verifies `omp_prompt_tail_is_active`.
pub fn parse_omp_prompt(screen: &str) -> Option<ParsedPrompt> {
    let ctx = ReaderContext {
        agent: "omp".to_string(),
        omo_ask: None,
        omo_trusted: true,
        omo_open: Vec::new(),
        sent: None,
        working: false,
    };
    for reader in readers() {
        if let Some(candidate) = reader.parse(screen, &ctx)
            && omp_prompt_tail_is_active(&candidate, screen)
        {
            return Some(candidate);
        }
    }
    None
}

/// Answer input for `omp_answer_keys` (matching `server/prompt.ts:answerKeys` for omp prompts).
#[derive(Debug, Clone, Default)]
pub struct OmpAnswerInput {
    pub option_index: Option<usize>,
    pub option_indices: Option<Vec<usize>>,
    pub custom_text: Option<String>,
}

/// Computes key steps to answer an omp `ParsedPrompt` (matching `server/prompt.ts:answerKeys`).
pub fn omp_answer_keys(
    parsed: &ParsedPrompt,
    answer: &OmpAnswerInput,
) -> Result<Vec<AnswerStep>, String> {
    let supplied = usize::from(answer.option_index.is_some())
        + usize::from(answer.option_indices.is_some())
        + usize::from(answer.custom_text.is_some());
    if supplied != 1 {
        return Err("Exactly one answer is required.".to_string());
    }

    if let Some(ref custom_text) = answer.custom_text {
        let text = js_trim(custom_text);
        if text.is_empty() || parsed.custom_menu_index.is_none() || parsed.prompt.multi_select {
            return Err("This prompt does not accept a custom answer.".to_string());
        }
        if let Some(ref custom_steps) = parsed.custom_steps {
            return Ok(custom_steps(text, None));
        }
        let custom_idx = parsed.custom_menu_index.unwrap_or(0);
        let mut navigation = navigation_keys(custom_idx as isize - parsed.selected_index);
        navigation.push(key::ENTER.to_string());
        let mut steps = key_steps(&navigation);
        steps.push(AnswerStep::text(text));
        steps.extend(key_steps(&[key::ENTER.to_string()]));
        return Ok(steps);
    }

    if let Some(ref option_indices) = answer.option_indices {
        if !parsed.prompt.multi_select || option_indices.is_empty() {
            return Err("This prompt requires one or more selections.".to_string());
        }
        let mut seen = HashSet::new();
        let mut choices = Vec::new();
        for &idx in option_indices {
            if idx >= parsed.prompt.options.len() {
                return Err("An option index is outside the displayed range.".to_string());
            }
            if seen.insert(idx) {
                choices.push(idx);
            }
        }
        if let Some(ref multi_steps) = parsed.multi_steps {
            return Ok(multi_steps(&choices));
        }
        let desired: HashSet<usize> = choices.into_iter().collect();
        let checked: HashSet<usize> = parsed.checked_option_indices.iter().copied().collect();
        let mut cursor = parsed.selected_index;
        let mut keys: Vec<String> = Vec::new();
        for index in 0..parsed.prompt.options.len() {
            if desired.contains(&index) != checked.contains(&index) {
                keys.extend(navigation_keys(index as isize - cursor));
                keys.push(key::SPACE.to_string());
                cursor = index as isize;
            }
        }
        keys.push(key::TAB.to_string());
        keys.push(key::ENTER.to_string());
        return Ok(key_steps(&keys));
    }

    let Some(index) = answer.option_index else {
        return Err("A valid option index is required.".to_string());
    };
    if index >= parsed.prompt.options.len()
        || parsed.prompt.custom_option_index == Some(index)
        || parsed.prompt.multi_select
    {
        return Err("A valid option index is required.".to_string());
    }
    if let Some(ref option_steps) = parsed.option_steps
        && let Some(steps) = option_steps.get(index)
    {
        return Ok(steps.clone());
    }
    if parsed.reject_with_escape_index == Some(index as isize) {
        return Ok(key_steps(&[key::ESCAPE.to_string()]));
    }
    let mut keys = navigation_keys(index as isize - parsed.selected_index);
    keys.push(key::ENTER.to_string());
    Ok(key_steps(&keys))
}
