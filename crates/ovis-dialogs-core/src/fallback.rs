use std::collections::HashSet;
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;

use crate::shared::{
    AnswerStep, CardWords, DialogReader, DialogReaderOptions, HashedOverrides, InteractivePrompt,
    ListMode, NumberedRow, ParsedPrompt, PromptDraft,
    PromptDraftOption, PromptInternal, PromptKind, RereadMode, StringMap, cached_regex,
    clean_line, dialog_reader, english_of, find_last_index, finish_prompt, first_digit_char_index,
    first_non_ws_char_index, is_divider, key, key_steps_str,
    numbered_option_re, own, parse_numbered_rows, plain_lines, public_prompt,
    selected_re, sequential_rows, sha256_hex_12,
};

const ASKED_PATTERN: &str = r"\?\s*(?:[([][^)\]]*[)\]])?\s*$";
const YES_NO_PATTERN: &str = r"(?i)[([]\s*y(?:es)?\s*/\s*n(?:o)?\s*[)\]]\s*[:?]?\s*$";
const ARROWS_PATTERN: &str = r"(?i)[↑↓]|\barrow keys\b";
const GROK_REJECT_ROW_PATTERN: &str = r"^┃\s+(\d) \([○●]\) (No, reject) \(type to add feedback";
const GROK_PROCEED_ROW_PATTERN: &str = r"^┃\s+\d \([○●]\) Yes, proceed$";
const GROK_PANEL_CALL_PATTERN: &str = r"^┃\s+›\s";
const GROK_PANEL_FOOTER_PATTERN: &str = r"^\d+/\d+:select\s+│\s+Tab:next option(?:\s+│|$)";
const MENU_HINT_PATTERN: &str = r"(?i)\b(?:select|choose|pick|confirm|navigate|move|esc|cancel)\b|[↑↓↵⏎]|\b(?:enter|type)\s+(?:(?:a|an|the)\s+)?number\b|\b\d\s*[-–]\s*\d\b";
const INPUT_FIELD_PATTERN: &str = r":\s*\S{0,3}$";
const HINT_LINE_PATTERN: &str = r"^(?:[↵⏎]|(?:Press|Enter|Select|Choose|Pick|Type|Esc|ESC)\b)";
const MENU_WRAP_LINES: usize = 2;
const NOT_PROMPT_TEXT_PATTERN: &str = r#"^(?:[❯›>"'“]|\$ )"#;
const WORKING_LINE_PATTERN: &str = r"^[·✢✳✶✻✽*] (\S(?:.*\S)?…) \((?:\d+h )?(?:\d+m )?\d+s · [↑↓] [\d.,]+[kKmM]? tokens( · esc to interrupt)?\)$";
const OMP_STATUS_ROW_PATTERN: &str = r"^((?:[\u{e0b0}-\u{e0d4}] |╭─+ )?)(?:[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏] (?:\d+h )?(?:\d+m )?\d+s( +\S.*)|(?:[/\\|-] (?:\d+h )?(?:\d+m )?\d+s|π)( +\S.*(?:◫ |[─-])\d+(?:\.\d+)?%.*))$";
const BRAILLE_SPINNER: &str = "[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]";
const ELAPSED: &str = r"(?:\d+h ?)?(?:\d+m ?)?\d+(?:\.\d+)?s";
const COPILOT_LOGO_ROW_PATTERN: &str = r"^[\u{2500}-\u{259f}\u{2800}-\u{28ff}](?:[\u{2500}-\u{259f}\u{2800}-\u{28ff} ]*[\u{2500}-\u{259f}\u{2800}-\u{28ff}])?(\s+(?:(?:Copilot v\S+ uses AI\.|Check for mistakes\.)\s+)?│(?:\s+(?:Getting started|Use the tabs above to explore your sessions and pull requests|/model — Switch models across providers, or use Copilot Fusion))?)\s*$";
const PICKER_MOVE_PATTERN: &str =
    r"(?i)↑\s*/?\s*↓|\bup/down\s+(?:to\s+)?(?:move|choose|select|navigate)\b";
