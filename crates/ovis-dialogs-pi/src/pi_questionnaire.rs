use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::core_compat::pi_ask_tabs::pi_active_tab;
use crate::core_compat::shared::{
    AnswerStep, CardWords, DialogReader, DialogReaderOptions, HashedOverrides,
    InteractivePromptAnswer, InteractivePromptStep, ListMode, ParsedPrompt, PromptDraft,
    PromptDraftOption, PromptDraftStep, PromptInternal, PromptKind, RereadMode, TabIdentity,
    byte_to_utf16_index, cached_regex, dialog_reader, finish_prompt, key, key_steps, key_steps_str,
    navigation_keys, prompt_line_re, strip_ansi,
};
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end};

pub const MAX_QUESTIONNAIRE_SCREEN_CHARS: usize = 64 * 1024;
const MAX_QUESTIONNAIRE_SCREEN_LINES: usize = 512;

const SINGLE: &str = "↑↓ navigate • Enter select • Esc cancel";
const MULTI: &str = "Tab/←→ navigate • ↑↓ select • Enter confirm • Esc cancel";
const INPUT: &str = "Enter to submit • Esc to cancel";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionnaireOption {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionnaireQuestion {
    pub id: String,
    pub label: String,
    pub prompt: String,
    pub options: Vec<QuestionnaireOption>,
    pub allow_other: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiQuestionnaire {
    pub id: String,
    pub questions: Vec<QuestionnaireQuestion>,
}

fn rule_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^─{8,}$")
}

fn editor_rule_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^ ─{6,}$")
}

fn stats_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"\d+(?:\.\d+)?%/\d")
}

fn folder_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:[A-Za-z]:[\\/]|[~\/])")
}

fn cursor_apc_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"\x1b_pi:[^\x07]*\x07")
}

fn screen_single_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"↑↓navigate•Enterselect(?:•Esc(?:cancel)?)?$")
}

fn screen_multi_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"Tab/←→navigate•↑↓select(?:•Enterconfirm(?:•Esc(?:cancel)?)?)?$",
    )
}

fn screen_input_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"Entertosubmit•Esc(?:tocancel)?$")
}

fn row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(> | {2})(\d+)\. (.*)$")
}

fn first_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:> | {2})1\. ")
}

fn compact(text: &str) -> String {
    text.chars().filter(|c| !is_js_whitespace(*c)).collect()
}

fn same(a: &str, b: &str) -> bool {
    compact(a) == compact(b)
}

fn is_rule(line: &str) -> bool {
    rule_re().is_some_and(|re| re.is_match(line))
}

fn pi_stats(line: &str) -> bool {
    stats_re().is_some_and(|re| re.is_match(line)) && !js_trim(line).starts_with(['>', '›', '❯'])
}

fn pi_folder(line: &str) -> bool {
    folder_re().is_some_and(|re| re.is_match(line))
}

fn pi_status(lines: &[String], at: usize) -> bool {
    if cfg!(windows) || at < 2 {
        return false;
    }
    let current = lines.get(at).map_or("", String::as_str);
    let prev1 = lines.get(at - 1).map_or("", String::as_str);
    let prev2 = lines.get(at - 2).map_or("", String::as_str);
    !pi_stats(current)
        && !prompt_line_re().is_some_and(|re| re.is_match(js_trim(current)))
        && pi_stats(prev1)
        && pi_folder(prev2)
}

fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().map(char::len_utf16).sum()
    }
}

fn slice_last_utf16(s: &str, max_units: usize) -> &str {
    if s.is_ascii() {
        let start = s.len().saturating_sub(max_units);
        return &s[start..];
    }
    let mut units = 0usize;
    let mut byte_start = s.len();
    for (idx, ch) in s.char_indices().rev() {
        let w = ch.len_utf16();
        if units + w > max_units {
            break;
        }
        units += w;
        byte_start = idx;
    }
    &s[byte_start..]
}

