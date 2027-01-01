use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::core_compat::shared::{
    AnswerStep, CARD_BODY_MAX, CardWords, DialogReader, HashedOverrides, ListMode, NativeSteps,
    ParsedPrompt, PromptDraft, PromptDraftOption, PromptInternal, PromptKind, RereadMode,
    cached_regex, clean_line, find_last_index, finish_prompt, is_divider, join_wrapped, key,
    key_steps, navigation_keys, own, own_vars, screen_width, selected_re, solid_rule_re,
    strip_ansi, toggle_multi_select_keys, wrapped,
};
use crate::core_compat::start_screen::{agy_tasks_suffix_re, start_screen_metadata};
use crate::core_compat::trust::{FolderTrust, TrustResponder, folder_trust_prompt, trust_rows};
use crate::js_blank::js_trim;

pub const AGY_ASK_HINT_PATTERN: &str = r"(?i)↑/↓\s+Navigate\b[\s\S]*?\benter\s+(?:Submit(?:\s+All)?|Select|Write-in)\b[\s\S]*?\besc\s+Skip\b";

pub const AGY_APPROVAL_HINT_PATTERN: &str = r"(?i)↑/↓\s+Navigate\b[\s\S]*?(?:\btab\s+Amend\b|\bctrl\+g\s+edit/expand\b|\benter\s+(?:Confirm|Select)\b|\bf\s+full\s+diff\b)";

pub fn agy_ask_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, AGY_ASK_HINT_PATTERN)
}

pub fn agy_approval_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, AGY_APPROVAL_HINT_PATTERN)
}

fn agy_approval_hint_whole_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?i)^↑/↓\s+Navigate(?:\s*·\s*(?:tab\s+Amend|ctrl\+g\s+edit/expand(?:\s+command)?|enter\s+(?:Confirm|Select)|f\s+full\s+diff|ctrl\+r\s+Review))+$",
    )
}

fn agy_edit_tip_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^shift\+tab to auto-approve file edits$")
}

fn agy_approval_command_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)\btab\s+Amend\b|\bctrl\+g\s+edit/expand\b")
}

fn agy_hidden_lines_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^⋯\s*\(\d+\s+lines?\s+hidden\)$")
}

fn agy_requesting_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^Requesting permission for:$")
}

fn agy_write_in_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)\benter\s+Submit(?:\s+All)?\s*·\s*esc\s+Back\b")
}

fn agy_footer_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^(?:esc to cancel {2,}| {20,})(?:[a-z][A-Za-z0-9_-]* · )?[\p{L}\p{N}][\p{L}\p{N} ._()+/-]* · [a-z-]+ *$",
    )
}

fn agy_esc_cancel_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^esc to cancel *$")
}

fn agy_question_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^Question\s+(\d+)/(\d+):\s*(.+)$")
}

fn agy_question_lead_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^Question\s+\d+/\d+:\s*")
}

fn agy_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^\s*([▸❯›>])?\s*(\d+)\.\s+(.+)$")
}

fn agy_status_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^(?:\? for shortcuts|esc to cancel)\b|^[\p{L}\p{N}][\p{L}\p{N} ._()+/-]* · [a-z-]+(?: · \d+ tasks?\(s\) · /tasks)?$",
    )
}

fn agy_box_prompt_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^>(?:\s|$)")
}

fn agy_checkbox_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^\[([xX ])\]\s+(.*)$")
}

fn agy_check_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^✓\s+(.*)$")
}

fn agy_write_in_gt_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^\s*> ?")
}

fn agy_two_space_non_ws_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^ {2}\S")
}

fn agy_space_toggle_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)\bspace\s+Toggle\b")
}

fn agy_back_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)←\s+Back\b")
}

fn agy_next_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)→\s+Next\b")
}

fn agy_full_diff_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)\bf\s+full\s+diff\b")
}

fn agy_file_path_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:/|~/|[A-Za-z]:[\\/])\S")
}

fn agy_trust_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^↑/↓\s+Navigate\s*·\s*enter\s+Confirm$")
}

fn agy_trust_hint_start_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^↑/↓\s+Navigate\b")
}

fn agy_trust_question_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^Do you trust\b")
}

fn agy_header_bullet_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^[>●○▸❯›]")
}

const AGY_WRITE_IN: &str = "Write-in...";

fn split_stripped_lines(screen: &str) -> Vec<String> {
    let stripped = strip_ansi(screen);
    stripped
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect()
}