const PICKER_CHOOSE_PATTERN: &str = r"(?i)[↵⏎]|\benter\b";
const PICKER_CURSOR_ROW_PATTERN: &str = r"^[❯›>❭]\s*\S";

fn grok_permission_panel(rows: &[String]) -> Option<&[String]> {
    static FOOTER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CALL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let footer_re = cached_regex(&FOOTER_RE, GROK_PANEL_FOOTER_PATTERN)?;
    let call_re = cached_regex(&CALL_RE, GROK_PANEL_CALL_PATTERN)?;
    if !footer_re.is_match(rows.last()?) {
        return None;
    }
    let mut start = rows.len().checked_sub(2)?;
    loop {
        if !rows[start].starts_with('┃') {
            break;
        }
        if call_re.is_match(&rows[start]) {
            return Some(&rows[start..rows.len() - 1]);
        }
        if start == 0 {
            break;
        }
        start -= 1;
    }
    None
}

#[derive(Debug, Clone)]
enum WorkingIndices {
    Single(usize),
    Multiple(Vec<usize>),
}

struct SteadyReader {
    steadied: StringMap,
    working: Option<WorkingIndices>,
}

impl SteadyReader {
    fn read(&self, line: &str) -> String {
        self.steadied
            .get(line)
            .cloned()
            .unwrap_or_else(|| line.to_string())
    }
}

fn apply_waiting_rule(agent: &str, rule_idx: usize, line: &str, re: &Regex) -> String {
    match (agent, rule_idx) {
        ("copilot", 0) => re.replace(line, "$1 <time>").into_owned(),
        ("grok", 0) => re.replace(line, "$1 <time> <tokens> [stop]").into_owned(),
        ("grok", 1) => re
            .replace(line, "$1 <time> <tokens> [↓][stop]")
            .into_owned(),
        ("muse", 0) => re.replace(line, "◈ $1 — running (<time>)").into_owned(),
        ("muse", 1) => re
            .replace(line, "◈ $1 (<time> · esc to interrupt)")
            .into_owned(),
        ("maki", 0) | ("maki", 1) | ("kimi", 0) => re.replace(line, "<spinner> $1").into_owned(),
        ("opencode", 0) => re.replace(line, "$1<spinner> $2").into_owned(),
        _ => line.to_string(),
    }
}