pub fn is_pi_questionnaire_screen(screen: &str) -> bool {
    let tail_slice = slice_last_utf16(screen, 8192);
    let plain = strip_ansi(tail_slice);
    let mut lines: Vec<String> = plain
        .split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            js_trim(line).to_string()
        })
        .filter(|line| !line.is_empty())
        .collect();
    if !lines.is_empty() && pi_status(&lines, lines.len() - 1) {
        lines.pop();
    }
    if lines.len() >= 2 {
        let last = lines[lines.len() - 1].as_str();
        let prev = lines[lines.len() - 2].as_str();
        if stats_re().is_some_and(|re| re.is_match(last))
            && !last.starts_with(['>', '›', '❯'])
            && folder_re().is_some_and(|re| re.is_match(prev))
        {
            lines.truncate(lines.len() - 2);
        }
    }
    if lines.last().is_some_and(|line| is_rule(line)) {
        lines.pop();
    }
    let start = lines.len().saturating_sub(32);
    let tail = compact(&lines[start..].join(" "));
    screen_single_tail_re().is_some_and(|re| re.is_match(&tail))
        || screen_multi_tail_re().is_some_and(|re| re.is_match(&tail))
        || screen_input_tail_re().is_some_and(|re| re.is_match(&tail))
}

fn suffix_start(lines: &[String], text: &str) -> Option<usize> {
    let wanted = compact(text);
    let mut end = wanted.len();
    let mut at = lines.len();
    while at > 0 && end > 0 {
        at -= 1;
        let line = compact(&lines[at]);
        if line.len() > end || !wanted[..end].ends_with(&line) {
            return None;
        }
        end -= line.len();
    }
    if end > 0 { None } else { Some(at) }
}

fn is_valid_text(value: &serde_json::Value, allow_empty: bool) -> Option<&str> {
    let s = value.as_str()?;
    if (!allow_empty && is_js_blank(s)) || utf16_len(s) > 12_000 {
        return None;
    }
    if s.chars().any(|c| {
        let cp = c as u32;
        cp <= 0x08 || (0x0B..=0x1F).contains(&cp) || (0x7F..=0x9F).contains(&cp)
    }) {
        return None;
    }
    Some(s)
}

pub fn pi_questionnaire_of(id: &str, args: &serde_json::Value) -> Option<PiQuestionnaire> {
    let raw = args.as_object()?.get("questions")?.as_array()?;
    if raw.is_empty() || raw.len() > 32 {
        return None;
    }
    let mut questions: Vec<QuestionnaireQuestion> = Vec::with_capacity(raw.len());
    for q_val in raw {
        let q = q_val.as_object()?;
        let q_id = is_valid_text(q.get("id")?, false)?;
        if questions.iter().any(|other| other.id == q_id) {
            return None;
        }
        let prompt = is_valid_text(q.get("prompt")?, false)?;
        let label_raw = match q.get("label") {
            None => None,
            Some(v) => Some(is_valid_text(v, true)?),
        };
        let allow_other = match q.get("allowOther") {
            None => true,
            Some(v) => v.as_bool()?,
        };
        let raw_options = q.get("options")?.as_array()?;
        if raw_options.len() > 64 {
            return None;
        }
        let label = match label_raw {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => format!("Q{}", questions.len() + 1),
        };
        if raw.len() > 1
            && label
                .chars()
                .any(|c| matches!(c, '□' | '■' | '✓' | '←' | '→' | '\r' | '\n'))
        {
            return None;
        }
        let mut options: Vec<QuestionnaireOption> = Vec::with_capacity(raw_options.len());
        for o_val in raw_options {
            let o = o_val.as_object()?;
            let value = is_valid_text(o.get("value")?, true)?.to_string();
            let o_label = is_valid_text(o.get("label")?, false)?.to_string();
            let description = match o.get("description") {
                None => None,
                Some(v) => Some(is_valid_text(v, true)?.to_string()),
            };
            options.push(QuestionnaireOption {
                value,
                label: o_label,
                description,
            });
        }
        if options.is_empty() && !allow_other {
            return None;
        }
        questions.push(QuestionnaireQuestion {
            id: q_id.to_string(),
            label,
            prompt: prompt.to_string(),
            options,
            allow_other,
        });
    }
    let unique_labels: HashSet<String> = questions.iter().map(|q| compact(&q.label)).collect();
    if unique_labels.len() != questions.len() {
        return None;
    }
    Some(PiQuestionnaire {
        id: id.to_string(),
        questions,
    })
}