fn agy_footer_matches(below_line: &str) -> bool {
    let stripped = strip_ansi(below_line);
    let row = match agy_tasks_suffix_re() {
        Some(re) => re.replace(&stripped, "").into_owned(),
        None => stripped,
    };
    if agy_esc_cancel_re().is_some_and(|re| re.is_match(&row)) {
        return true;
    }
    agy_footer_re().is_some_and(|re| re.is_match(&row))
        && start_screen_metadata("agy-transcript", &row)
            .model
            .is_some()
}

fn agy_hint_ends_screen(
    lines: &[String],
    hint_index: usize,
    hint: &Regex,
    rows: Option<usize>,
) -> bool {
    let span = rows.unwrap_or_else(|| {
        [1usize, 2, 3]
            .into_iter()
            .find(|&count| {
                let end = (hint_index + count).min(lines.len());
                hint.is_match(&lines[hint_index..end].join(" "))
            })
            .unwrap_or(1)
    });
    let after_start = (hint_index + span).min(lines.len());
    let below: Vec<&String> = lines[after_start..]
        .iter()
        .filter(|line| !clean_line(line).is_empty())
        .collect();
    if below.is_empty() {
        return true;
    }
    if below.len() != 1 {
        return false;
    }
    agy_footer_matches(below[0])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyCardPending {
    Box,
    Ask,
}

impl AgyCardPending {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Box => "box",
            Self::Ask => "ask",
        }
    }
}

pub fn agy_card_pending(screen: &str) -> Option<AgyCardPending> {
    let ask_re = agy_ask_hint_re()?;
    let rule_re = solid_rule_re()?;
    let box_re = agy_box_prompt_re()?;
    let status_re = agy_status_row_re()?;

    let lines = split_stripped_lines(screen);
    if let Some(hint_index) = find_last_index(&lines, |_, index| {
        ask_re.is_match(&wrapped(&lines, index, 3))
    }) && agy_hint_ends_screen(&lines, hint_index, ask_re, None)
    {
        return Some(AgyCardPending::Ask);
    }

    let box_idx = find_last_index(&lines, |line, index| {
        let prev = if index > 0 {
            lines[index - 1].as_str()
        } else {
            ""
        };
        box_re.is_match(js_trim(line)) && rule_re.is_match(&clean_line(prev))
    })?;

    let bottom =
        (box_idx + 1..lines.len()).find(|&idx| rule_re.is_match(&clean_line(&lines[idx])))?;
    let under: Vec<String> = lines[bottom + 1..]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty())
        .collect();

    let last = under.last()?;
    if status_re.is_match(last)
        && under[..under.len() - 1]
            .iter()
            .all(|line| rule_re.is_match(line) || line.starts_with("● "))
    {
        Some(AgyCardPending::Box)
    } else {
        None
    }
}

struct WriteInEditor {
    lines: Vec<String>,
    answer_index: usize,
    readings: Vec<Vec<String>>,
}

fn agy_write_in_editor(screen: &str) -> Option<WriteInEditor> {
    let hint_re = agy_write_in_hint_re()?;
    let gt_re = agy_write_in_gt_re()?;
    let two_space_re = agy_two_space_non_ws_re()?;

    let lines = split_stripped_lines(screen);
    let shown: Vec<String> = lines
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty())
        .collect();
    let tail_start = shown.len().saturating_sub(6);
    let tail = &shown[tail_start..];
    let has_tail_hint = (0..tail.len()).any(|at| {
        let end = (at + 3).min(tail.len());
        hint_re.is_match(&tail[at..end].join(" "))
    });
    if !has_tail_hint {
        return None;
    }

    let hint_index = find_last_index(&lines, |_, index| {
        hint_re.is_match(&wrapped(&lines, index, 3))
    })?;
    if !agy_hint_ends_screen(&lines, hint_index, hint_re, None) {
        return None;
    }

    let answer_index = find_last_index(&lines[..hint_index], |line, _| {
        clean_line(line) == "Your answer:"
    })?;

    let mut rows: Vec<String> = lines[answer_index + 1..hint_index].to_vec();
    while rows.last().is_some_and(|r| r.bytes().all(|b| b == b' ')) {
        rows.pop();
    }

    let mut readings: Vec<Vec<String>> = Vec::new();
    if let Some(first) = rows.first()
        && gt_re.is_match(first)
    {
        let mut r = Vec::with_capacity(rows.len());
        r.push(gt_re.replace(first, "").into_owned());
        r.extend_from_slice(&rows[1..]);
        readings.push(r);
    }
    if rows.iter().all(|row| two_space_re.is_match(row)) {
        readings.push(
            rows.iter()
                .map(|row| row.strip_prefix("  ").unwrap_or(row).to_string())
                .collect(),
        );
    }
    if readings.is_empty() {
        return None;
    }

    for reading in &mut readings {
        if let Some(last) = reading.last_mut() {
            let trimmed = last.trim_end_matches(' ').to_string();
            *last = trimmed;
        }
    }

    Some(WriteInEditor {
        lines,
        answer_index,
        readings,
    })
}

