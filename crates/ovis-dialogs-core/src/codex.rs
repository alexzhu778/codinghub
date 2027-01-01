use std::sync::OnceLock;

use regex::Regex;

use crate::shared::{
    AnswerStep, CardTextVar, DialogReader, DialogReaderOptions, HashedOverrides, ListMode,
    NativeSteps, ParsedPrompt, PromptDraft, PromptDraftOption, PromptInternal, PromptKind,
    QueuedState, RereadMode, cached_regex, char_slice_from, clean_line, dialog_reader,
    display_width, find_last_index, finish_prompt, first_non_ws_char_index, is_divider, key,
    key_steps, list_names, list_rows, menu_rows, navigation_keys, nearest_question, normalize_text,
    numbered_option_re, own, own_vars, parse_numbered_rows, plain_lines, sequential_rows,
    steps_picker_interaction, wrapped,
};

pub const CODEX_ASK_HINT_PATTERN: &str =
    r"(?i)tab to add notes.*enter to submit (?:answer|all).*esc to interrupt";
pub const CODEX_ASYNC_ASK_HINT_PATTERN: &str =
    r"(?i)(?:enter|return).*submit.*(?:ctrl\s*\+\s*\]|skip)";
pub const CODEX_CONTINUE_HINT_PATTERN: &str =
    r"(?i)press\s+enter\s+to\s+continue|^\s*enter\s+continue\s*·\s*esc\s+skip\s*$";
pub const CODEX_QUEUE_HEADER_PATTERN: &str = r"^(?:•\s*)?Queued follow-up inputs$";

const CODEX_QUEUE_POSITION_PATTERN: &str = r"^(\d+) of (\d+)$";
const CODEX_NAVIGATE_PATTERN: &str = r"←/→ to navigate questions";
const CODEX_MODEL_OPEN_HINT_PATTERN: &str = r"(?i)^enter select\s*·\s*esc back$";
const CODEX_MODEL_PICK_HINT_PATTERN: &str =
    r"(?i)^enter (?:default|apply)\s*·\s*s session\s*·\s*esc back$";
const CODEX_MODEL_TITLE_PATTERN: &str =
    r"^(?:Select Model and Effort|Select Reasoning Level for (\S.*)|Advanced Reasoning)$";
const CODEX_MODEL_MORE_ROW_PATTERN: &str = r"^More reasoning(?:…|\.{3})$";
const CODEX_APPROVAL_HEADER_PATTERN: &str = r"(?i)(?:Would you like to (?:run|make|apply|continue|grant)|Allow Codex to|Approve (?:this )?(?:app )?tool call|Do you trust the contents|Trust this folder\?|Enable full access)";
const CODEX_MODEL_ROW_PATTERN: &str = r"^\s*([❯›>])?\s*(\d+)\.\s+(\S.*)$";
const CODEX_MODEL_NOTE_LINES: usize = 2;
const CODEX_MODEL_TAIL_LINES: usize = 30;
const CODEX_LIST_KEY_HINT: &str = r"(?:(?:ctrl|alt|shift|cmd|super)[+-])*(?:enter|return|tab|space|esc|escape|backspace|delete|insert|home|end|pageup|pagedown|up|down|left|right|f\d{1,2}|[a-z0-9])";
const CODEX_TRANSCRIPT_LABEL_COLUMNS: usize = 15;
const CODEX_FOOTER_ROWS: usize = 3;

pub const CODEX_OWN_SCREEN_MESSAGE: &str =
    "Codex has one of its own screens open in the terminal; close it there, then send";

pub fn codex_ask_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, CODEX_ASK_HINT_PATTERN)
}

pub fn codex_async_ask_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, CODEX_ASYNC_ASK_HINT_PATTERN)
}

pub fn codex_continue_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, CODEX_CONTINUE_HINT_PATTERN)
}

pub fn codex_queue_header_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, CODEX_QUEUE_HEADER_PATTERN)
}