fn find_char_subslice(haystack: &[char], needle: &[char], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(from);
    }
    if from >= haystack.len() || needle.len() > haystack.len() - from {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|pos| from + pos)
}

fn is_continuation_line(line: &str) -> bool {
    if let Some(rest) = line.strip_prefix("     ")
        && rest.chars().next().is_some_and(|c| !is_js_whitespace(c))
    {
        return true;
    }
    if let Some(rest) = line.strip_prefix("  ")
        && rest.chars().next().is_some_and(|c| !is_js_whitespace(c))
    {
        return true;
    }
    false
}

fn slice_after_first_char(line: &str) -> &str {
    match line.chars().next() {
        Some(ch) => &line[ch.len_utf8()..],
        None => "",
    }
}

pub fn parse_pi_questionnaire(
    screen: &str,
    source: Option<&PiQuestionnaire>,
) -> Option<ParsedPrompt> {
    let source = source?;
    if utf16_len(screen) > MAX_QUESTIONNAIRE_SCREEN_CHARS {
        return None;
    }
    let cleaned = match cursor_apc_re() {
        Some(re) => re.replace_all(screen, "").into_owned(),
        None => screen.to_string(),
    };
    let raw: Vec<String> = cleaned
        .split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            js_trim_end(line).to_string()
        })
        .collect();
    if raw.len() > MAX_QUESTIONNAIRE_SCREEN_LINES {
        return None;
    }
    let lines: Vec<String> = raw.iter().map(|line| strip_ansi(line)).collect();
    let mut bottom = lines.len() as isize - 1;
    while bottom >= 0 && lines[bottom as usize].is_empty() {
        bottom -= 1;
    }
    if bottom < 0 {
        return None;
    }
    if !is_rule(&lines[bottom as usize]) && pi_status(&lines, bottom as usize) {
        bottom -= 1;
    }
    if bottom < 0 {
        return None;
    }
    if !is_rule(&lines[bottom as usize]) {
        let b_line = lines[bottom as usize].as_str();
        let prev_line = if bottom >= 1 {
            lines[(bottom - 1) as usize].as_str()
        } else {
            ""
        };
        if !stats_re().is_some_and(|re| re.is_match(b_line))
            || js_trim(b_line).starts_with(['>', '›', '❯'])
            || !folder_re().is_some_and(|re| re.is_match(prev_line))
        {
            return None;
        }
        bottom -= 2;
        while bottom >= 0 && lines[bottom as usize].is_empty() {
            bottom -= 1;
        }
    }
    if bottom < 0 || !is_rule(&lines[bottom as usize]) {
        return None;
    }
    let bottom = bottom as usize;
    let mut top = bottom as isize - 1;
    while top >= 0 && !is_rule(&lines[top as usize]) {
        top -= 1;
    }
    if top < 0 {
        return None;
    }
    let top = top as usize;
    if lines[top] != lines[bottom] {
        return None;
    }
    let body = &lines[top + 1..bottom];
    let multi = source.questions.len() > 1;
    let mut index = 0usize;
    let mut tabs: Option<Vec<InteractivePromptStep>> = None;
    let mut tab_identity = String::new();
    let mut offset = 0usize;

    if multi {
        let end = body.iter().position(|line| is_js_blank(line))?;
        if end < 1 {
            return None;
        }
        let bar = raw[top + 1..top + 1 + end].join(" ");
        let plain = strip_ansi(&bar);
        let marks: Vec<(char, usize)> = plain
            .char_indices()
            .filter_map(|(b_idx, ch)| {
                if matches!(ch, '□' | '■' | '✓') {
                    Some((ch, byte_to_utf16_index(&plain, b_idx)))
                } else {
                    None
                }
            })
            .collect();
        if marks.len() != source.questions.len() + 1 {
            return None;
        }
        if marks.last().is_none_or(|(ch, _)| *ch != '✓') {
            return None;
        }
        if marks[..marks.len() - 1]
            .iter()
            .any(|(ch, _)| !matches!(ch, '□' | '■'))
        {
            return None;
        }
        let mut expected_bar = String::from("← ");
        for (at, q) in source.questions.iter().enumerate() {
            if at > 0 {
                expected_bar.push(' ');
            }
            expected_bar.push(marks[at].0);
            expected_bar.push(' ');
            expected_bar.push_str(&q.label);
        }
        expected_bar.push_str(" ✓ Submit →");
        if !same(&plain, &expected_bar) {
            return None;
        }
        let mark_positions: Vec<usize> = marks.iter().map(|(_, pos)| *pos).collect();
        let active = pi_active_tab(&bar, &mark_positions, false)?;
        index = active;
        let all = marks[..marks.len() - 1].iter().all(|(ch, _)| *ch == '■');
        let mut built_tabs: Vec<InteractivePromptStep> =
            Vec::with_capacity(source.questions.len() + 1);
        for (at, q) in source.questions.iter().enumerate() {
            built_tabs.push(InteractivePromptStep {
                label: q.label.clone(),
                answered: marks[at].0 == '■',
                current: index == at,
                can_navigate: Some(true),
            });
        }
        built_tabs.push(InteractivePromptStep {
            label: "Submit".to_string(),
            answered: false,
            current: index == source.questions.len(),
            can_navigate: Some(all),
        });
        let pairs: Vec<(&str, bool)> = built_tabs
            .iter()
            .map(|tab| (tab.label.as_str(), tab.answered))
            .collect();
        tab_identity = serde_json::to_string(&pairs).unwrap_or_default();
        tabs = Some(built_tabs);
        offset = end + 1;
    }

    let content = &body[offset..];
    let hint = if index == source.questions.len() || multi {
        MULTI
    } else {
        SINGLE
    };
    let joined = compact(&content.join(" "));
    let input_mode = joined.ends_with(&compact(INPUT));
    let expected_hint = if input_mode { INPUT } else { hint };
    if !joined.ends_with(&compact(expected_hint)) {
        return None;
    }
    let hint_start = suffix_start(content, expected_hint)?;
    if hint_start == 0 {
        return None;
    }
    let mut own: Vec<String> = content[..hint_start].to_vec();
    while own.last().is_some_and(|line| is_js_blank(line)) {
        own.pop();
    }

    let pi_ask_form = tabs.as_ref().map(|_| TabIdentity {
        identity: format!("{}\0{}", source.id, tab_identity),
        index,
    });
    let hashed = HashedOverrides {
        call: Some(format!("{}\0{}\0{}", source.id, index, tab_identity)),
        steps: Some(None),
        can_step_back: Some(None),
        ..HashedOverrides::default()
    };

    if index == source.questions.len() {
        if input_mode {
            return None;
        }
        if own.is_empty() || js_trim(&own.remove(0)) != "Ready to submit" {
            return None;
        }
        let tabs_ref = tabs.as_ref()?;
        let answered = &tabs_ref[..tabs_ref.len() - 1];
        let missing: Vec<&InteractivePromptStep> =
            answered.iter().filter(|tab| !tab.answered).collect();
        let caption = if missing.is_empty() {
            "Press Enter to submit".to_string()
        } else {
            format!(
                "Unanswered: {}",
                missing
                    .iter()
                    .map(|tab| tab.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let caption_start = suffix_start(&own, &caption)?;
        let summary = own[..caption_start]
            .iter()
            .map(|line| js_trim(line))
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let mut dense_chars: Vec<char> = Vec::new();
        let mut positions: Vec<usize> = Vec::new();
        for (b_idx, ch) in summary.char_indices() {
            if !is_js_whitespace(ch) {
                dense_chars.push(ch);
                positions.push(b_idx);
            }
        }
        let wrote_prefix: Vec<char> = "(wrote)".chars().collect();
        let mut answers: Vec<InteractivePromptAnswer> = Vec::with_capacity(answered.len());
        let mut at = 0usize;
        for (question_index, tab) in answered.iter().enumerate() {
            if !tab.answered {
                answers.push(InteractivePromptAnswer {
                    question: Some(tab.label.clone()),
                    answer: None,
                    note: None,
                });
                continue;
            }
            let prefix_chars: Vec<char> = format!("{}:", compact(&tab.label)).chars().collect();
            if !dense_chars[at..].starts_with(&prefix_chars) {
                return None;
            }
            at += prefix_chars.len();
            let next = answered[question_index + 1..]
                .iter()
                .find(|other| other.answered);
            let next_prefix: Option<Vec<char>> =
                next.map(|n| format!("{}:", compact(&n.label)).chars().collect());
            let end = match &next_prefix {
                Some(np) => find_char_subslice(&dense_chars, np, at)?,
                None => dense_chars.len(),
            };
            if end <= at {
                return None;
            }
            if let Some(np) = &next_prefix
                && find_char_subslice(&dense_chars, np, end + 1).is_some()
            {
                return None;
            }
            let start_byte = *positions.get(at)?;
            let end_byte = positions.get(end).copied().unwrap_or(summary.len());
            let rendered = js_trim(&summary[start_byte..end_byte]);
            let mut answer = rendered.replace('\n', " ");
            let q = source.questions.get(question_index)?;
            if dense_chars[at..end].starts_with(&wrote_prefix) {
                let custom_start = *positions.get(at + 7)?;
                let custom = js_trim(&summary[custom_start..end_byte]);
                if custom.is_empty() {
                    return None;
                }
                answer = format!("(wrote) {}", custom.replace('\n', " "));
            } else {
                let exact: Vec<&QuestionnaireOption> = if rendered.contains('\n') {
                    Vec::new()
                } else {
                    q.options
                        .iter()
                        .filter(|option| option.label == rendered)
                        .collect()
                };
                let candidates: Vec<&QuestionnaireOption> = if !exact.is_empty() {
                    exact
                } else {
                    q.options
                        .iter()
                        .filter(|option| same(&option.label, &answer))
                        .collect()
                };
                if candidates.len() != 1 {
                    return None;
                }
                answer = candidates[0].label.clone();
            }
            answers.push(InteractivePromptAnswer {
                question: Some(tab.label.clone()),
                answer: Some(answer),
                note: None,
            });
            at = end;
        }
        if at != dense_chars.len() {
            return None;
        }
        let draft_steps: Vec<PromptDraftStep> = tabs_ref
            .iter()
            .map(|t| PromptDraftStep {
                label: CardWords::Plain(t.label.clone()),
                answered: t.answered,
                current: t.current,
                can_navigate: t.can_navigate,
            })
            .collect();
        let options = if missing.is_empty() {
            vec![
                PromptDraftOption {
                    action: None,
                    label: CardWords::Plain("Submit answers".to_string()),
                    description: None,
                    recommended: None,
                },
                PromptDraftOption {
                    action: None,
                    label: CardWords::Plain("Cancel".to_string()),
                    description: None,
                    recommended: None,
                },
            ]
        } else {
            vec![PromptDraftOption {
                action: None,
                label: CardWords::Plain("Cancel".to_string()),
                description: None,
                recommended: None,
            }]
        };
        let option_steps = if missing.is_empty() {
            vec![key_steps_str(&[key::ENTER]), key_steps_str(&[key::ESCAPE])]
        } else {
            vec![key_steps_str(&[key::ESCAPE])]
        };
        return Some(finish_prompt(
            "pi",
            PromptDraft {
                kind: PromptKind::Question,
                title: CardWords::Plain("Review your answers".to_string()),
                question: CardWords::Plain(if missing.is_empty() {
                    "Submit these answers?".to_string()
                } else {
                    caption
                }),
                body: None,
                options,
                multi_select: false,
                custom_option_index: None,
                steps: Some(draft_steps),
                answers: Some(answers),
                can_step_back: Some(true),
                hash_answers_before_options: true,
                ..PromptDraft::default()
            },
            PromptInternal {
                pi_ask_form,
                responder: "pi-questionnaire-submit".to_string(),
                menu_labels: Vec::new(),
                selected_index: 0,
                option_steps: Some(option_steps),
                ..PromptInternal::default()
            },
            hashed,
        ));
    }

    let q = source.questions.get(index)?;
    let fr_re = first_row_re()?;
    let first = own.iter().position(|line| fr_re.is_match(line))?;
    if !same(&own[..first].join(" "), &q.prompt) {
        return None;
    }

    let mut editor_rows: Option<Vec<String>> = None;
    if input_mode {
        let answer_at = own
            .iter()
            .position(|line| js_trim(line) == "Your answer:")?;
        if !q.allow_other || answer_at < first {
            return None;
        }
        let editor_non_blank = own[answer_at + 1..]
            .iter()
            .filter(|line| !is_js_blank(line))
            .count();
        let mut drawing_start = answer_at + 1;
        while drawing_start < own.len() && is_js_blank(&own[drawing_start]) {
            drawing_start += 1;
        }
        let drawing = &own[drawing_start..];
        let er_re = editor_rule_re()?;
        if editor_non_blank < 2
            || drawing.is_empty()
            || !er_re.is_match(&drawing[0])
            || drawing.last() != drawing.first()
        {
            return None;
        }
        let rows_vec: Vec<String> = drawing[1..drawing.len() - 1]
            .iter()
            .map(|line| js_trim_end(slice_after_first_char(line)).to_string())
            .collect();
        editor_rows = Some(rows_vec);
        own.truncate(answer_at);
        while own.last().is_some_and(|line| is_js_blank(line)) {
            own.pop();
        }
    }

    struct ExpectedOpt<'a> {
        label: &'a str,
        description: &'a str,
    }
    let mut expected: Vec<ExpectedOpt<'_>> = q
        .options
        .iter()
        .map(|o| ExpectedOpt {
            label: o.label.as_str(),
            description: o.description.as_deref().unwrap_or(""),
        })
        .collect();
    if q.allow_other {
        expected.push(ExpectedOpt {
            label: "Type something.",
            description: "",
        });
    }

    struct ParsedRow {
        label: String,
        description: String,
        selected: bool,
    }
    let r_re = row_re()?;
    let mut rows: Vec<ParsedRow> = Vec::new();
    let mut in_description = false;
    for line in &own[first..] {
        if is_js_blank(line) {
            continue;
        }
        if let Some(caps) = r_re.captures(line) {
            let num: usize = caps.get(2)?.as_str().parse().ok()?;
            if num != rows.len() + 1 {
                return None;
            }
            let prefix = caps.get(1)?.as_str();
            let text = caps.get(3)?.as_str();
            rows.push(ParsedRow {
                label: text.to_string(),
                description: String::new(),
                selected: prefix == "> ",
            });
            in_description = false;
        } else {
            let row = rows.last_mut()?;
            if !is_continuation_line(line) {
                return None;
            }
            if line.starts_with("     ") {
                in_description = true;
            }
            let trimmed = js_trim(line);
            if in_description {
                row.description.push(' ');
                row.description.push_str(trimmed);
            } else {
                row.label.push(' ');
                row.label.push_str(trimmed);
            }
        }
    }

    if rows.len() != expected.len() || rows.iter().filter(|row| row.selected).count() != 1 {
        return None;
    }
    let cursor = rows.iter().position(|row| row.selected)?;
    if input_mode && cursor != expected.len() - 1 {
        return None;
    }
    for (at, row) in rows.iter().enumerate() {
        let exp_label = if input_mode && at == cursor {
            format!("{} ✎", expected[at].label)
        } else {
            expected[at].label.to_string()
        };
        if !same(&row.label, &exp_label) || !same(&row.description, expected[at].description) {
            return None;
        }
    }

    let custom = if q.allow_other {
        Some(q.options.len())
    } else {
        None
    };

    let (draft_steps, can_step_back) = match &tabs {
        Some(t) => {
            let steps_vec: Vec<PromptDraftStep> = t
                .iter()
                .map(|tab| PromptDraftStep {
                    label: CardWords::Plain(tab.label.clone()),
                    answered: tab.answered,
                    current: tab.current,
                    can_navigate: if input_mode {
                        Some(false)
                    } else {
                        tab.can_navigate
                    },
                })
                .collect();
            (Some(steps_vec), Some(!input_mode && index > 0))
        }
        None => (None, None),
    };

    let custom_steps: Option<crate::core_compat::shared::CustomStepsFn> =
        custom.map(|custom_idx| {
            let fn_arc: crate::core_compat::shared::CustomStepsFn =
                Arc::new(move |text: &str, _picked: Option<&[usize]>| {
                    let mut steps =
                        key_steps(&navigation_keys(custom_idx as isize - cursor as isize));
                    steps.extend(key_steps_str(&[key::ENTER]));
                    steps.push(AnswerStep::text(text));
                    steps.extend(key_steps_str(&[key::ENTER]));
                    steps
                });
            fn_arc
        });

    let (pi_questionnaire_input, pi_questionnaire_input_rows) = match editor_rows {
        Some(er) => (Some(er.join("")), Some(er)),
        None => (None, None),
    };

    Some(finish_prompt(
        "pi",
        PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Plain(if multi {
                q.label.clone()
            } else {
                String::new()
            }),
            question: CardWords::Plain(q.prompt.clone()),
            body: None,
            options: q
                .options
                .iter()
                .map(|option| PromptDraftOption {
                    action: None,
                    label: CardWords::Plain(option.label.clone()),
                    description: option.description.clone().map(CardWords::Plain),
                    recommended: None,
                })
                .collect(),
            multi_select: false,
            custom_option_index: custom,
            steps: draft_steps,
            can_step_back,
            ..PromptDraft::default()
        },
        PromptInternal {
            pi_ask_form,
            responder: "pi-questionnaire-question".to_string(),
            menu_labels: expected.iter().map(|opt| opt.label.to_string()).collect(),
            selected_index: cursor as isize,
            custom_menu_index: custom,
            pi_questionnaire_input,
            pi_questionnaire_input_rows,
            custom_steps,
            ..PromptInternal::default()
        },
        hashed,
    ))
}