pub fn agy_write_in_waits(screen: &str) -> bool {
    agy_write_in_editor(screen).is_some()
}

fn agy_typed_write_in(text: &str) -> String {
    static LINE_BREAK_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let replaced = match cached_regex(&LINE_BREAK_RE, r"\s*\r?\n\s*") {
        Some(re) => re.replace_all(text, " ").into_owned(),
        None => text.to_string(),
    };
    js_trim(&replaced).to_string()
}

pub fn agy_custom_editor_matches(
    screen: &str,
    expected: &ParsedPrompt,
    checked: &HashSet<usize>,
    answer: &str,
    partial: bool,
) -> bool {
    if expected.responder != "agy-question" || expected.custom_menu_index.is_none() {
        return false;
    }
    let Some(editor) = agy_write_in_editor(screen) else {
        return false;
    };
    let draft = agy_typed_write_in(answer);

    let reads = |rows: &[String]| -> bool {
        let mut positions: HashSet<usize> = HashSet::new();
        positions.insert(0);
        for (index, row) in rows.iter().enumerate() {
            let mut next: HashSet<usize> = HashSet::new();
            for &at in &positions {
                if let Some(slice) = draft.get(at..) {
                    if slice.starts_with(row.as_str()) {
                        next.insert(at + row.len());
                    }
                    if index > 0
                        && let Some(after_space) = slice.strip_prefix(' ')
                        && after_space.starts_with(row.as_str())
                    {
                        next.insert(at + 1 + row.len());
                    }
                }
            }
            if next.is_empty() {
                return false;
            }
            positions = next;
        }
        partial || positions.contains(&draft.len())
    };

    if !editor.readings.iter().any(|r| reads(r)) {
        return false;
    }

    let mut hint_parts = vec!["↑/↓ Navigate"];
    if expected.prompt.can_step_back == Some(true) {
        hint_parts.push("← Back");
    }
    if expected.prompt.can_step_next == Some(true) {
        hint_parts.push("→ Next");
    }
    if expected.prompt.multi_select {
        hint_parts.push("space Toggle");
    }
    hint_parts.push("enter Write-in");
    hint_parts.push("esc Skip");
    let synthetic_hint = hint_parts.join(" · ");

    let mut restored_lines = editor.lines[..editor.answer_index].to_vec();
    restored_lines.push(synthetic_hint);
    let restored = restored_lines.join("\n");
    let parsed = parse_agy_question(&restored);
    let Some(parsed) = parsed else {
        return false;
    };
    agy_same_question(Some(&parsed), expected)
        && expected
            .custom_menu_index
            .is_some_and(|idx| parsed.selected_index == idx as isize)
        && parsed.checked_option_indices.len() == checked.len()
        && parsed
            .checked_option_indices
            .iter()
            .all(|idx| checked.contains(idx))
}