pub fn parse_codex_continue_menu(screen: &str) -> Option<ParsedPrompt> {
    let lines = plain_lines(screen, false);
    let hint_re = codex_continue_hint_re()?;
    let hint_index = find_last_index(&lines, |_, index| {
        hint_re.is_match(&wrapped(&lines, index, 3))
    })?;
    let rows = menu_rows(&lines, hint_index.saturating_sub(64), hint_index);
    if !sequential_rows(&rows) || rows.len() < 2 || rows.iter().filter(|r| r.selected).count() != 1
    {
        return None;
    }
    let body_start = rows[0].line_index.saturating_sub(16);
    let body: String = lines[body_start..rows[0].line_index]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty() && !is_divider(l))
        .collect::<Vec<_>>()
        .join("\n");
    let selected_index = rows.iter().position(|r| r.selected)? as isize;
    let menu_labels: Vec<String> = rows.iter().map(|r| r.label.clone()).collect();
    let options: Vec<PromptDraftOption> = rows
        .iter()
        .map(|r| PromptDraftOption::new(r.label.clone(), r.description.clone().map(Into::into)))
        .collect();
    Some(finish_prompt(
        "codex",
        PromptDraft {
            kind: PromptKind::Menu,
            title: "Codex".into(),
            question: own("Choose how to continue").into(),
            body: if body.is_empty() {
                None
            } else {
                Some(body.into())
            },
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "codex-menu".to_string(),
            menu_labels,
            selected_index,
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

pub fn parse_codex_question(screen: &str) -> Option<ParsedPrompt> {
    static NAV_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let lines = plain_lines(screen, false);
    let hint_re = codex_ask_hint_re()?;
    let hint_index = find_last_index(&lines, |_, index| {
        hint_re.is_match(&wrapped(&lines, index, 3))
    })?;
    let can_navigate =
        cached_regex(&NAV_RE, CODEX_NAVIGATE_PATTERN)?.is_match(&wrapped(&lines, hint_index, 3));
    read_codex_question(&lines, hint_index, can_navigate)
}

fn read_codex_question(
    lines: &[String],
    hint_index: usize,
    can_navigate: bool,
) -> Option<ParsedPrompt> {
    static NONE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SPLIT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PROGRESS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let none_re = cached_regex(&NONE_RE, r"(?i)^None of the above\b")?;
    let split_re = cached_regex(&SPLIT_RE, r"\s{2,}")?;
    let progress_re = cached_regex(&PROGRESS_RE, r"^Question (\d+)/(\d+)")?;

    let rows = menu_rows(lines, hint_index.saturating_sub(48), hint_index);
    if !sequential_rows(&rows) || rows.iter().filter(|r| r.selected).count() != 1 {
        return None;
    }
    let custom_index = rows.iter().position(|r| none_re.is_match(&r.label))?;
    if custom_index != rows.len() - 1 || custom_index < 1 {
        return None;
    }
    let question = nearest_question(lines, rows[0].line_index)?;
    let options: Vec<PromptDraftOption> = rows[..custom_index]
        .iter()
        .map(|row| {
            let parts: Vec<&str> = split_re.split(&row.label).collect();
            let label = parts.first().copied().unwrap_or("");
            let desc = if parts.len() > 1 {
                Some(parts[1..].join(" ").into())
            } else {
                None
            };
            PromptDraftOption::new(label, desc)
        })
        .collect();

    let prog_start = rows[0].line_index.saturating_sub(6);
    let progress: Option<(String, String)> = lines[prog_start..rows[0].line_index]
        .iter()
        .map(|l| clean_line(l))
        .find_map(|line| {
            let caps = progress_re.captures(&line)?;
            Some((
                caps.get(1)?.as_str().to_string(),
                caps.get(2)?.as_str().to_string(),
            ))
        });

    let title = match &progress {
        Some((n, total)) if total != "1" => own_vars(
            "Question {n} of {total}",
            vec![
                ("n", CardTextVar::Str(n.clone())),
                ("total", CardTextVar::Str(total.clone())),
            ],
        ),
        _ => own("Question"),
    };

    let at: usize = progress
        .as_ref()
        .and_then(|(n, _)| n.parse::<usize>().ok())
        .map(|n| n.saturating_sub(1))
        .unwrap_or(0);
    let total: usize = progress
        .as_ref()
        .and_then(|(_, t)| t.parse::<usize>().ok())
        .unwrap_or(1);
    let navigates = can_navigate && total > 1 && at < total;

    let selected_index = rows.iter().position(|r| r.selected)? as isize;
    let menu_labels: Vec<String> = rows.iter().map(|r| r.label.clone()).collect();
    let opts_len = options.len();

    Some(finish_prompt(
        "codex",
        PromptDraft {
            kind: PromptKind::Question,
            title: title.into(),
            question: question.into(),
            body: None,
            options,
            multi_select: false,
            custom_option_index: Some(opts_len),
            can_step_back: if navigates { Some(at > 0) } else { None },
            can_step_next: if navigates {
                Some(at + 1 < total)
            } else {
                None
            },
            ..Default::default()
        },
        PromptInternal {
            native_steps: if navigates {
                Some(NativeSteps {
                    identity: format!("codex:{total}"),
                    index: at,
                    count: total,
                    next: key::RIGHT.to_string(),
                    previous: key::LEFT.to_string(),
                })
            } else {
                None
            },
            responder: "codex-question".to_string(),
            menu_labels,
            selected_index,
            custom_menu_index: Some(custom_index),
            ..Default::default()
        },
        HashedOverrides {
            can_step_back: Some(None),
            can_step_next: Some(None),
            ..Default::default()
        },
    ))
}

pub fn parse_codex_notes(screen: &str, answer: Option<&str>) -> Option<ParsedPrompt> {
    static SUBMIT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FOOTER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static NOTES_ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PREFIX_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let submit_re = cached_regex(&SUBMIT_RE, r"(?i)^enter to submit (?:answer|all)$")?;
    let footer_re = cached_regex(
        &FOOTER_RE,
        r"(?i)^tab or esc to clear notes\s*\|\s*enter to submit (?:answer|all)$",
    )?;
    let notes_row_re = cached_regex(&NOTES_ROW_RE, r"^\s*›(?: |$)")?;
    let prefix_re = cached_regex(&PREFIX_RE, r"^([ \t]*)› ")?;

    let lines = plain_lines(screen, false);
    let end = find_last_index(&lines, |line, _| !line.trim().is_empty())?;
    let last = clean_line(&lines[end]);
    let before = if end > 0 {
        clean_line(&lines[end - 1])
    } else {
        String::new()
    };

    let footer = if footer_re.is_match(&last) {
        end
    } else if before.to_lowercase() == "tab or esc to clear notes" && submit_re.is_match(&last) {
        end.checked_sub(1)?
    } else {
        return None;
    };

    let notes_row = find_last_index(&lines[..footer], |line, _| notes_row_re.is_match(line))?;
    let parsed = read_codex_question(&lines, notes_row, false)?;
    if parsed.custom_menu_index.map(|i| i as isize) != Some(parsed.selected_index) {
        return None;
    }

    if let Some(expected_answer) = answer {
        let caps = prefix_re.captures(&lines[notes_row])?;
        let full_prefix = caps.get(0)?.as_str();
        let prefix_chars = full_prefix.chars().count();
        let indent = " ".repeat(prefix_chars);
        let mut rest: Vec<&str> = lines[notes_row + 1..footer]
            .iter()
            .map(String::as_str)
            .collect();
        while rest.last().is_some_and(|l| l.trim_end().is_empty()) {
            rest.pop();
        }
        if !rest
            .iter()
            .all(|line| line.trim_end().is_empty() || line.starts_with(&indent))
        {
            return None;
        }
        let mut visible_lines = Vec::with_capacity(1 + rest.len());
        visible_lines.push(
            lines[notes_row]
                .get(full_prefix.len()..)
                .unwrap_or("")
                .trim_end(),
        );
        for line in &rest {
            visible_lines.push(line.get(indent.len()..).unwrap_or("").trim_end());
        }
        let visible = visible_lines.join("\n");
        if visible == "Add notes" || visible != expected_answer {
            return None;
        }
    }

    Some(parsed)
}

pub fn parse_codex_async_question(screen: &str, answer: Option<&str>) -> Option<ParsedPrompt> {
    static ENTER_SUBMIT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TRAILING_HINT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static POS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static INSET_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ROW_PREFIX_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static OTHER_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let enter_submit_re = cached_regex(&ENTER_SUBMIT_RE, r"(?i)^(?:enter|return)\s+submit\b")?;
    let trailing_hint_re = cached_regex(
        &TRAILING_HINT_RE,
        r"(?i)^(?:\S+ (?:skip|main prompt|prev question|next question|queued messages)|option \d+/\d+)(?:\s|$)",
    )?;
    let pos_re = cached_regex(&POS_RE, CODEX_QUEUE_POSITION_PATTERN)?;
    let inset_re = cached_regex(&INSET_RE, r"^[ \t]*")?;
    let row_prefix_re = cached_regex(&ROW_PREFIX_RE, r"^\s*› *\d+\. ")?;
    let other_re = cached_regex(&OTHER_RE, r"(?i)^Other\b")?;
    let async_hint_re = codex_async_ask_hint_re()?;
    let queue_header_re = codex_queue_header_re()?;

    let lines = plain_lines(screen, false);
    let hint_index = find_last_index(&lines, |line, index| {
        async_hint_re.is_match(&wrapped(&lines, index, 3))
            && (answer.is_none() || enter_submit_re.is_match(&clean_line(line)))
    })?;

    if answer.is_some()
        && lines[hint_index + 1..]
            .iter()
            .map(|l| clean_line(l))
            .any(|line| !line.is_empty() && !trailing_hint_re.is_match(&line))
    {
        return None;
    }

    let search_start = hint_index.saturating_sub(48);
    let header_rel = find_last_index(&lines[search_start..hint_index], |line, _| {
        queue_header_re.is_match(&clean_line(line))
    });
    let top = match header_rel {
        None => search_start,
        Some(rel) => search_start + rel + 1,
    };
    let rows = menu_rows(&lines, top, hint_index);

    let text = |from: usize, to: usize| -> Vec<String> {
        let from = from.min(lines.len());
        let to = to.min(lines.len());
        if from >= to {
            return Vec::new();
        }
        lines[from..to]
            .iter()
            .map(|l| clean_line(l))
            .filter(|l| !l.is_empty() && !is_divider(l))
            .collect()
    };

    let mut position: Option<(String, String)> = None;
    let mut question_lines = |to: usize| -> Vec<String> {
        let found = text(top, to);
        if let Some(first) = found.first()
            && let Some(caps) = pos_re.captures(first)
            && let (Some(n), Some(total)) = (caps.get(1), caps.get(2))
        {
            position = Some((n.as_str().to_string(), total.as_str().to_string()));
            return found[1..].to_vec();
        }
        position = None;
        found
    };

    let question: Option<String>;
    let options: Vec<PromptDraftOption>;
    let menu_labels: Vec<String>;
    let selected_index: isize;

    if rows.is_empty() {
        header_rel?;
        let answer_line = find_last_index(&lines[..hint_index], |line, _| {
            let c = clean_line(line);
            !c.is_empty() && !is_divider(&c)
        })?;
        if answer_line < top {
            return None;
        }
        if let Some(ans) = answer {
            let first_q = lines[top..answer_line]
                .iter()
                .find(|line| !line.trim().is_empty())?;
            let inset = inset_re.find(first_q)?.as_str();
            if ans == "Type your answer" || lines[answer_line].trim_end() != format!("{inset}{ans}")
            {
                return None;
            }
        }
        let q = normalize_text(&question_lines(answer_line).join(" "));
        question = if q.is_empty() { None } else { Some(q) };
        options = Vec::new();
        menu_labels = Vec::new();
        selected_index = 0;
    } else {
        if !sequential_rows(&rows)
            || rows.len() < 2
            || rows.iter().filter(|r| r.selected).count() != 1
        {
            return None;
        }
        let last_row = rows.last()?;
        if let Some(ans) = answer
            && (!last_row.selected
                || ans == "Other"
                || ans == "Other (write an answer)"
                || row_prefix_re.replace(lines[last_row.line_index].trim_end(), "") != ans
                || !text(last_row.line_index + 1, hint_index).is_empty())
        {
            return None;
        }
        if header_rel.is_none() && answer.is_none() && !other_re.is_match(&last_row.label) {
            return None;
        }
        let labels: Vec<String> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let next_idx = rows.get(index + 1).map_or(hint_index, |r| r.line_index);
                let mut parts = vec![row.label.clone()];
                parts.extend(text(row.line_index + 1, next_idx));
                normalize_text(&parts.join(" "))
            })
            .collect();
        question = if header_rel.is_none() {
            nearest_question(&lines, rows[0].line_index)
        } else {
            let q = normalize_text(&question_lines(rows[0].line_index).join(" "));
            if q.is_empty() { None } else { Some(q) }
        };
        options = labels[..labels.len() - 1]
            .iter()
            .map(|label| PromptDraftOption::new(label.clone(), None))
            .collect();
        menu_labels = labels;
        selected_index = rows.iter().position(|r| r.selected)? as isize;
    }

    let question = question?;
    let title = match position {
        Some((n, total)) => own_vars(
            "Question {n} of {total}",
            vec![
                ("n", CardTextVar::Str(n)),
                ("total", CardTextVar::Str(total)),
            ],
        ),
        None => own("Question"),
    };
    let custom_menu_index = if menu_labels.is_empty() {
        0
    } else {
        menu_labels.len() - 1
    };
    let opts_len = options.len();

    Some(finish_prompt(
        "codex",
        PromptDraft {
            kind: PromptKind::Question,
            title: title.into(),
            question: question.into(),
            body: None,
            options,
            multi_select: false,
            custom_option_index: Some(opts_len),
            queued: Some(QueuedState::Open),
            ..Default::default()
        },
        PromptInternal {
            responder: "codex-async-question".to_string(),
            menu_labels,
            selected_index,
            custom_menu_index: Some(custom_menu_index),
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

pub fn codex_async_answer_matches(screen: &str, expected: &ParsedPrompt, answer: &str) -> bool {
    parse_codex_async_question(screen, Some(answer))
        .is_some_and(|parsed| parsed.prompt.id == expected.prompt.id)
}

fn codex_approval_info(
    header: &str,
    between: &[String],
) -> (Option<Option<String>>, Option<String>) {
    static CMD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static EDIT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static GRANT_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let kind = if cached_regex(&CMD_RE, r"^Would you like to run the following command\b")
        .is_some_and(|re| re.is_match(header))
    {
        Some("command")
    } else if cached_regex(&EDIT_RE, r"^Would you like to make the following edits\b")
        .is_some_and(|re| re.is_match(header))
    {
        Some("edit")
    } else if cached_regex(&GRANT_RE, r"^Would you like to grant\b")
        .is_some_and(|re| re.is_match(header))
    {
        Some("grant")
    } else {
        None
    };

    let Some(kind) = kind else {
        return (None, None);
    };

    let start = if kind == "command" {
        between.iter().position(|line| line.starts_with("$ "))
    } else {
        None
    };
    let Some(start) = start else {
        return (Some(None), Some(kind.to_string()));
    };
    let shown = &between[start..];
    let end = shown
        .iter()
        .position(|l| l.is_empty())
        .unwrap_or(shown.len());
    let joined = shown[..end].join("\n");
    let command = joined.strip_prefix("$ ").unwrap_or(&joined).to_string();
    let approval_cmd = if command.contains('…') {
        None
    } else {
        Some(command)
    };
    (Some(approval_cmd), Some(kind.to_string()))
}

pub fn parse_codex_approval(screen: &str) -> Option<ParsedPrompt> {
    static HEADER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SPLIT_Q_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static REJECT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BEFORE_WORD_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let header_re = cached_regex(&HEADER_RE, CODEX_APPROVAL_HEADER_PATTERN)?;
    let split_q_re = cached_regex(&SPLIT_Q_RE, r"^(.*?\?)\s+(.+)$")?;
    let reject_re = cached_regex(&REJECT_RE, r"(?i)^(?:No|Reject|Cancel|Deny)\b")?;
    let before_word_re = cached_regex(&BEFORE_WORD_RE, r"\S+$")?;
    let num_re = numbered_option_re()?;

    let lines = plain_lines(screen, false);
    let header_index = find_last_index(&lines, |line, _| {
        header_re.is_match(line) && !num_re.is_match(line)
    })?;
    let rows = parse_numbered_rows(&lines, header_index + 1, lines.len());
    if !sequential_rows(&rows) || rows.len() < 2 || rows.iter().filter(|r| r.selected).count() != 1
    {
        return None;
    }

    let header = clean_line(&lines[header_index]);
    let (heading, split_tail) = match split_q_re.captures(&header) {
        Some(caps) => (
            caps.get(1)
                .map_or(header.as_str(), |m| m.as_str())
                .to_string(),
            caps.get(2).map(|m| m.as_str().to_string()),
        ),
        None => (header.clone(), None),
    };

    let between: Vec<String> = lines[header_index + 1..rows[0].line_index]
        .iter()
        .map(|l| clean_line(l))
        .collect();
    let mut body_parts = Vec::new();
    if let Some(tail) = split_tail
        && !tail.is_empty()
    {
        body_parts.push(tail);
    }
    for b in &between {
        if !b.is_empty() {
            body_parts.push(b.clone());
        }
    }
    let body = body_parts.join("\n");

    let (approval_command, approval_kind) = codex_approval_info(&header, &between);
    let command = approval_command
        .as_ref()
        .and_then(|opt| opt.as_ref())
        .map(|c| c.replace('\n', ""))
        .unwrap_or_default();

    let labels: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let line_str = lines.get(row.line_index).map_or("", String::as_str);
            let Some(caps) = num_re.captures(line_str) else {
                return row.label.clone();
            };
            let Some(m0) = caps.get(0) else {
                return row.label.clone();
            };
            let Some(m3) = caps.get(3) else {
                return row.label.clone();
            };
            let column = m0.as_str().chars().count() - m3.as_str().chars().count();
            let mut label = row.label.clone();
            let next_idx = rows.get(index + 1).map_or(lines.len(), |r| r.line_index);
            for cont_line in &lines[row.line_index + 1..next_idx] {
                if first_non_ws_char_index(cont_line) != Some(column) || is_divider(cont_line) {
                    break;
                }
                let continuation = char_slice_from(cont_line.trim_end(), column);
                let quoted: Vec<&str> = label.split('`').collect();
                let before = quoted
                    .last()
                    .and_then(|s| before_word_re.find(s))
                    .map_or("", |m| m.as_str());
                let after = continuation
                    .split(|c: char| c.is_whitespace() || c == '`')
                    .next()
                    .unwrap_or("");
                let joins_word = quoted.len().is_multiple_of(2)
                    && (continuation.starts_with('`')
                        || (!before.is_empty()
                            && !after.is_empty()
                            && command.contains(&format!("{before}{after}"))
                            && !command.contains(&format!("{before} {after}"))));
                if !joins_word {
                    label.push(' ');
                }
                label.push_str(continuation);
            }
            label
        })
        .collect();

    let selected_index = rows.iter().position(|r| r.selected)? as isize;
    let reject_with_escape_index = rows
        .iter()
        .position(|r| reject_re.is_match(&r.label))
        .map_or(-1, |i| i as isize);
    let options: Vec<PromptDraftOption> = labels
        .iter()
        .map(|label| PromptDraftOption::new(label.clone(), None))
        .collect();

    Some(finish_prompt(
        "codex",
        PromptDraft {
            kind: PromptKind::Approval,
            title: heading.clone().into(),
            question: heading.into(),
            body: if body.is_empty() {
                None
            } else {
                Some(body.into())
            },
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "codex-approval".to_string(),
            menu_labels: labels,
            selected_index,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: Some(reject_with_escape_index),
            approval_command,
            approval_kind,
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

struct CodexModelHeader {
    title: String,
    model: Option<String>,
    notes: Vec<String>,
}

fn codex_model_header(
    lines: &[String],
    first: isize,
    allow_presets: bool,
) -> Option<CodexModelHeader> {
    static START_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static REASONING_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TITLE_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let start_re = cached_regex(&START_RE, r"^(?:Select\b|Advanced Reasoning$)")?;
    let reasoning_re = cached_regex(&REASONING_RE, r"^Select Reasoning Level for(?: \S.*)?$")?;
    let title_re = cached_regex(&TITLE_RE, CODEX_MODEL_TITLE_PATTERN)?;

    let mut end = first - 1;
    while end >= 0 && clean_line(&lines[end as usize]).is_empty() {
        end -= 1;
    }
    if end < 0 {
        return None;
    }
    let mut start = end as usize;
    while start > 0 && !clean_line(&lines[start - 1]).is_empty() {
        start -= 1;
    }
    let block: Vec<String> = lines[start..=(end as usize)]
        .iter()
        .map(|l| clean_line(l))
        .collect();
    let at = find_last_index(&block, |line, _| start_re.is_match(line))?;
    let whole = if reasoning_re.is_match(&block[at]) {
        block[at..].join(" ")
    } else {
        block[at].clone()
    };
    let caps = title_re.captures(&whole);
    let notes = if whole == block[at] {
        block[at + 1..].to_vec()
    } else {
        Vec::new()
    };
    if (caps.is_some() || (allow_presets && whole == "Select Model"))
        && notes.len() <= CODEX_MODEL_NOTE_LINES
    {
        let model = caps.and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
        Some(CodexModelHeader {
            title: whole,
            model,
            notes,
        })
    } else {
        None
    }
}

fn codex_model_row_key(footer: &str) -> Option<AnswerStep> {
    static PICK_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static OPEN_RE: OnceLock<Option<Regex>> = OnceLock::new();
    if cached_regex(&PICK_RE, CODEX_MODEL_PICK_HINT_PATTERN)?.is_match(footer) {
        return Some(AnswerStep::text("s"));
    }
    if cached_regex(&OPEN_RE, CODEX_MODEL_OPEN_HINT_PATTERN)?.is_match(footer) {
        return Some(AnswerStep::keys(vec![key::ENTER.to_string()]));
    }
    None
}

pub fn codex_model_list_waits(screen: &str) -> bool {
    static PICK_COMPACT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static GUARD_HINT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static WS_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let Some(pick_compact_re) = cached_regex(
        &PICK_COMPACT_RE,
        r"(?i)^enter(?:default|apply)·ssession·escback$",
    ) else {
        return false;
    };
    let guard_pattern = format!(
        "(?i)^{CODEX_LIST_KEY_HINT}(?:select|default|apply|confirm)·(?:ssession·)?{CODEX_LIST_KEY_HINT}back$"
    );
    let Some(guard_hint_re) = cached_regex(&GUARD_HINT_RE, &guard_pattern) else {
        return false;
    };
    let Some(row_re) = cached_regex(&ROW_RE, CODEX_MODEL_ROW_PATTERN) else {
        return false;
    };
    let Some(ws_re) = cached_regex(&WS_RE, r"\s+") else {
        return false;
    };

    let lines = plain_lines(screen, true);
    let all_shown: Vec<(String, usize)> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            let text = clean_line(line);
            if !text.is_empty() && !is_divider(&text) {
                Some((text, index))
            } else {
                None
            }
        })
        .collect();
    let tail_start = all_shown.len().saturating_sub(CODEX_MODEL_TAIL_LINES);
    let shown = &all_shown[tail_start..];

    for start in 0..shown.len() {
        let joined: String = shown[start..]
            .iter()
            .map(|(text, _)| text.as_str())
            .collect();
        let footer = ws_re.replace_all(&joined, "");
        if pick_compact_re.is_match(&footer) {
            return true;
        }
        if !guard_hint_re.is_match(&footer) {
            continue;
        }
        let hint_idx = shown[start].1;
        let res = list_rows(&lines, hint_idx, row_re, None);
        let after_last = (res.last + 1).max(0) as usize;
        let intervening = lines[after_last..hint_idx].iter().any(|line| {
            let c = clean_line(line);
            !c.is_empty() && !is_divider(&c)
        });
        if !res.rows.is_empty()
            && !intervening
            && codex_model_header(&lines, res.first, true).is_some()
        {
            return true;
        }
    }
    false
}

fn codex_footer_leaves(text: &str) -> bool {
    static ITEM_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static GAP_START_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let footer_key = format!(r"(?:{CODEX_LIST_KEY_HINT}|[←→↑↓⏎↵?]|pgup|pgdn|\^[a-z])");
    let footer_keys = format!(r"{footer_key}(?:/{footer_key})*");
    let footer_gap = r"(?:\s+·\s+|\s{2,}|\s+or\s+)";
    let item_pattern = format!(
        r"(?i)(?:^|{footer_gap})(?:press\s+)?{footer_keys}\s+(?:to\s+)?(?:go\s+)?(?:back|cancel|close|exit|dismiss|quit|save/close)"
    );
    let gap_start_pattern = format!(r"(?i)^(?:$|{footer_gap})");

    let Some(item_re) = cached_regex(&ITEM_RE, &item_pattern) else {
        return false;
    };
    let Some(gap_start_re) = cached_regex(&GAP_START_RE, &gap_start_pattern) else {
        return false;
    };

    let mut offset = 0usize;
    while offset <= text.len() {
        let Some(m) = item_re.find_at(text, offset) else {
            break;
        };
        let rest = &text[m.end()..];
        if gap_start_re.is_match(rest) {
            return true;
        }
        // Advance to next char boundary after m.start()
        let next = text[m.start()..].chars().next().map_or(1, char::len_utf8);
        offset = m.start() + next;
    }
    false
}

pub fn codex_own_screen_open(screen: &str) -> bool {
    static HIST_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TRANSCRIPT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static KEY_CAPTURE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FOOTER_STARTS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static MARKED_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let footer_key = format!(r"(?:{CODEX_LIST_KEY_HINT}|[←→↑↓⏎↵?]|pgup|pgdn|\^[a-z])");
    let footer_keys = format!(r"{footer_key}(?:/{footer_key})*");
    let starts_pattern = format!(r"(?i)^(?:(?:press\s+)?{footer_keys}\s+\S|type to\b)");

    let Some(hist_re) = cached_regex(&HIST_RE, r"^(?:reverse|forward)-i-search:") else {
        return false;
    };
    let Some(transcript_re) = cached_regex(
        &TRANSCRIPT_RE,
        r"^Browsing(?: transcript)? · (?:.+ · )?esc(?: back)?$",
    ) else {
        return false;
    };
    let Some(key_capture_re) = cached_regex(&KEY_CAPTURE_RE, r"(?i)(?:^|\s)esc cancels\.$") else {
        return false;
    };
    let Some(footer_starts_re) = cached_regex(&FOOTER_STARTS_RE, &starts_pattern) else {
        return false;
    };
    let Some(marked_re) = cached_regex(&MARKED_RE, r"^[›»](?:\s|$)") else {
        return false;
    };

    let rows = plain_lines(screen, true);
    let filled: Vec<(String, usize)> = rows
        .iter()
        .enumerate()
        .filter_map(|(at, row)| {
            let text = row.trim();
            if text.is_empty() {
                None
            } else {
                Some((text.to_string(), at))
            }
        })
        .collect();
    let Some(end) = filled.last() else {
        return false;
    };
    if hist_re.is_match(&end.0) {
        return true;
    }
    let browsing = transcript_re.is_match(&end.0)
        || (end.0 == "Browsing"
            && rows
                .iter()
                .all(|row| display_width(row) <= CODEX_TRANSCRIPT_LABEL_COLUMNS));
    let prev_ends_dot = end
        .1
        .checked_sub(1)
        .and_then(|i| rows.get(i))
        .is_some_and(|r| r.ends_with('·'));
    let end_indented = rows[end.1].chars().next().is_some_and(char::is_whitespace);
    if browsing && !(end_indented && prev_ends_dot) {
        return true;
    }

    let marked = find_last_index(&rows, |row, _| marked_re.is_match(row));
    let after_marked: Vec<&(String, usize)> = filled
        .iter()
        .filter(|(_, at)| match marked {
            Some(m) => *at > m,
            None => true,
        })
        .collect();
    let tail_start = after_marked.len().saturating_sub(CODEX_FOOTER_ROWS);
    let tail = &after_marked[tail_start..];

    let ending_start = tail.len().saturating_sub(2);
    let ending = &tail[ending_start..];
    for from in 0..ending.len() {
        if !ending[from].0.contains('·') {
            let joined = ending[from..]
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            if key_capture_re.is_match(&joined) {
                return true;
            }
        }
    }

    let starts: Vec<bool> = tail
        .iter()
        .map(|(text, _)| footer_starts_re.is_match(text))
        .collect();
    for first in 0..tail.len() {
        let prev_dot = tail[first]
            .1
            .checked_sub(1)
            .and_then(|i| rows.get(i))
            .is_some_and(|r| r.ends_with('·'));
        if !starts[first] || prev_dot {
            continue;
        }
        for last in first..tail.len() {
            if !starts[last + 1..].iter().all(|&b| b) {
                continue;
            }
            let slice: Vec<&str> = tail[first..=last].iter().map(|(t, _)| t.as_str()).collect();
            if codex_footer_leaves(&slice.join(" ")) || codex_footer_leaves(&slice.join("")) {
                return true;
            }
        }
    }

    false
}

pub fn parse_codex_model(screen: &str) -> Option<ParsedPrompt> {
    static ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static MORE_ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CURRENT_STRIP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CURRENT_CHECK_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static DEFAULT_STRIP_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let row_re = cached_regex(&ROW_RE, CODEX_MODEL_ROW_PATTERN)?;
    let more_row_re = cached_regex(&MORE_ROW_RE, CODEX_MODEL_MORE_ROW_PATTERN)?;
    let current_strip_re = cached_regex(&CURRENT_STRIP_RE, r"\s*\(current\)$")?;
    let current_check_re = cached_regex(&CURRENT_CHECK_RE, r"\s\(current\)$")?;
    let default_strip_re = cached_regex(&DEFAULT_STRIP_RE, r"(?i)\s*\(default\)$")?;

    let lines = plain_lines(screen, true);
    let hint_index = find_last_index(&lines, |_, index| {
        codex_model_row_key(&wrapped(&lines, index, 3)).is_some()
    })?;
    let res = list_rows(&lines, hint_index, row_re, None);
    let after_last = (res.last + 1).max(0) as usize;
    if res.unread
        || res.rows.len() < 2
        || res.rows.iter().filter(|r| r.cursor).count() != 1
        || lines[after_last..hint_index]
            .iter()
            .any(|line| !line.trim().is_empty())
    {
        return None;
    }

    let header = codex_model_header(&lines, res.first, false)?;
    let names = list_names(&res.rows)?;
    let drawn: Vec<(String, Option<String>)> = names
        .iter()
        .map(|n| {
            (
                current_strip_re.replace(&n.name, "").into_owned(),
                n.said.clone(),
            )
        })
        .collect();
    let selected_index = res.rows.iter().position(|r| r.cursor)?;
    let footer = codex_model_row_key(&wrapped(&lines, hint_index, 3))?;
    let opens = footer.keys.is_some();
    let models = header.title == "Select Model and Effort";

    let offered: Vec<usize> = (0..res.rows.len())
        .filter(|&row| {
            !(!models && (more_row_re.is_match(&drawn[row].0) || (row == selected_index && opens)))
        })
        .collect();
    if offered.is_empty() {
        return None;
    }

    let current = names
        .iter()
        .position(|n| current_check_re.is_match(&n.name));
    let now = current.map(|c| default_strip_re.replace(&drawn[c].0, "").into_owned());

    let asked = if header.title == "Advanced Reasoning" {
        match now {
            Some(level) => own_vars(
                "Select advanced reasoning for this session (currently {level})",
                vec![("level", CardTextVar::Str(level))],
            ),
            None => own("Select advanced reasoning for this session"),
        }
    } else if let Some(model) = header.model {
        match now {
            Some(level) => own_vars(
                "Select reasoning level for {model} for this session (currently {level})",
                vec![
                    ("model", CardTextVar::Str(model)),
                    ("level", CardTextVar::Str(level)),
                ],
            ),
            None => own_vars(
                "Select reasoning level for {model} for this session",
                vec![("model", CardTextVar::Str(model))],
            ),
        }
    } else {
        match now {
            Some(model) => own_vars(
                "Select model for this session (currently {model})",
                vec![("model", CardTextVar::Str(model))],
            ),
            None => own("Select model for this session"),
        }
    };

    let question = if offered.len() < res.rows.len() {
        own_vars(
            "{question}. More levels are listed in the terminal.",
            vec![("question", CardTextVar::Text(asked))],
        )
    } else {
        asked
    };

    let body = header.notes.join("\n");
    let options: Vec<PromptDraftOption> = offered
        .iter()
        .map(|&row| {
            PromptDraftOption::new(drawn[row].0.clone(), drawn[row].1.clone().map(Into::into))
        })
        .collect();
    let menu_labels: Vec<String> = res
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            format!(
                "{}  {}. {}  {}",
                header.title,
                row.number,
                drawn[index].0,
                drawn[index].1.as_deref().unwrap_or("")
            )
        })
        .collect();
    let option_steps: Vec<Vec<AnswerStep>> = offered
        .iter()
        .map(|&row| {
            let mut steps = key_steps(&navigation_keys(row as isize - selected_index as isize));
            steps.push(AnswerStep::pick());
            steps
        })
        .collect();
    let row_key = if opens {
        if models { Some(footer) } else { None }
    } else {
        Some(footer)
    };

    Some(finish_prompt(
        "codex",
        PromptDraft {
            kind: PromptKind::Question,
            title: "".into(),
            question: question.into(),
            body: if body.is_empty() {
                None
            } else {
                Some(body.into())
            },
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "codex-model".to_string(),
            menu_labels,
            selected_index: selected_index as isize,
            option_steps: Some(option_steps),
            row_key: Some(row_key),
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

pub fn readers() -> Vec<DialogReader> {
    vec![
        dialog_reader(
            "codex-menu",
            &["codex"],
            10,
            |screen, _| parse_codex_continue_menu(screen),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "codex-question",
            &["codex"],
            20,
            |screen, _| parse_codex_question(screen),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "codex-async-question",
            &["codex"],
            30,
            |screen, _| parse_codex_async_question(screen, None),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "codex-approval",
            &["codex"],
            40,
            |screen, _| parse_codex_approval(screen),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "codex-model",
            &["codex"],
            50,
            |screen, _| parse_codex_model(screen),
            DialogReaderOptions {
                reread: Some(RereadMode::BeforeCommit),
                list: Some(ListMode::LetterWindow),
                interaction: Some(steps_picker_interaction(
                    parse_codex_model,
                    |shown, cursor, _| {
                        if cursor < 0 {
                            None
                        } else {
                            shown.menu_labels.get(cursor as usize).cloned()
                        }
                    },
                )),
                ..Default::default()
            },
        ),
    ]
}