pub fn readers() -> Vec<DialogReader> {
    ["pi-questionnaire-question", "pi-questionnaire-submit"]
        .into_iter()
        .map(|id| {
            dialog_reader(
                id,
                &["pi"],
                84,
                |_screen, _ctx| None,
                DialogReaderOptions {
                    reread: Some(RereadMode::EachMove),
                    list: Some(ListMode::None),
                    ..DialogReaderOptions::default()
                },
            )
        })
        .collect()
}

/// Editor word wrapping trims whitespace at row ends. Match every visible character in
/// order, permitting only that invisible whitespace between wrapped rows, never within one.
pub fn pi_questionnaire_input_matches(shown: &ParsedPrompt, draft: &str) -> bool {
    let Some(rows) = &shown.pi_questionnaire_input_rows else {
        return false;
    };
    if rows.is_empty() {
        return false;
    }
    let mut at = 0usize;
    for (index, row) in rows.iter().enumerate() {
        let Some(rest) = draft.get(at..) else {
            return false;
        };
        if !rest.starts_with(row.as_str()) {
            return false;
        }
        at += row.len();
        if index < rows.len() - 1 {
            let next_row = &rows[index + 1];
            while let Some(rem) = draft.get(at..) {
                if rem.starts_with(' ') && !rem.starts_with(next_row.as_str()) {
                    at += 1;
                } else {
                    break;
                }
            }
        }
    }
    at == draft.len()
}