pub fn parse_agy_question(screen: &str) -> Option<ParsedPrompt> {
    let ask_re = agy_ask_hint_re()?;
    let rule_re = solid_rule_re()?;
    let q_re = agy_question_re()?;
    let q_lead_re = agy_question_lead_re()?;
    let row_re = agy_row_re()?;
    let box_re = agy_checkbox_re()?;
    let check_re = agy_check_re()?;
    let toggle_re = agy_space_toggle_re()?;
    let back_re = agy_back_re()?;
    let next_re = agy_next_re()?;

    let lines = split_stripped_lines(screen);
    let shown: Vec<String> = lines
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty())
        .collect();
    let tail_start = shown.len().saturating_sub(6);
    let tail = &shown[tail_start..];
    let has_tail = (0..tail.len()).any(|at| {
        let end = (at + 3).min(tail.len());
        ask_re.is_match(&tail[at..end].join(" "))
    });
    if !has_tail {
        return None;
    }

    let hint_index = find_last_index(&lines, |_, index| {
        ask_re.is_match(&wrapped(&lines, index, 3))
    })?;
    if !agy_hint_ends_screen(&lines, hint_index, ask_re, None) {
        return None;
    }

    let min_header = hint_index.saturating_sub(64);
    let mut header_index: Option<usize> = None;
    if hint_index > 0 {
        for index in (min_header..hint_index).rev() {
            let next_line = lines.get(index + 1).map(String::as_str).unwrap_or("");
            if clean_line(&lines[index]) == "Question" && rule_re.is_match(&clean_line(next_line)) {
                header_index = Some(index);
                break;
            }
        }
    }
    let header_index = header_index?;

    let mut question_start = header_index + 2;
    while question_start < hint_index && clean_line(&lines[question_start]).is_empty() {
        question_start += 1;
    }
    let header_line = lines
        .get(question_start)
        .map(|l| clean_line(l))
        .unwrap_or_default();
    let header_caps = q_re.captures(&header_line)?;
    let n: usize = header_caps.get(1)?.as_str().parse().ok()?;
    let total: usize = header_caps.get(2)?.as_str().parse().ok()?;
    if n < 1 || total < n {
        return None;
    }

    let mut question_end = question_start + 1;
    while question_end < hint_index {
        let raw = strip_ansi(&lines[question_end]);
        let line = clean_line(&raw);
        if line.is_empty() || is_divider(&raw) || row_re.is_match(&raw) {
            break;
        }
        question_end += 1;
    }
    let width = screen_width(&lines);
    let question = join_wrapped(&lines[question_start..question_end], width, Some(q_lead_re));
    if question.is_empty() {
        return None;
    }

    let mut options_start = question_end;
    while options_start < hint_index && clean_line(&lines[options_start]).is_empty() {
        options_start += 1;
    }

    struct RawRow {
        selected: bool,
        is_box: bool,
        checked: bool,
        answered: bool,
        raw_lines: Vec<String>,
    }

    let mut rows: Vec<RawRow> = Vec::new();
    let mut options_end = options_start;
    while options_end < hint_index {
        let raw = strip_ansi(&lines[options_end]);
        let clean = clean_line(&raw);
        if clean.is_empty() {
            break;
        }
        if is_divider(&raw) {
            return None;
        }
        if let Some(caps) = row_re.captures(&raw) {
            let num: usize = caps.get(2)?.as_str().parse().ok()?;
            if num != rows.len() + 1 {
                return None;
            }
            let rest = js_trim(caps.get(3)?.as_str());
            let box_caps = box_re.captures(rest);
            let check_caps = if box_caps.is_some() {
                None
            } else {
                check_re.captures(rest)
            };
            let text_raw = box_caps
                .as_ref()
                .and_then(|c| c.get(2))
                .or_else(|| check_caps.as_ref().and_then(|c| c.get(1)))
                .map(|m| m.as_str())
                .unwrap_or(rest);
            let text = js_trim(text_raw).to_string();
            if text.is_empty() {
                return None;
            }
            let checked = box_caps
                .as_ref()
                .and_then(|c| c.get(1))
                .is_some_and(|m| m.as_str().eq_ignore_ascii_case("x"));
            rows.push(RawRow {
                selected: caps.get(1).is_some(),
                is_box: box_caps.is_some(),
                checked,
                answered: check_caps.is_some(),
                raw_lines: vec![text],
            });
        } else {
            let last = rows.last_mut()?;
            last.raw_lines.push(clean);
        }
        options_end += 1;
    }

    if lines[options_end..hint_index]
        .iter()
        .any(|line| !clean_line(line).is_empty())
    {
        return None;
    }

    struct NamedRow {
        selected: bool,
        is_box: bool,
        checked: bool,
        answered: bool,
        label: String,
    }

    let named_rows: Vec<NamedRow> = rows
        .into_iter()
        .map(|row| NamedRow {
            selected: row.selected,
            is_box: row.is_box,
            checked: row.checked,
            answered: row.answered,
            label: join_wrapped(&row.raw_lines, width, None),
        })
        .collect();

    if named_rows.len() < 2
        || named_rows.iter().any(|row| row.label.is_empty())
        || named_rows.iter().filter(|row| row.selected).count() != 1
    {
        return None;
    }

    let write_in = named_rows.last()?;
    if write_in.label != AGY_WRITE_IN || write_in.is_box || write_in.answered {
        return None;
    }

    let choices = &named_rows[..named_rows.len() - 1];
    let hint = wrapped(&lines, hint_index, 3);
    let multi = choices.iter().all(|row| row.is_box);
    if !multi && choices.iter().any(|row| row.is_box) {
        return None;
    }
    if multi != toggle_re.is_match(&hint) {
        return None;
    }

    let selected_index = named_rows.iter().position(|row| row.selected)?;
    let checked: Vec<usize> = choices
        .iter()
        .enumerate()
        .filter_map(|(i, row)| if row.checked { Some(i) } else { None })
        .collect();
    let answered_index = if !multi {
        choices.iter().position(|row| row.answered)
    } else {
        None
    };

    let at = n - 1;
    let back = total > 1 && at > 0 && back_re.is_match(&hint);
    let next = total > 1 && at < total - 1 && next_re.is_match(&hint);
    let navigates = back || next;
    let title = if total > 1 {
        own_vars(
            "Question {n} of {total}",
            vec![
                ("n", n.to_string().into()),
                ("total", total.to_string().into()),
            ],
        )
    } else {
        own("Question")
    };

    let choices_len = choices.len();
    let draft = PromptDraft {
        kind: PromptKind::Question,
        title: CardWords::Owned(title),
        question: CardWords::from(question),
        body: None,
        options: choices
            .iter()
            .map(|row| PromptDraftOption::new(row.label.clone(), None))
            .collect(),
        multi_select: multi,
        checks_with_text: if multi { Some(true) } else { None },
        custom_option_index: Some(choices_len),
        default_option_index: answered_index,
        default_option_indices: if !checked.is_empty() {
            Some(checked.clone())
        } else {
            None
        },
        can_step_back: if back { Some(true) } else { None },
        can_step_next: if next { Some(true) } else { None },
        ..Default::default()
    };

    let checked_for_custom = checked.clone();
    let custom_steps = Arc::new(move |text: &str, picked: Option<&[usize]>| {
        let normalized = agy_typed_write_in(text);
        let (mut keys, cursor) = if multi && let Some(picked_slice) = picked {
            toggle_multi_select_keys(
                choices_len,
                selected_index,
                &checked_for_custom,
                picked_slice,
            )
        } else {
            (Vec::new(), selected_index)
        };
        keys.extend(navigation_keys(choices_len as isize - cursor as isize));
        keys.push(key::ENTER.to_string());
        let mut steps = key_steps(&keys);
        steps.push(AnswerStep::text(normalized));
        steps.extend(key_steps(&[key::ENTER.to_string()]));
        steps
    })
        as Arc<dyn Fn(&str, Option<&[usize]>) -> Vec<AnswerStep> + Send + Sync>;

    let checked_for_multi = checked.clone();
    let multi_steps = if multi {
        Some(Arc::new(move |picked: &[usize]| {
            let (mut keys, cursor) =
                toggle_multi_select_keys(choices_len, selected_index, &checked_for_multi, picked);
            if cursor == choices_len {
                keys.push(key::UP.to_string());
            }
            keys.push(key::ENTER.to_string());
            key_steps(&keys)
        })
            as Arc<dyn Fn(&[usize]) -> Vec<AnswerStep> + Send + Sync>)
    } else {
        None
    };

    let internal = PromptInternal {
        native_steps: if navigates {
            Some(NativeSteps {
                identity: format!("agy:{total}"),
                index: at,
                count: total,
                next: key::RIGHT.to_string(),
                previous: key::LEFT.to_string(),
            })
        } else {
            None
        },
        responder: "agy-question".to_string(),
        menu_labels: named_rows.iter().map(|r| r.label.clone()).collect(),
        selected_index: selected_index as isize,
        checked_option_indices: checked,
        custom_menu_index: Some(choices_len),
        reject_with_escape_index: None,
        custom_steps: Some(custom_steps),
        multi_steps,
        ..Default::default()
    };

    let hashed = HashedOverrides {
        can_step_back: Some(None),
        can_step_next: Some(None),
        default_option_index: Some(None),
        ..Default::default()
    };

    let mut hashed_same = hashed.clone();
    hashed_same.default_option_indices = Some(None);

    let same_id = finish_prompt("agy", draft.clone(), internal.clone(), hashed_same)
        .prompt
        .id;
    let mut parsed = finish_prompt("agy", draft, internal, hashed);
    parsed.agy_question_id = Some(same_id);
    Some(parsed)
}