fn waiting_rules_for(agent: &str) -> Vec<(Option<&'static Regex>, bool)> {
    match agent {
        "copilot" => {
            static R0: OnceLock<Option<Regex>> = OnceLock::new();
            vec![(
                cached_regex(&R0, r"^(○ \S(?:.*\S)?) {2,}(?:\d+h )?(?:\d+m )?\d+s$"),
                false,
            )]
        }
        "grok" => {
            static R0: OnceLock<Option<Regex>> = OnceLock::new();
            static R1: OnceLock<Option<Regex>> = OnceLock::new();
            vec![
                (
                    cached_regex(
                        &R0,
                        r"^(◆ Waiting on answers for \S(?:.*\S)?) {2,}(?:\d+m )?\d+(?:\.\d+)?s [⇣↓][\d.]+[kKmM]? \[stop\]$",
                    ),
                    false,
                ),
                (
                    cached_regex(
                        &R1,
                        r"^(◆ \S.*?)(?: \d+(?:\.\d+)?s)? {2,}(?:\d+m )?\d+(?:\.\d+)?s [⇣↓][\d.]+[kKmM]? \[↓\]\[stop\]$",
                    ),
                    false,
                ),
            ]
        }
        "muse" => {
            static R0: OnceLock<Option<Regex>> = OnceLock::new();
            static R1: OnceLock<Option<Regex>> = OnceLock::new();
            let p0 = format!(r"^[◆◈◇] (\S(?:.*\S)?) — running \({ELAPSED}\)$");
            let p1 = format!(r"^[◆◈◇] (\S(?:.*\S)?) \({ELAPSED} · esc to interrupt\)$");
            vec![
                (cached_regex(&R0, &p0), false),
                (cached_regex(&R1, &p1), false),
            ]
        }
        "maki" => {
            static R0: OnceLock<Option<Regex>> = OnceLock::new();
            static R1: OnceLock<Option<Regex>> = OnceLock::new();
            let p0 = format!(r"^{BRAILLE_SPINNER} (\S+> \S.* \d{{2}}:\d{{2}}:\d{{2}})$");
            let p1 = format!(r"^{BRAILLE_SPINNER} (\[[A-Z]+\]\s*\S.*)$");
            vec![
                (cached_regex(&R0, &p0), true),
                (cached_regex(&R1, &p1), false),
            ]
        }
        "kimi" => {
            static R0: OnceLock<Option<Regex>> = OnceLock::new();
            let p0 = format!(r"^{BRAILLE_SPINNER} (Using \S+ \(.*\))$");
            vec![(cached_regex(&R0, &p0), true)]
        }
        "opencode" => {
            static R0: OnceLock<Option<Regex>> = OnceLock::new();
            let p0 = format!(r"^(┃ +){BRAILLE_SPINNER} (\S.*)$");
            vec![(cached_regex(&R0, &p0), true)]
        }
        _ => Vec::new(),
    }
}

fn steady_reader(agent: &str, shown: &[String]) -> SteadyReader {
    let rules = waiting_rules_for(agent);
    if !rules.is_empty() {
        let mut steadied = StringMap::new();
        let mut working: Vec<usize> = Vec::new();
        for (rule_idx, (re_opt, each)) in rules.into_iter().enumerate() {
            let Some(re) = re_opt else { continue };
            let at: Vec<usize> = shown
                .iter()
                .enumerate()
                .filter_map(|(index, line)| if re.is_match(line) { Some(index) } else { None })
                .collect();
            if at.is_empty() || (at.len() > 1 && !each) {
                continue;
            }
            for index in at {
                let replaced = apply_waiting_rule(agent, rule_idx, &shown[index], re);
                steadied.insert(shown[index].clone(), replaced);
                working.push(index);
            }
        }
        let working_opt = if working.is_empty() {
            None
        } else if working.len() == 1 {
            Some(WorkingIndices::Single(working[0]))
        } else {
            working.sort_unstable();
            Some(WorkingIndices::Multiple(working))
        };
        return SteadyReader {
            steadied,
            working: working_opt,
        };
    }

    static CLAUDE_WORK_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static OMP_STAT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let pattern = match agent {
        "claude" => cached_regex(&CLAUDE_WORK_RE, WORKING_LINE_PATTERN),
        "omp" => cached_regex(&OMP_STAT_RE, OMP_STATUS_ROW_PATTERN),
        _ => None,
    };
    let Some(re) = pattern else {
        return SteadyReader {
            steadied: StringMap::new(),
            working: None,
        };
    };

    let working: Vec<usize> = if agent == "omp" {
        match shown.last() {
            Some(last)
                if re.is_match(last)
                    && shown.iter().position(|l| l == last) == Some(shown.len() - 1) =>
            {
                vec![shown.len() - 1]
            }
            _ => Vec::new(),
        }
    } else {
        shown
            .iter()
            .enumerate()
            .filter_map(|(at, line)| if re.is_match(line) { Some(at) } else { None })
            .collect()
    };

    if working.len() != 1 {
        return SteadyReader {
            steadied: StringMap::new(),
            working: None,
        };
    }
    let at = working[0];
    let line = &shown[at];
    let steady = if agent == "omp" {
        if let Some(caps) = re.captures(line) {
            let lead = caps.get(1).map_or("", |m| m.as_str());
            let rest = caps
                .get(2)
                .or_else(|| caps.get(3))
                .map_or("", |m| m.as_str());
            format!("{lead}<status>{rest}")
        } else {
            line.clone()
        }
    } else if let Some(caps) = re.captures(line) {
        let doing = caps.get(1).map_or("", |m| m.as_str());
        let hint = caps.get(2).map_or("", |m| m.as_str());
        format!("* {doing} (<time> · <tokens>{hint})")
    } else {
        line.clone()
    };

    let mut steadied = StringMap::new();
    steadied.insert(line.clone(), steady);
    SteadyReader {
        steadied,
        working: Some(WorkingIndices::Single(at)),
    }
}

