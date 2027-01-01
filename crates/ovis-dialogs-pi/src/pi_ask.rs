use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::Serialize;

use crate::core_compat::pi_ask_tabs::{PiAskTabs, pi_ask_tabs};
use crate::core_compat::shared::{
    AnswerStep, CardWords, DialogReader, DialogReaderOptions, HashedOverrides,
    InteractivePromptAnswer, ListMode, OmoAsk, ParsedPrompt, PromptDraft, PromptDraftOption,
    PromptDraftStep, PromptInternal, PromptKind, RereadMode, TabIdentity, cached_regex, clean_line,
    dialog_reader, find_last_index, finish_prompt, key, key_steps, key_steps_str, navigation_keys,
    normalize_text, own, strip_ansi, toggle_multi_select_keys,
};
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end, js_trim_start};

const OTHER: &str = "Type something.";

const JS_WS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

fn hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^Enter to select · ↑/↓ to navigate(?: ·.*|…)?$")
}

fn rule_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^─{8,}$")
}

fn row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| format!(r"^(❯ | {{2}})(\d+)\.{JS_WS}*(.*)$"));
    cached_regex(&RE, pat)
}

fn cursor_apc_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"\x1b_pi:[^\x07]*\x07")
}

fn tab_bar_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| format!(r"^{JS_WS}*←.*✓ Submit{JS_WS}*→$"));
    cached_regex(&RE, pat)
}

fn footer_folder_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:[A-Za-z]:[\\/]|[~\/])")
}

fn footer_stats_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"\d+(?:\.\d+)?%/\d")
}

fn box_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| format!(r"^\[([ ✔xX])\]{JS_WS}*(.*)$"));
    cached_regex(&RE, pat)
}

fn next_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^(?:❯ | {2})(?:Next|Submit)$")
}

fn summary_header_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| format!(r"^●{JS_WS}+(.*)$"));
    cached_regex(&RE, pat)
}

fn summary_value_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| format!(r"^→{JS_WS}*(.*)$"));
    cached_regex(&RE, pat)
}

fn has_blocked_frame_line(line: &str) -> bool {
    if line
        .chars()
        .any(|c| matches!(c, '│' | '┌' | '┐' | '└' | '┘'))
    {
        return true;
    }
    let trimmed = js_trim_start(line);
    trimmed.starts_with("Notes:")
        || trimmed.starts_with("Global note:")
        || trimmed.starts_with("Note for this answer:")
}

fn is_valid_description_line(line: &str) -> bool {
    let mut ws_count = 0usize;
    let mut has_non_ws = false;
    for ch in line.chars() {
        if is_js_whitespace(ch) {
            ws_count += 1;
        } else {
            has_non_ws = true;
            break;
        }
    }
    if ws_count < 2 || !has_non_ws {
        return false;
    }
    if line.contains('…') || line.contains("...") {
        return false;
    }
    let trimmed = js_trim_start(line);
    !trimmed.starts_with('↑') && !trimmed.starts_with('↓')
}

fn is_badge_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("  ") else {
        return false;
    };
    rest.chars().next().is_some_and(|ch| !is_js_whitespace(ch))
}

fn compact(text: &str) -> String {
    text.chars().filter(|c| !is_js_whitespace(*c)).collect()
}

fn same(a: &str, b: &str) -> bool {
    compact(a) == compact(b)
}

struct Frame {
    lines: Vec<String>,
    raw_lines: Vec<String>,
    hint: String,
    top: usize,
    bottom: usize,
    hint_index: usize,
}

fn form_tabs(frame: &Frame) -> Option<PiAskTabs> {
    let tb_re = tab_bar_re()?;
    let raw = frame.raw_lines[frame.top + 1..frame.bottom]
        .iter()
        .find(|line| tb_re.is_match(&strip_ansi(line)))?;
    pi_ask_tabs(raw)
}