pub fn agy_same_question(shown: Option<&ParsedPrompt>, expected: &ParsedPrompt) -> bool {
    let Some(shown_id) = shown.and_then(|p| p.agy_question_id.as_deref()) else {
        return false;
    };
    expected.agy_question_id.as_deref() == Some(shown_id)
}

struct ParsedAgyApproval {
    title: String,
    question: String,
    body: String,
    labels: Vec<String>,
    selected_index: usize,
    truncated: bool,
}

fn agy_approval_hint_index(lines: &[String]) -> Option<usize> {
    let approval_re = agy_approval_hint_re()?;
    let ask_re = agy_ask_hint_re()?;
    let whole_re = agy_approval_hint_whole_re()?;

    let shown: Vec<String> = lines
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty())
        .collect();
    let tail_start = shown.len().saturating_sub(6);
    let tail = &shown[tail_start..];
    let has_tail = (0..tail.len()).any(|at| {
        let end = (at + 3).min(tail.len());
        approval_re.is_match(&tail[at..end].join(" "))
    });
    if !has_tail {
        return None;
    }

    let hint_index = find_last_index(lines, |_, index| {
        approval_re.is_match(&wrapped(lines, index, 3))
    })?;
    if ask_re.is_match(&wrapped(lines, hint_index, 3)) {
        return None;
    }

    let span = [3usize, 2, 1].into_iter().find(|&rows| {
        if hint_index + rows > lines.len() {
            return false;
        }
        let joined = lines[hint_index..hint_index + rows]
            .iter()
            .map(|l| clean_line(l))
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        whole_re.is_match(&joined)
    })?;

    let below: Vec<&String> = lines[hint_index + span..]
        .iter()
        .filter(|line| !clean_line(line).is_empty())
        .collect();
    if below.is_empty() {
        return Some(hint_index);
    }
    if below.len() != 1 {
        return None;
    }
    if agy_footer_matches(below[0]) {
        Some(hint_index)
    } else {
        None
    }
}