fn tickless(agent: &str, line: &str) -> String {
    if agent != "copilot" {
        return line.to_string();
    }
    static LOGO_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static WS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(logo_re) = cached_regex(&LOGO_RE, COPILOT_LOGO_ROW_PATTERN) else {
        return line.to_string();
    };
    let Some(ws_re) = cached_regex(&WS_RE, r"\s+") else {
        return line.to_string();
    };
    if let Some(caps) = logo_re.captures(line) {
        let rest = caps.get(1).map_or("", |m| m.as_str());
        let norm = ws_re.replace_all(rest, " ");
        format!("<logo>{norm}")
    } else {
        line.to_string()
    }
}

fn steady_fields(
    agent: &str,
    question: Option<&str>,
    body: Option<&str>,
    steady: &SteadyReader,
) -> HashedOverrides {
    HashedOverrides {
        question: question.map(|q| Some(steady.read(q))),
        body: Some(Some(body.map(|b| {
            b.split('\n')
                .map(|line| tickless(agent, &steady.read(line)))
                .collect::<Vec<_>>()
                .join("\n")
        }))),
        ..Default::default()
    }
}

fn screen_card(
    lines: &[String],
    shown: &[usize],
    steady: &SteadyReader,
    mut parsed: ParsedPrompt,
    _cursor_rows: Option<&HashSet<usize>>,
) -> ParsedPrompt {
    let screen = shown
        .iter()
        .map(|&index| {
            let uncur = clean_line(&lines[index]);
            let read = steady.read(&uncur);
            if read == parsed.prompt.question {
                read
            } else {
                tickless(&parsed.prompt.agent, &read)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let mut obj: IndexMap<&str, serde_json::Value> = IndexMap::new();
    obj.insert("card", serde_json::Value::String(parsed.prompt.id.clone()));
    obj.insert("screen", serde_json::Value::String(screen));
    match &steady.working {
        None => {}
        Some(WorkingIndices::Single(n)) => {
            obj.insert("working", serde_json::Value::from(*n));
        }
        Some(WorkingIndices::Multiple(v)) => {
            obj.insert("working", serde_json::Value::from(v.clone()));
        }
    }
    let serialized = serde_json::to_string(&obj).unwrap_or_default();
    parsed.prompt.id = sha256_hex_12(&serialized);
    parsed
}

fn without_line(lines: &[String], question: Option<&str>) -> Option<String> {
    let at = question.and_then(|q| lines.iter().rposition(|l| l == q));
    let joined: String = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(*index) != at)
        .map(|(_, l)| l.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn unboxed(line: &str) -> String {
    static BOX_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(box_re) = cached_regex(&BOX_RE, r"^(\s*)│ ?(.*?)\s*│\s*$") else {
        return line.to_string();
    };
    let mut inner = line.to_string();
    while let Some(caps) = box_re.captures(&inner) {
        let p1 = caps.get(1).map_or("", |m| m.as_str());
        let p2 = caps.get(2).map_or("", |m| m.as_str());
        inner = format!("{p1}{p2}");
    }
    inner
}

struct FallbackMenu {
    start: usize,
    rows: Vec<NumberedRow>,
}

fn fallback_menu(lines: &[String], shown: &[usize]) -> Option<FallbackMenu> {
    static MENU_HINT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static NOT_PROMPT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static INPUT_FIELD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static HINT_LINE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TRAILING_COLON_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LETTER_KEY_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let num_re = numbered_option_re()?;
    let sel_re = selected_re()?;
    let menu_hint_re = cached_regex(&MENU_HINT_RE, MENU_HINT_PATTERN)?;
    let not_prompt_re = cached_regex(&NOT_PROMPT_RE, NOT_PROMPT_TEXT_PATTERN)?;
    let input_field_re = cached_regex(&INPUT_FIELD_RE, INPUT_FIELD_PATTERN)?;
    let hint_line_re = cached_regex(&HINT_LINE_RE, HINT_LINE_PATTERN)?;
    let trailing_colon_re = cached_regex(&TRAILING_COLON_RE, r":\s*$")?;
    let letter_key_re = cached_regex(&LETTER_KEY_RE, r"\(\w\)$")?;

    let last_row = shown
        .iter()
        .rev()
        .copied()
        .find(|&index| num_re.is_match(&clean_line(&lines[index])))?;
    let hint_index = *shown.last()?;
    if hint_index == last_row {
        return None;
    }
    let hint = clean_line(&lines[hint_index]);
    if !menu_hint_re.is_match(&hint)
        || sel_re.is_match(&hint)
        || not_prompt_re.is_match(&hint)
        || input_field_re.is_match(&hint)
    {
        return None;
    }

    let mut end = last_row + 1;
    let number_at = first_digit_char_index(&lines[last_row])?;
    while end < hint_index
        && !clean_line(&lines[end]).is_empty()
        && !is_divider(&lines[end])
        && first_non_ws_char_index(&lines[end]).is_some_and(|col| col > number_at)
    {
        end += 1;
    }
    if shown
        .iter()
        .any(|&index| index >= end && index < hint_index)
        || end - last_row - 1 > MENU_WRAP_LINES
    {
        return None;
    }

    let mut start = last_row;
    while start > 0 && !clean_line(&lines[start - 1]).is_empty() && !is_divider(&lines[start - 1]) {
        start -= 1;
    }
    while start < last_row && !num_re.is_match(&clean_line(&lines[start])) {
        start += 1;
    }

    let mut rows = parse_numbered_rows(lines, start, end);
    if !sequential_rows(&rows)
        || rows.len() < 2
        || rows.len() > 9
        || rows.iter().filter(|r| r.selected).count() > 1
    {
        return None;
    }

    let rows_len = rows.len();
    for at in 0..rows_len {
        let next_idx = rows.get(at + 1).map_or(end, |r| r.line_index);
        let wrapped_lines: Vec<String> = lines[rows[at].line_index + 1..next_idx]
            .iter()
            .map(|l| clean_line(l))
            .filter(|l| !l.is_empty())
            .collect();
        if wrapped_lines.iter().any(|line| {
            not_prompt_re.is_match(line)
                || (at == rows_len - 1
                    && (hint_line_re.is_match(line) || trailing_colon_re.is_match(line)))
        }) {
            return None;
        }
        if letter_key_re.is_match(&rows[at].label)
            || wrapped_lines
                .iter()
                .any(|line| letter_key_re.is_match(line))
        {
            return None;
        }
        if !wrapped_lines.is_empty() {
            let mut parts = vec![rows[at].label.clone()];
            parts.extend(wrapped_lines);
            rows[at].label = parts.join(" ");
        }
    }

    Some(FallbackMenu { start, rows })
}

fn escape_refusal_row_re(agent: &str) -> Option<&'static Regex> {
    match agent {
        "copilot" => {
            static RE: OnceLock<Option<Regex>> = OnceLock::new();
            cached_regex(&RE, r"^No, and tell Copilot what to do differently\b")
        }
        _ => None,
    }
}

pub fn parse_fallback_parsed_prompt(agent: &str, screen: &str) -> ParsedPrompt {
    static ASKED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static YES_NO_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ARROWS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static NOT_PROMPT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static GROK_REJECT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static GROK_PROCEED_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let asked_re = cached_regex(&ASKED_RE, ASKED_PATTERN);
    let yes_no_re = cached_regex(&YES_NO_RE, YES_NO_PATTERN);
    let arrows_re = cached_regex(&ARROWS_RE, ARROWS_PATTERN);
    let not_prompt_re = cached_regex(&NOT_PROMPT_RE, NOT_PROMPT_TEXT_PATTERN);
    let grok_reject_re = cached_regex(&GROK_REJECT_RE, GROK_REJECT_ROW_PATTERN);
    let grok_proceed_re = cached_regex(&GROK_PROCEED_RE, GROK_PROCEED_ROW_PATTERN);

    let lines = plain_lines(screen, false);
    let shown: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            if !clean_line(line).is_empty() && !is_divider(line) {
                Some(index)
            } else {
                None
            }
        })
        .collect();
    let shown_clean: Vec<String> = shown.iter().map(|&i| clean_line(&lines[i])).collect();
    let steady = steady_reader(agent, &shown_clean);

    let unboxed_lines: Vec<String> = lines.iter().map(|l| unboxed(l)).collect();
    let menu = fallback_menu(&unboxed_lines, &shown);

    if let Some(menu) = menu {
        let above: Vec<String> = shown
            .iter()
            .copied()
            .filter(|&index| index < menu.start)
            .map(|index| clean_line(&lines[index]))
            .collect();
        let question = above
            .iter()
            .rev()
            .find(|line| asked_re.is_some_and(|re| re.is_match(line)))
            .or_else(|| above.last())
            .cloned();
        let refusal = escape_refusal_row_re(agent);
        let refusal_rows: Vec<usize> = match refusal {
            Some(re) => menu
                .rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| {
                    if re.is_match(&row.label) {
                        Some(index)
                    } else {
                        None
                    }
                })
                .collect(),
            None => Vec::new(),
        };
        let escape_row = if refusal_rows.len() == 1 {
            Some(refusal_rows[0] as isize)
        } else {
            None
        };

        let mut choices: Vec<(String, Vec<AnswerStep>)> = menu
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let steps = if escape_row == Some(index as isize) {
                    key_steps_str(&[key::ESCAPE])
                } else {
                    vec![AnswerStep::text(row.number.to_string())]
                };
                (row.label.clone(), steps)
            })
            .collect();
        choices.push(("Enter".to_string(), key_steps_str(&[key::ENTER])));
        choices.push(("Esc".to_string(), key_steps_str(&[key::ESCAPE])));

        let body = without_line(&above, question.as_deref());
        let hashed = steady_fields(agent, question.as_deref(), body.as_deref(), &steady);
        let parsed = finish_prompt(
            agent,
            PromptDraft {
                kind: PromptKind::Menu,
                fallback: Some(true),
                hash_fallback_after_kind: true,
                title: own("Waiting for your answer").into(),
                question: match question {
                    Some(q) => q.into(),
                    None => own("The agent is waiting for your answer.").into(),
                },
                body: body.map(Into::into),
                options: choices
                    .iter()
                    .map(|(label, _)| PromptDraftOption::new(label.clone(), None))
                    .collect(),
                multi_select: false,
                custom_option_index: None,
                ..Default::default()
            },
            PromptInternal {
                responder: "fallback-menu".to_string(),
                menu_labels: choices.iter().map(|(label, _)| label.clone()).collect(),
                selected_index: 0,
                reject_with_escape_index: escape_row,
                option_steps: Some(choices.into_iter().map(|(_, s)| s).collect()),
                ..Default::default()
            },
            hashed,
        );
        return screen_card(&lines, &shown, &steady, parsed, None);
    }

    let last_start = shown.len().saturating_sub(16);
    let last: Vec<String> = shown[last_start..]
        .iter()
        .map(|&index| clean_line(&lines[index]))
        .collect();
    let last_is_not_prompt = last
        .last()
        .is_some_and(|l| not_prompt_re.is_some_and(|re| re.is_match(l)));
    let hints: Vec<&String> = if last_is_not_prompt {
        Vec::new()
    } else {
        let h_start = last.len().saturating_sub(2);
        last[h_start..]
            .iter()
            .filter(|line| !not_prompt_re.is_some_and(|re| re.is_match(line)))
            .collect()
    };
    let question = last
        .iter()
        .rev()
        .find(|line| asked_re.is_some_and(|re| re.is_match(line)))
        .or_else(|| last.last())
        .cloned();

    let grok_reject: Option<(String, String)> = if agent == "grok" {
        grok_permission_panel(&shown_clean).and_then(|panel| {
            let rejects: Vec<&String> = panel
                .iter()
                .filter(|line| grok_reject_re.is_some_and(|re| re.is_match(line)))
                .collect();
            let proceeds = panel
                .iter()
                .filter(|line| grok_proceed_re.is_some_and(|re| re.is_match(line)))
                .count();
            if rejects.len() == 1 && proceeds == 1 {
                let caps = grok_reject_re?.captures(rejects[0])?;
                Some((
                    caps.get(1)?.as_str().to_string(),
                    caps.get(2)?.as_str().to_string(),
                ))
            } else {
                None
            }
        })
    } else {
        None
    };

    let mut choices: Vec<(CardWords, Vec<AnswerStep>)> = Vec::new();
    if hints
        .iter()
        .any(|line| yes_no_re.is_some_and(|re| re.is_match(line)))
    {
        choices.push((own("Yes (y)").into(), vec![AnswerStep::text("y")]));
        choices.push((own("No (n)").into(), vec![AnswerStep::text("n")]));
    }
    if hints
        .iter()
        .any(|line| arrows_re.is_some_and(|re| re.is_match(line)))
    {
        choices.push(("↑".into(), key_steps_str(&[key::UP])));
        choices.push(("↓".into(), key_steps_str(&[key::DOWN])));
    }
    choices.push(("Enter".into(), key_steps_str(&[key::ENTER])));
    match grok_reject {
        Some((num, label)) => choices.push((label.into(), vec![AnswerStep::text(num)])),
        None => choices.push(("Esc".into(), key_steps_str(&[key::ESCAPE]))),
    }

    let body = without_line(&last, question.as_deref());
    let hashed = steady_fields(agent, question.as_deref(), body.as_deref(), &steady);
    let menu_labels: Vec<String> = choices.iter().map(|(label, _)| english_of(label)).collect();
    let options: Vec<PromptDraftOption> = choices
        .iter()
        .map(|(label, _)| PromptDraftOption::new(label.clone(), None))
        .collect();
    let option_steps: Vec<Vec<AnswerStep>> = choices.into_iter().map(|(_, s)| s).collect();

    let parsed = finish_prompt(
        agent,
        PromptDraft {
            kind: PromptKind::Menu,
            fallback: Some(true),
            hash_fallback_after_kind: true,
            title: own("Waiting for input").into(),
            question: match question {
                Some(q) => q.into(),
                None => own("The agent is waiting for input.").into(),
            },
            body: body.map(Into::into),
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "fallback-keys".to_string(),
            menu_labels,
            selected_index: 0,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            option_steps: Some(option_steps),
            ..Default::default()
        },
        hashed,
    );
    screen_card(&lines, &shown, &steady, parsed, None)
}