fn frame(screen: &str) -> Option<Frame> {
    let cleaned_screen = match cursor_apc_re() {
        Some(re) => re.replace_all(screen, "").into_owned(),
        None => screen.to_string(),
    };
    let raw_lines: Vec<String> = cleaned_screen
        .split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            js_trim_end(line).to_string()
        })
        .collect();
    let lines: Vec<String> = raw_lines.iter().map(|line| strip_ansi(line)).collect();
    let h_re = hint_re()?;
    let hint_index = find_last_index(&lines, |line, _| h_re.is_match(js_trim(line)))?;
    let r_re = rule_re()?;
    let tail: Vec<&str> = lines[hint_index + 1..]
        .iter()
        .map(|line| js_trim(line))
        .filter(|line| !line.is_empty())
        .collect();
    if !tail.is_empty() {
        let footer = if r_re.is_match(tail[0]) {
            &tail[1..]
        } else {
            &tail[..]
        };
        if footer.len() != 2
            || !footer_folder_re().is_some_and(|re| re.is_match(footer[0]))
            || !footer_stats_re().is_some_and(|re| re.is_match(footer[1]))
            || footer[1].starts_with(['❯', '›', '>'])
        {
            return None;
        }
    }
    let bottom = find_last_index(&lines[..hint_index], |line, _| r_re.is_match(line))?;
    let top = find_last_index(&lines[..bottom], |line, _| r_re.is_match(line))?;
    if lines[top + 1..bottom]
        .iter()
        .any(|line| has_blocked_frame_line(line))
    {
        return None;
    }
    Some(Frame {
        hint: js_trim(&lines[hint_index]).to_string(),
        lines,
        raw_lines,
        top,
        bottom,
        hint_index,
    })
}

struct Row {
    label: String,
    description: Vec<String>,
    selected: bool,
    checked: bool,
    has_box: bool,
}

struct NextRow {
    label: String,
    selected: bool,
}

#[derive(Serialize)]
struct QuestionCallHash<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'a str>,
    #[serde(rename = "tabBar")]
    tab_bar: &'a str,
    tab: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checked: Option<&'a [usize]>,
}