fn find_agy_approval_header(lines: &[String], hint_index: usize) -> Option<usize> {
    let rule_re = solid_rule_re()?;
    let bullet_re = agy_header_bullet_re()?;
    if hint_index == 0 {
        return None;
    }
    for index in (0..hint_index).rev() {
        let title = clean_line(&lines[index]);
        if title.is_empty()
            || title == "Question"
            || title.encode_utf16().count() > 64
            || bullet_re.is_match(&title)
            || is_divider(&lines[index])
        {
            continue;
        }
        let next = lines.get(index + 1).map(String::as_str).unwrap_or("");
        if rule_re.is_match(&clean_line(next)) {
            return Some(index);
        }
    }
    None
}

struct CutFileDialog {
    title: &'static str,
    whole: bool,
}

fn agy_cut_file_dialog(lines: &[String]) -> Option<CutFileDialog> {
    let hint_index = agy_approval_hint_index(lines)?;
    if find_agy_approval_header(lines, hint_index).is_some()
        || !agy_full_diff_re()?.is_match(&wrapped(lines, hint_index, 3))
    {
        return None;
    }
    let path_re = agy_file_path_re()?;
    for index in (0..hint_index).rev() {
        let cleaned = clean_line(&lines[index]);
        let title = if cleaned == "Allow creation of this file?" {
            Some("Create file")
        } else if cleaned == "Accept this file edit?" {
            Some("Pending edit")
        } else {
            None
        };
        let Some(title) = title else {
            continue;
        };
        let top = lines[..index]
            .iter()
            .map(|l| clean_line(l))
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        return Some(CutFileDialog {
            title,
            whole: path_re.is_match(&top),
        });
    }
    None
}

fn restore_agy_file_header(screen: &str) -> String {
    let lines = split_stripped_lines(screen);
    if let Some(cut) = agy_cut_file_dialog(&lines)
        && cut.whole
    {
        let rule = "─".repeat(40);
        return format!("{}\n{}\n{}", cut.title, rule, screen);
    }
    screen.to_string()
}