pub fn parse_fallback_prompt(agent: &str, screen: &str) -> InteractivePrompt {
    public_prompt(&parse_fallback_parsed_prompt(agent, screen))
}

pub fn without_echoed_devin_draft(before: &str, after: &str, draft: &str) -> String {
    static PROMPT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static RULE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static START_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let Some(prompt_re) = cached_regex(&PROMPT_RE, r"^❭(?: Ask Devin\b.*)?$") else {
        return after.to_string();
    };
    let Some(rule_re) = cached_regex(&RULE_RE, r"^─{10,}$") else {
        return after.to_string();
    };
    let Some(start_re) = cached_regex(&START_RE, r"^❭(?: |$)") else {
        return after.to_string();
    };

    let earlier = plain_lines(before, true);
    let Some(prompt) = find_last_index(&earlier, |row, _| prompt_re.is_match(row)) else {
        return after.to_string();
    };
    let Some(rule) = prompt.checked_sub(1).and_then(|i| earlier.get(i)) else {
        return after.to_string();
    };
    if !rule_re.is_match(rule) || earlier.get(prompt + 1) != Some(rule) {
        return after.to_string();
    }

    let current = plain_lines(after, true);
    let Some(start) = find_last_index(&current, |row, index| {
        start_re.is_match(row) && index.checked_sub(1).and_then(|i| current.get(i)) == Some(rule)
    }) else {
        return after.to_string();
    };
    let Some(end_rel) = current[start + 1..].iter().position(|row| row == rule) else {
        return after.to_string();
    };
    let end = start + 1 + end_rel;

    let joined = current[start..end].join("\n");
    let echo = joined.strip_prefix('❭').unwrap_or(&joined);
    let strip_ws = |s: &str| -> String {
        s.chars()
            .filter(|&c| !js_blank::is_js_whitespace(c))
            .collect()
    };
    if strip_ws(echo) == strip_ws(draft) {
        let mut kept = Vec::with_capacity(start + (current.len() - end));
        kept.extend_from_slice(&current[..start]);
        kept.extend_from_slice(&current[end..]);
        kept.join("\n")
    } else {
        after.to_string()
    }
}