fn question(frame: &Frame, expected: Option<&OmoAsk>) -> Option<ParsedPrompt> {
    let lines = &frame.lines;
    let top = frame.top;
    let bottom = frame.bottom;
    let hint = &frame.hint;
    let hint_index = frame.hint_index;

    if lines[bottom + 1..hint_index]
        .iter()
        .any(|line| !is_js_blank(line))
    {
        return None;
    }
    let r_re = row_re()?;
    let b_re = box_re()?;
    let n_re = next_row_re()?;

    let first = (top + 1..bottom).find(|&idx| r_re.is_match(&lines[idx]))?;
    let mut rows: Vec<Row> = Vec::new();
    let mut next: Option<NextRow> = None;

    for line in &lines[first..bottom] {
        if is_js_blank(line) {
            continue;
        }
        if let Some(caps) = r_re.captures(line) {
            let num: usize = caps.get(2)?.as_str().parse().ok()?;
            if next.is_some() || num != rows.len() + 1 {
                return None;
            }
            let prefix = caps.get(1)?.as_str();
            let rest = caps.get(3)?.as_str();
            if let Some(bcaps) = b_re.captures(rest) {
                let mark = bcaps.get(1)?.as_str();
                let label = bcaps.get(2)?.as_str().to_string();
                rows.push(Row {
                    label,
                    description: Vec::new(),
                    selected: prefix == "❯ ",
                    checked: mark != " ",
                    has_box: true,
                });
            } else {
                rows.push(Row {
                    label: rest.to_string(),
                    description: Vec::new(),
                    selected: prefix == "❯ ",
                    checked: false,
                    has_box: false,
                });
            }
        } else if n_re.is_match(line) {
            if next.is_some() {
                return None;
            }
            let trimmed = js_trim(line);
            let label = trimmed.strip_prefix("❯ ").unwrap_or(trimmed).to_string();
            next = Some(NextRow {
                label,
                selected: line.starts_with("❯ "),
            });
        } else {
            let row = rows.last_mut()?;
            if next.is_some() || !is_valid_description_line(line) {
                return None;
            }
            row.description.push(js_trim(line).to_string());
        }
    }

    let multi = rows.first().is_some_and(|row| row.has_box);
    if rows.len() < 3
        || rows.len() > 5
        || rows.iter().any(|row| row.has_box != multi)
        || (multi != next.is_some())
        || (!multi && hint.contains("Space to toggle"))
    {
        return None;
    }
    let selected_count = rows.iter().filter(|row| row.selected).count()
        + usize::from(next.as_ref().is_some_and(|n| n.selected));
    if selected_count != 1 {
        return None;
    }

    let other = rows.last()?;
    let typing = other.selected
        && (hint.contains("Shift+Enter for newline") || hint.contains("Ctrl+U to clear"));
    if other.label != OTHER && !typing && expected.is_none() {
        return None;
    }
    if !other.description.is_empty()
        || rows[..rows.len() - 1]
            .iter()
            .any(|row| row.label.is_empty() || row.label.ends_with('…'))
    {
        return None;
    }
    if multi && (other.checked || (typing && !is_js_blank(&other.label))) {
        return None;
    }

    let tb_re = tab_bar_re()?;
    let heading = &lines[top + 1..first];
    let tab_bar = heading
        .iter()
        .filter(|line| tb_re.is_match(line))
        .map(|line| js_trim(line))
        .collect::<Vec<_>>()
        .join(" ");
    let content: Vec<&String> = heading
        .iter()
        .filter(|line| !tb_re.is_match(line))
        .collect();
    let start = content.iter().position(|line| !is_js_blank(line))?;
    let badge = tab_bar.is_empty()
        && is_badge_line(content[start])
        && content.get(start + 1).is_none_or(|line| is_js_blank(line));
    let title = if badge {
        normalize_text(content[start])
    } else {
        String::new()
    };
    let text = normalize_text(
        &content[start + usize::from(badge)..]
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    );
    if text.is_empty() {
        return None;
    }

    let mut options: Vec<(String, Option<String>)> = rows[..rows.len() - 1]
        .iter()
        .map(|row| {
            let desc = if row.description.is_empty() {
                None
            } else {
                Some(normalize_text(&row.description.join(" ")))
            };
            (row.label.clone(), desc)
        })
        .collect();

    let selected_index = if next.as_ref().is_some_and(|n| n.selected) {
        rows.len() as isize
    } else {
        rows.iter()
            .position(|row| row.selected)
            .map_or(-1, |idx| idx as isize)
    };
    let checked: Vec<usize> = rows[..rows.len() - 1]
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| if row.checked { Some(idx) } else { None })
        .collect();
    let custom = rows.len() - 1;
    let tabs = form_tabs(frame);

    let mut confirmed: Option<usize> = None;
    if let Some(exp) = expected {
        let tabs_ref = tabs.as_ref()?;
        let tab_idx = tabs_ref.index?;
        let source = exp.questions.get(tab_idx)?;
        if !same(&source.question, &text)
            || source.multi_select != multi
            || tabs_ref.steps.len() != exp.questions.len() + 1
            || exp
                .questions
                .iter()
                .enumerate()
                .any(|(idx, q)| !same(&q.header, &tabs_ref.steps[idx].label))
            || source.options.len() != options.len()
            || source.options.iter().enumerate().any(|(idx, option)| {
                let with_mark = format!("{} ✔", option.label);
                (!same(&option.label, &options[idx].0) && !same(&with_mark, &options[idx].0))
                    || !same(
                        option.description.as_deref().unwrap_or(""),
                        options[idx].1.as_deref().unwrap_or(""),
                    )
            })
        {
            return None;
        }
        if let Some(marked) = source
            .options
            .iter()
            .enumerate()
            .position(|(idx, option)| !same(&option.label, &options[idx].0))
        {
            confirmed = Some(marked);
        }
        for (idx, option) in source.options.iter().enumerate() {
            options[idx].0 = option.label.clone();
        }
    }

    let navigable = tabs.as_ref().is_some_and(|t| t.index.is_some()) && !typing;
    let final_title = match tabs.as_ref().and_then(|t| t.index.map(|idx| (t, idx))) {
        Some((t, idx)) => t.steps.get(idx).map_or(title.clone(), |s| s.label.clone()),
        None => title,
    };
    let default_custom_text = if expected.is_some() && other.label != OTHER {
        Some(if typing {
            other.label.clone()
        } else {
            other
                .label
                .strip_suffix(" ✔")
                .unwrap_or(&other.label)
                .to_string()
        })
    } else {
        None
    };

    let (draft_steps, can_step_back, can_step_next) = match &tabs {
        Some(t) => {
            let steps_vec: Vec<PromptDraftStep> = t
                .steps
                .iter()
                .map(|s| PromptDraftStep {
                    label: CardWords::Plain(s.label.clone()),
                    answered: s.answered,
                    current: s.current,
                    can_navigate: if typing { Some(false) } else { s.can_navigate },
                })
                .collect();
            let back = navigable && t.index.is_some_and(|idx| idx > 0);
            let fwd = navigable
                && t.index
                    .and_then(|idx| t.steps.get(idx + 1))
                    .is_some_and(|s| s.can_navigate == Some(true));
            (Some(steps_vec), Some(back), Some(fwd))
        }
        None => (None, None, None),
    };

    let pi_ask_form = if navigable {
        tabs.as_ref().and_then(|t| {
            t.index.map(|idx| TabIdentity {
                identity: format!(
                    "{}\0{}",
                    expected.and_then(|e| e.id.as_deref()).unwrap_or(""),
                    t.identity
                ),
                index: idx,
            })
        })
    } else {
        None
    };

    let mut menu_labels: Vec<String> = options.iter().map(|(label, _)| label.clone()).collect();
    menu_labels.push(OTHER.to_string());
    if let Some(n) = &next {
        menu_labels.push(n.label.clone());
    }

    let options_len = options.len();
    let rows_len = rows.len();
    let checked_clone = checked.clone();

    let custom_steps: Option<crate::core_compat::shared::CustomStepsFn> = if !multi {
        Some(Arc::new(move |text: &str, _picked: Option<&[usize]>| {
            let mut steps = key_steps(&navigation_keys(custom as isize - selected_index));
            steps.extend(key_steps_str(&["ctrl+u"]));
            steps.push(AnswerStep::text(text));
            steps.extend(key_steps_str(&[key::ENTER]));
            steps
        }))
    } else {
        None
    };

    let multi_steps: Option<crate::core_compat::shared::MultiStepsFn> = if multi {
        Some(Arc::new(move |choices: &[usize]| {
            let (mut keys, cursor) = toggle_multi_select_keys(
                options_len,
                selected_index.max(0) as usize,
                &checked_clone,
                choices,
            );
            keys.extend(navigation_keys(rows_len as isize - cursor as isize));
            keys.push(key::ENTER.to_string());
            key_steps(&keys)
        }))
    } else {
        None
    };

    let call_hash = serde_json::to_string(&QuestionCallHash {
        source: expected.and_then(|e| e.id.as_deref()),
        tab_bar: &tab_bar,
        tab: tabs.as_ref().and_then(|t| t.index),
        checked: if multi { Some(&checked) } else { None },
    })
    .unwrap_or_default();

    Some(finish_prompt(
        "pi",
        PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Plain(final_title),
            question: CardWords::Plain(text),
            body: None,
            options: options
                .into_iter()
                .map(|(label, description)| PromptDraftOption {
                    action: None,
                    label: CardWords::Plain(label),
                    description: description.map(CardWords::Plain),
                    recommended: None,
                })
                .collect(),
            multi_select: multi,
            custom_option_index: if multi { None } else { Some(custom) },
            steps: draft_steps,
            can_step_back,
            can_step_next,
            default_option_index: confirmed,
            default_option_indices: if multi { Some(checked.clone()) } else { None },
            default_custom_text,
            ..PromptDraft::default()
        },
        PromptInternal {
            pi_ask_form,
            pi_ask_typing: if typing { Some(true) } else { None },
            pi_ask_draft: if typing {
                Some(js_trim(&other.label).to_string())
            } else {
                None
            },
            responder: "pi-ask-question".to_string(),
            menu_labels,
            selected_index,
            checked_option_indices: checked,
            custom_menu_index: if multi { None } else { Some(custom) },
            custom_steps,
            multi_steps,
            ..PromptInternal::default()
        },
        HashedOverrides {
            steps: Some(None),
            can_step_back: Some(None),
            can_step_next: Some(None),
            default_custom_text: Some(None),
            call: Some(call_hash),
            ..HashedOverrides::default()
        },
    ))
}