fn read_agy_approval(shown: &str) -> Option<ParsedAgyApproval> {
    let row_re = agy_row_re()?;
    let box_re = agy_checkbox_re()?;
    let edit_tip_re = agy_edit_tip_re()?;
    let requesting_re = agy_requesting_re()?;
    let hidden_re = agy_hidden_lines_re()?;

    let screen = restore_agy_file_header(shown);
    let lines = split_stripped_lines(&screen);
    let hint_index = agy_approval_hint_index(&lines)?;
    let header_index = find_agy_approval_header(&lines, hint_index)?;
    let title = clean_line(&lines[header_index]);

    let mut options_end = hint_index.checked_sub(1)?;
    while options_end > header_index + 1 && clean_line(&lines[options_end]).is_empty() {
        options_end -= 1;
    }
    if options_end <= header_index + 1 {
        return None;
    }

    let mut first_option_index: Option<usize> = None;
    for index in (header_index + 2..=options_end).rev() {
        let raw = strip_ansi(&lines[index]);
        if is_divider(&raw) {
            break;
        }
        if let Some(caps) = row_re.captures(&raw)
            && caps.get(2).and_then(|m| m.as_str().parse::<usize>().ok()) == Some(1)
        {
            first_option_index = Some(index);
            break;
        }
    }
    let first_option_index = first_option_index?;

    struct RawApprovalRow {
        selected: bool,
        raw_lines: Vec<String>,
    }

    let mut rows: Vec<RawApprovalRow> = Vec::new();
    for line in &lines[first_option_index..=options_end] {
        let raw = strip_ansi(line);
        let clean = clean_line(&raw);
        if clean.is_empty() || is_divider(&raw) {
            return None;
        }
        if let Some(caps) = row_re.captures(&raw) {
            let num: usize = caps.get(2)?.as_str().parse().ok()?;
            if num != rows.len() + 1 {
                return None;
            }
            let rest = js_trim(caps.get(3)?.as_str());
            if rest.is_empty() || box_re.is_match(rest) {
                return None;
            }
            rows.push(RawApprovalRow {
                selected: caps.get(1).is_some(),
                raw_lines: vec![rest.to_string()],
            });
        } else {
            let last = rows.last_mut()?;
            last.raw_lines.push(clean);
        }
    }

    let width = screen_width(&lines);
    let named_rows: Vec<(bool, String)> = rows
        .into_iter()
        .map(|row| (row.selected, join_wrapped(&row.raw_lines, width, None)))
        .collect();
    if named_rows.len() < 2
        || named_rows.len() > 9
        || named_rows.iter().any(|(_, label)| label.is_empty())
        || named_rows.iter().filter(|(sel, _)| *sel).count() != 1
    {
        return None;
    }
    if named_rows.last().map(|(_, l)| l.as_str()) == Some(AGY_WRITE_IN) {
        return None;
    }

    let mut question_index = first_option_index.checked_sub(1)?;
    while question_index > header_index + 1 && clean_line(&lines[question_index]).is_empty() {
        question_index -= 1;
    }
    if question_index <= header_index + 1 {
        return None;
    }
    let question = clean_line(&lines[question_index]);
    if !question.ends_with('?') {
        return None;
    }

    let shown_body: Vec<String> = lines[header_index + 2..question_index]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty())
        .collect();
    let raw_body_lines: &[String] = if title == "Pending edit"
        && shown_body
            .last()
            .is_some_and(|last| edit_tip_re.is_match(last))
    {
        &shown_body[..shown_body.len() - 1]
    } else {
        &shown_body
    };
    if raw_body_lines.is_empty() {
        return None;
    }

    let requesting: Vec<usize> = lines[..question_index]
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            if requesting_re.is_match(&clean_line(line)) {
                Some(idx)
            } else {
                None
            }
        })
        .collect();
    let body_start = requesting
        .first()
        .copied()
        .map_or(header_index, |r| header_index.min(r));
    let truncated = requesting.len() > 1
        || (requesting.len() == 1 && requesting[0] < header_index)
        || lines[body_start..question_index]
            .iter()
            .any(|line| hidden_re.is_match(&clean_line(line)));

    let detail_lines = if requesting_re.is_match(&raw_body_lines[0]) && raw_body_lines.len() > 1 {
        &raw_body_lines[1..]
    } else {
        raw_body_lines
    };
    let body = detail_lines.join("\n");
    let selected_index = named_rows.iter().position(|(sel, _)| *sel)?;
    let labels = named_rows.into_iter().map(|(_, l)| l).collect();
    let body_too_long = body.encode_utf16().count() > CARD_BODY_MAX;

    Some(ParsedAgyApproval {
        title,
        question,
        body,
        labels,
        selected_index,
        truncated: truncated || body_too_long,
    })
}

pub fn agy_approval_waits(shown: &str) -> bool {
    let restored = restore_agy_file_header(shown);
    let lines = split_stripped_lines(&restored);
    let Some(hint_index) = agy_approval_hint_index(&lines) else {
        return false;
    };
    find_agy_approval_header(&lines, hint_index).is_some()
        || agy_approval_command_hint_re()
            .is_some_and(|re| re.is_match(&wrapped(&lines, hint_index, 3)))
        || agy_cut_file_dialog(&lines).is_some()
}

pub fn agy_approval_left_to_terminal(screen: &str) -> bool {
    if let Some(parsed) = read_agy_approval(screen) {
        return parsed.truncated;
    }
    let lines = split_stripped_lines(screen);
    if agy_cut_file_dialog(&lines).is_some() {
        return true;
    }
    let Some(hint_index) = agy_approval_hint_index(&lines) else {
        return false;
    };
    let header_index = find_agy_approval_header(&lines, hint_index);
    let start = header_index.map_or(0, |h| h + 2);
    let Some(hidden_re) = agy_hidden_lines_re() else {
        return false;
    };
    lines[start..hint_index]
        .iter()
        .any(|line| hidden_re.is_match(&clean_line(line)))
}