pub fn agent_picker_owns_screen(screen: &str) -> bool {
    static MOVE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CHOOSE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CURSOR_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let Some(move_re) = cached_regex(&MOVE_RE, PICKER_MOVE_PATTERN) else {
        return false;
    };
    let Some(choose_re) = cached_regex(&CHOOSE_RE, PICKER_CHOOSE_PATTERN) else {
        return false;
    };
    let Some(cursor_re) = cached_regex(&CURSOR_RE, PICKER_CURSOR_ROW_PATTERN) else {
        return false;
    };

    let shown: Vec<String> = plain_lines(screen, false)
        .into_iter()
        .map(|l| clean_line(&l))
        .filter(|l| !l.is_empty() && !is_divider(l))
        .collect();
    let is_hint = |line: &str| move_re.is_match(line) && choose_re.is_match(line);

    let mut starts: Vec<usize> = Vec::new();
    for offset in [2usize, 1] {
        if let Some(start) = shown.len().checked_sub(offset)
            && is_hint(&shown[start])
        {
            starts.push(start);
        }
    }
    for offset in [2usize, 3] {
        if let Some(start) = shown.len().checked_sub(offset)
            && let (Some(head), Some(tail)) = (shown.get(start), shown.get(start + 1))
            && (is_hint(&format!("{head} {tail}")) || is_hint(&format!("{head}{tail}")))
        {
            starts.push(start);
        }
    }

    starts.into_iter().any(|end| {
        shown[end.saturating_sub(8)..end]
            .iter()
            .any(|line| cursor_re.is_match(line))
    })
}

pub fn readers() -> Vec<DialogReader> {
    vec![
        dialog_reader(
            "fallback-menu",
            &["*"],
            1000,
            |_, _| None,
            DialogReaderOptions {
                reread: Some(RereadMode::None),
                list: Some(ListMode::None),
                ..Default::default()
            },
        ),
        dialog_reader(
            "fallback-keys",
            &["*"],
            1000,
            |_, _| None,
            DialogReaderOptions {
                reread: Some(RereadMode::None),
                list: Some(ListMode::None),
                ..Default::default()
            },
        ),
    ]
}