fn review(frame: &Frame, expected: Option<&OmoAsk>) -> Option<ParsedPrompt> {
    let lines = &frame.lines;
    let top = frame.top;
    let bottom = frame.bottom;
    let hint_index = frame.hint_index;
    let hint = &frame.hint;

    if !lines[top + 1..bottom]
        .iter()
        .any(|line| js_trim(line) == "Review your answers")
    {
        return None;
    }
    let picker: Vec<&String> = lines[bottom + 1..hint_index]
        .iter()
        .filter(|line| !is_js_blank(line))
        .collect();
    if picker.len() < 3 || !hint.contains("n to add a note") {
        return None;
    }
    let r_re = row_re()?;
    let row0 = r_re.captures(picker[picker.len() - 2])?;
    let row1 = r_re.captures(picker[picker.len() - 1])?;
    let row0_sel = row0.get(1)?.as_str() == "❯ ";
    let row1_sel = row1.get(1)?.as_str() == "❯ ";
    if row0.get(2)?.as_str() != "1"
        || row1.get(2)?.as_str() != "2"
        || row0.get(3)?.as_str() != "Submit answers"
        || row1.get(3)?.as_str() != "Cancel"
        || usize::from(row0_sel) + usize::from(row1_sel) != 1
    {
        return None;
    }

    let tabs = form_tabs(frame)?;
    if tabs
        .index
        .is_some_and(|idx| idx != tabs.steps.len().saturating_sub(1))
    {
        return None;
    }
    if let Some(exp) = expected
        && (tabs.steps.len() != exp.questions.len() + 1
            || exp.questions.iter().enumerate().any(|(idx, q)| {
                normalize_text(&q.header) != normalize_text(&tabs.steps[idx].label)
            }))
    {
        return None;
    }

    let questions = &tabs.steps[..tabs.steps.len() - 1];
    let missing: Vec<&crate::core_compat::shared::InteractivePromptStep> =
        questions.iter().filter(|step| !step.answered).collect();
    let caption = normalize_text(
        &picker[..picker.len() - 2]
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let expected_caption = if missing.is_empty() {
        "Ready to submit your answers?".to_string()
    } else {
        format!(
            "⚠ Answer remaining questions before submitting: {}",
            missing
                .iter()
                .map(|step| step.label.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    if caption != expected_caption {
        return None;
    }

    let answered: Vec<&crate::core_compat::shared::InteractivePromptStep> =
        questions.iter().filter(|step| step.answered).collect();
    let sh_re = summary_header_re()?;
    let sv_re = summary_value_re()?;
    let mut summaries: Vec<InteractivePromptAnswer> = Vec::new();
    for raw_line in &lines[top + 1..bottom] {
        let line = clean_line(raw_line);
        if line.is_empty() || line.starts_with('←') || line == "Review your answers" {
            continue;
        }
        if let Some(caps) = sh_re.captures(&line) {
            let label = caps.get(1)?.as_str();
            let expected_label = answered.get(summaries.len()).map(|s| s.label.as_str());
            if expected_label != Some(label)
                || summaries.last().is_some_and(|item| item.answer.is_none())
            {
                return None;
            }
            summaries.push(InteractivePromptAnswer {
                question: Some(label.to_string()),
                answer: None,
                note: None,
            });
        } else {
            let current = summaries.last_mut()?;
            if let Some(caps) = sv_re.captures(&line) {
                let val = caps.get(1)?.as_str();
                if current.answer.is_some() || val.is_empty() {
                    return None;
                }
                current.answer = Some(val.to_string());
            } else {
                let prev = current.answer.as_ref()?;
                current.answer = Some(normalize_text(&format!("{prev} {line}")));
            }
        }
    }
    if summaries.len() != answered.len() || summaries.iter().any(|item| item.answer.is_none()) {
        return None;
    }

    let mut at = 0usize;
    let answers: Vec<InteractivePromptAnswer> = questions
        .iter()
        .map(|step| {
            let answer = if step.answered {
                let a = summaries[at].answer.clone();
                at += 1;
                a
            } else {
                None
            };
            InteractivePromptAnswer {
                question: Some(step.label.clone()),
                answer,
                note: None,
            }
        })
        .collect();

    let question_words = if missing.is_empty() {
        CardWords::Owned(own("Submit these answers?"))
    } else {
        let stripped = caption
            .strip_prefix('⚠')
            .map(js_trim_start)
            .unwrap_or(&caption)
            .to_string();
        CardWords::Plain(stripped)
    };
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

    let draft_steps: Vec<PromptDraftStep> = tabs
        .steps
        .iter()
        .map(|s| PromptDraftStep {
            label: CardWords::Plain(s.label.clone()),
            answered: s.answered,
            current: s.current,
            can_navigate: s.can_navigate,
        })
        .collect();
    let can_step_back = tabs.index.is_some_and(|idx| idx > 0);
    let pi_ask_form = tabs.index.map(|idx| TabIdentity {
        identity: format!(
            "{}\0{}",
            expected.and_then(|e| e.id.as_deref()).unwrap_or(""),
            tabs.identity
        ),
        index: idx,
    });

    Some(finish_prompt(
        "pi",
        PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Owned(own("Review your answers")),
            question: question_words,
            body: None,
            options,
            multi_select: false,
            custom_option_index: None,
            steps: Some(draft_steps),
            answers: Some(answers),
            can_step_back: Some(can_step_back),
            hash_answers_before_options: true,
            ..PromptDraft::default()
        },
        PromptInternal {
            pi_ask_form,
            responder: "pi-ask-submit".to_string(),
            menu_labels: vec!["Submit answers".to_string(), "Cancel".to_string()],
            selected_index: if row0_sel { 0 } else { 1 },
            reject_with_escape_index: if missing.is_empty() { None } else { Some(0) },
            ..PromptInternal::default()
        },
        HashedOverrides {
            call: expected.and_then(|e| e.id.clone()),
            ..HashedOverrides::default()
        },
    ))
}

pub fn parse_pi_ask(screen: &str, expected: Option<&OmoAsk>) -> Option<ParsedPrompt> {
    let shown = frame(screen)?;
    question(&shown, expected).or_else(|| review(&shown, expected))
}

pub fn readers() -> Vec<DialogReader> {
    ["pi-ask-question", "pi-ask-submit"]
        .into_iter()
        .map(|id| {
            let id_owned = id.to_string();
            dialog_reader(
                id,
                &["pi"],
                85,
                move |screen, _ctx| {
                    let parsed = parse_pi_ask(screen, None)?;
                    if parsed.responder == id_owned {
                        Some(parsed)
                    } else {
                        None
                    }
                },
                DialogReaderOptions {
                    reread: Some(RereadMode::BeforeCommit),
                    list: Some(ListMode::None),
                    ..DialogReaderOptions::default()
                },
            )
        })
        .collect()
}