pub fn parse_agy_approval(screen: &str) -> Option<ParsedPrompt> {
    let parsed = read_agy_approval(screen)?;
    if parsed.truncated {
        return None;
    }
    Some(finish_prompt(
        "agy",
        PromptDraft {
            kind: PromptKind::Approval,
            title: CardWords::from(parsed.title),
            question: CardWords::from(parsed.question),
            body: Some(CardWords::from(parsed.body)),
            options: parsed
                .labels
                .iter()
                .map(|label| PromptDraftOption::new(label.clone(), None))
                .collect(),
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "agy-approval".to_string(),
            menu_labels: parsed.labels,
            selected_index: parsed.selected_index as isize,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

pub fn parse_agy_trust(screen: &str) -> Option<ParsedPrompt> {
    let trust_hint_re = agy_trust_hint_re()?;
    let trust_hint_start_re = agy_trust_hint_start_re()?;
    let trust_question_re = agy_trust_question_re()?;
    let sel_re = selected_re()?;

    let lines = split_stripped_lines(screen);
    let hint_index = find_last_index(&lines, |line, _| {
        trust_hint_start_re.is_match(&clean_line(line))
    })?;
    let first = clean_line(&lines[hint_index]);
    let second = lines
        .get(hint_index + 1)
        .map(|l| clean_line(l))
        .unwrap_or_default();
    let hint_rows = if trust_hint_re.is_match(&first) {
        1
    } else if [" ", ""]
        .into_iter()
        .any(|glue| trust_hint_re.is_match(&format!("{first}{glue}{second}")))
    {
        2
    } else {
        0
    };
    if hint_rows == 0 || !agy_hint_ends_screen(&lines, hint_index, trust_hint_re, Some(hint_rows)) {
        return None;
    }

    let mut end = hint_index.checked_sub(1)?;
    while clean_line(&lines[end]).is_empty() {
        end = end.checked_sub(1)?;
    }
    let mut start = end;
    while start > 0 && !clean_line(&lines[start - 1]).is_empty() {
        start -= 1;
    }

    let rows: Vec<String> = lines[start..=end].iter().map(|l| clean_line(l)).collect();
    let stripped_rows: Vec<String> = rows
        .iter()
        .map(|row| sel_re.replace(row, "").into_owned())
        .collect();
    let named = trust_rows(&stripped_rows)?;
    let selected_indices: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| if sel_re.is_match(row) { Some(i) } else { None })
        .collect();
    if selected_indices.len() != 1 {
        return None;
    }
    let selected_index = selected_indices[0];

    let question_index = find_last_index(&lines[..start], |line, _| {
        trust_question_re.is_match(&clean_line(line))
    })?;
    let mut question_end = question_index;
    while question_end + 1 < start && !clean_line(&lines[question_end + 1]).is_empty() {
        question_end += 1;
    }
    let header_index = find_last_index(&lines[..question_index], |line, _| {
        clean_line(line) == "Accessing workspace:"
    })?;
    if !clean_line(&lines[question_end]).ends_with('?') {
        return None;
    }

    let folder = lines[header_index + 1..question_index]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let note = join_wrapped(&lines[question_end + 1..start], screen_width(&lines), None);
    if folder.is_empty() || note.is_empty() {
        return None;
    }

    Some(folder_trust_prompt(
        "agy",
        TrustResponder::AgyTrust,
        &FolderTrust {
            folder,
            note,
            labels: named.labels,
            trust_index: named.trust_index,
            selected_index,
        },
    ))
}

pub fn readers() -> Vec<DialogReader> {
    vec![
        DialogReader {
            id: "agy-question".to_string(),
            agents: vec!["agy".to_string()],
            priority: 10,
            kind: None,
            echo_of: None,
            chrome_start: None,
            parse_fn: Arc::new(|screen, _| parse_agy_question(screen)),
            reread: RereadMode::None,
            list: ListMode::None,
            interaction_fn: None,
        },
        DialogReader {
            id: "agy-approval".to_string(),
            agents: vec!["agy".to_string()],
            priority: 10,
            kind: None,
            echo_of: None,
            chrome_start: None,
            parse_fn: Arc::new(|screen, _| parse_agy_approval(screen)),
            reread: RereadMode::None,
            list: ListMode::None,
            interaction_fn: None,
        },
        DialogReader {
            id: "agy-trust".to_string(),
            agents: vec!["agy".to_string()],
            priority: 10,
            kind: None,
            echo_of: None,
            chrome_start: None,
            parse_fn: Arc::new(|screen, _| parse_agy_trust(screen)),
            reread: RereadMode::BeforeCommit,
            list: ListMode::None,
            interaction_fn: None,
        },
    ]
}
