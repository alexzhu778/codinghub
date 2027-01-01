use std::sync::OnceLock;

use regex::Regex;

use crate::core_compat::shared::{
    CardWords, DialogReader, DialogReaderOptions, HashedOverrides, ParsedPrompt, PromptDraft,
    PromptDraftOption, PromptInternal, PromptKind, RereadMode, cached_regex, clean_line,
    dialog_reader, find_last_index, finish_prompt, is_divider, menu_picker_interaction, own,
    own_vars, pi_model_hint_re, pi_model_rows, pi_row_re, plain_lines, strip_ansi, wrapped,
};
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_start};

pub const PI_THINKING_HINT_LINES: usize = 6;

const PERMISSION_HEADER: &str = "Permission required: bash";
const DIALOG_AGENTS: &[&str] = &["pi"];

// ECMAScript whitespace class (25 code points, excluding U+0085 NEL).
const JS_WS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

pub fn pi_menu_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| {
        format!(r"(?i)\u{{2191}}\u{{2193}} navigate{JS_WS}+enter select{JS_WS}+esc(?:ape)?/ctrl\+c cancel")
    });
    cached_regex(&RE, pat)
}

pub fn pi_input_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat =
        PATTERN.get_or_init(|| format!(r"(?i)enter submit{JS_WS}+esc(?:ape)?/ctrl\+c cancel"));
    cached_regex(&RE, pat)
}

fn pi_countdown_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| format!(r"(?:^|{JS_WS})\(\d+s\)$"));
    cached_regex(&RE, pat)
}

fn pi_input_line_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| format!(r"^[\u{{203a}}>\u{{276f}}]+{JS_WS}*(.*)$"));
    cached_regex(&RE, pat)
}

fn pi_model_filter_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| format!(r"^[\u{{203a}}>\u{{276f}}]{JS_WS}*$"));
    cached_regex(&RE, pat)
}

fn pi_model_default_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| format!(r"{JS_WS}*\u{{00b7}}{JS_WS}*default$"));
    cached_regex(&RE, pat)
}

fn pi_thinking_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PATTERN: OnceLock<String> = OnceLock::new();
    let pat = PATTERN.get_or_init(|| {
        format!(r"^([→ ]) ([✓ ]) (off|minimal|low|medium|high|xhigh|max)(?: +(.+))?{JS_WS}*$")
    });
    cached_regex(&RE, pat)
}

fn yes_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^yes\b")
}

fn no_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^no\b")
}

fn is_pi_wrapped_rest(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix(' ') else {
        return false;
    };
    let Some(ch) = rest.chars().next() else {
        return false;
    };
    !matches!(ch, '\u{2192}' | '\u{276f}' | '\u{279c}') && !is_js_whitespace(ch)
}

fn has_cursor_prefix(line: &str) -> bool {
    let mut chars = line.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !matches!(first, '\u{2192}' | '\u{276f}' | '\u{279c}') {
        return false;
    }
    for ch in chars {
        if !is_js_whitespace(ch) {
            return true;
        }
    }
    false
}

fn has_double_js_whitespace(s: &str) -> bool {
    let mut prev_ws = false;
    for ch in s.chars() {
        let ws = is_js_whitespace(ch);
        if ws && prev_ws {
            return true;
        }
        prev_ws = ws;
    }
    false
}

fn is_thinking_filter(clean: &str) -> bool {
    let mut chars = clean.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !matches!(first, '>' | '›' | '❯') {
        return false;
    }
    match chars.next() {
        None => true,
        Some(ch) => is_js_whitespace(ch),
    }
}

fn is_permission_command_line(line: &str) -> bool {
    js_trim_start(line).starts_with("Command: $ ")
}

fn strip_permission_command_prefix(line: &str) -> String {
    let trimmed = js_trim_start(line);
    trimmed
        .strip_prefix("Command: $ ")
        .unwrap_or(line)
        .to_string()
}

fn is_pattern_item_line(line: &str) -> bool {
    let trimmed = js_trim_start(line);
    let Some(rest) = trimmed.strip_prefix("- ") else {
        return false;
    };
    rest.chars().next().is_some_and(|ch| !is_js_whitespace(ch))
}

fn uncounted(words: &[String]) -> Vec<String> {
    let Some((last, init)) = words.split_last() else {
        return Vec::new();
    };
    let stripped =
        pi_countdown_re().map_or_else(|| last.clone(), |re| re.replace(last, "").into_owned());
    let mut out = init.to_vec();
    if !stripped.is_empty() {
        out.push(stripped);
    }
    out
}

fn own_line(words: &[String]) -> String {
    words.first().cloned().unwrap_or_default()
}

fn rest_of(words: &[String]) -> Option<String> {
    if words.len() > 1 {
        Some(words[1..].join(" "))
    } else {
        None
    }
}

struct DialogRow {
    line: String,
    cursor: bool,
}

struct DialogBlock {
    rows: Vec<DialogRow>,
    title: Vec<String>,
    top: usize,
}

fn pi_dialog_rows(lines: &[String], hint_index: usize) -> DialogBlock {
    let mut rows: Vec<DialogRow> = Vec::new();
    let mut index = hint_index as isize - 1;
    while index >= 0 && clean_line(&lines[index as usize]).is_empty() {
        index -= 1;
    }
    let mut rest: Vec<String> = Vec::new();
    while index >= 0 {
        let raw = strip_ansi(&lines[index as usize]);
        let line = clean_line(&raw);
        if line.is_empty() || is_divider(&line) {
            break;
        }
        if is_pi_wrapped_rest(&raw) {
            rest.insert(0, line);
            index -= 1;
            continue;
        }
        let cursor = has_cursor_prefix(&line);
        let joined = if rest.is_empty() {
            line
        } else {
            let mut parts = Vec::with_capacity(rest.len() + 1);
            parts.push(line);
            parts.append(&mut rest);
            parts.join(" ")
        };
        rows.insert(
            0,
            DialogRow {
                line: joined,
                cursor,
            },
        );
        index -= 1;
    }
    if !rest.is_empty() {
        let mut prefix: Vec<DialogRow> = rest
            .into_iter()
            .map(|line| DialogRow {
                line,
                cursor: false,
            })
            .collect();
        prefix.extend(rows);
        rows = prefix;
    }
    let top = (index + 1) as usize;
    let mut title: Vec<String> = Vec::new();
    while index >= 0 && title.len() < 8 {
        if is_divider(&lines[index as usize]) {
            break;
        }
        let line = clean_line(&lines[index as usize]);
        if line.is_empty() {
            if !title.is_empty() {
                break;
            }
            index -= 1;
            continue;
        }
        title.insert(0, line);
        index -= 1;
    }
    DialogBlock { rows, title, top }
}

fn permission_command(lines: &[String], top: usize, labels: &[String]) -> Option<Option<String>> {
    let mut end = top;
    while end > 0 && clean_line(&lines[end - 1]).is_empty() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && !is_divider(&clean_line(&lines[start - 1])) {
        start -= 1;
    }
    let block = &lines[start..end];
    let header = find_last_index(block, |line, _| clean_line(line) == PERMISSION_HEADER);
    let Some(header) = header else {
        return if start == 0
            && labels.first().map(String::as_str) == Some("Allow once")
            && labels.iter().any(|l| l == "Deny")
        {
            Some(None)
        } else {
            None
        };
    };
    let first = block
        .iter()
        .enumerate()
        .find(|(idx, line)| *idx > header && is_permission_command_line(line))
        .map(|(idx, _)| idx)?;
    let mut last = block.len();
    let patterns = if labels.iter().any(|l| l == "Allow always") {
        find_last_index(block, |line, _| clean_line(line) == "Patterns:")
    } else {
        None
    };
    if let Some(p) = patterns
        && p > first + 1
        && clean_line(&block[p - 1]).is_empty()
        && block[p + 1..].iter().all(|line| is_pattern_item_line(line))
    {
        last = p - 1;
    }
    let mut command: Vec<String> = Vec::with_capacity(last.saturating_sub(first));
    command.push(strip_permission_command_prefix(&block[first]));
    command.extend(block[first + 1..last].iter().cloned());
    while command.len() > 1 && command.last().is_some_and(|l| clean_line(l).is_empty()) {
        command.pop();
    }
    Some(Some(command.join("\n")))
}

pub fn parse_pi_model(screen: &str) -> Option<ParsedPrompt> {
    let lines = plain_lines(screen, true);
    let hint_re = pi_model_hint_re()?;
    let hint_index = find_last_index(&lines, |_, idx| hint_re.is_match(&wrapped(&lines, idx, 3)))?;
    let filter_re = pi_model_filter_re()?;
    let filter_index = find_last_index(&lines[..hint_index], |line, _| {
        filter_re.is_match(&clean_line(line))
    })?;
    let rows = pi_model_rows(&lines, filter_index + 1, 2)?;
    let selected_index = rows
        .iter()
        .position(|row| row.cursor)
        .map_or(-1, |idx| idx as isize);
    let labels: Vec<String> = rows.iter().map(|row| row.label.clone()).collect();
    let current = rows.iter().find(|row| row.current);
    let default_re = pi_model_default_re();
    let question = match current {
        Some(row) => {
            let model = default_re.map_or_else(
                || row.label.clone(),
                |re| re.replace(&row.label, "").into_owned(),
            );
            CardWords::Owned(own_vars(
                "Select model (currently {model})",
                vec![("model", model.into())],
            ))
        }
        None => CardWords::Owned(own("Select model")),
    };
    Some(finish_prompt(
        "pi",
        PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Plain(String::new()),
            question,
            body: None,
            options: labels
                .iter()
                .map(|label| PromptDraftOption {
                    action: None,
                    label: CardWords::Plain(label.clone()),
                    description: None,
                    recommended: None,
                })
                .collect(),
            multi_select: false,
            custom_option_index: None,
            ..PromptDraft::default()
        },
        PromptInternal {
            responder: "pi-model".to_string(),
            menu_labels: labels,
            selected_index,
            ..PromptInternal::default()
        },
        HashedOverrides::default(),
    ))
}

struct ThinkingRow {
    label: String,
    description: Option<String>,
    cursor: bool,
    current: bool,
}

pub fn parse_pi_thinking(screen: &str) -> Option<ParsedPrompt> {
    let lines = plain_lines(screen, true);
    let hint_re = pi_model_hint_re()?;
    let hint_index = find_last_index(&lines, |_, idx| {
        hint_re.is_match(&wrapped(&lines, idx, PI_THINKING_HINT_LINES))
    })?;
    let heading_index = find_last_index(&lines[..hint_index], |line, _| {
        clean_line(line) == "Thinking Level"
    })?;
    let filter_index = lines
        .iter()
        .enumerate()
        .find(|(idx, line)| {
            *idx > heading_index && *idx < hint_index && is_thinking_filter(&clean_line(line))
        })
        .map(|(idx, _)| idx)?;
    let row_re = pi_thinking_row_re()?;
    let mut rows: Vec<ThinkingRow> = Vec::new();
    for line in &lines[filter_index + 1..hint_index] {
        if is_js_blank(line) {
            continue;
        }
        let caps = row_re.captures(line)?;
        let arrow = caps.get(1).map_or("", |m| m.as_str());
        let tick = caps.get(2).map_or("", |m| m.as_str());
        let label = caps.get(3).map_or("", |m| m.as_str()).to_string();
        if rows.iter().any(|other| other.label == label) {
            return None;
        }
        let description = caps.get(4).and_then(|m| {
            let trimmed = js_trim(m.as_str());
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });
        rows.push(ThinkingRow {
            label,
            description,
            cursor: arrow == "→",
            current: tick == "✓",
        });
    }
    if rows.is_empty()
        || rows.iter().filter(|row| row.cursor).count() != 1
        || rows.iter().filter(|row| row.current).count() > 1
    {
        return None;
    }
    let current = rows.iter().find(|row| row.current);
    let question = match current {
        Some(row) => CardWords::Owned(own_vars(
            "Select thinking level (currently {level})",
            vec![("level", row.label.clone().into())],
        )),
        None => CardWords::Owned(own("Select thinking level")),
    };
    let selected_index = rows
        .iter()
        .position(|row| row.cursor)
        .map_or(-1, |idx| idx as isize);
    let menu_labels: Vec<String> = rows.iter().map(|row| row.label.clone()).collect();
    let options: Vec<PromptDraftOption> = rows
        .into_iter()
        .map(|row| PromptDraftOption {
            action: None,
            label: CardWords::Plain(row.label),
            description: row.description.map(CardWords::Plain),
            recommended: None,
        })
        .collect();
    Some(finish_prompt(
        "pi",
        PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Plain(String::new()),
            question,
            body: None,
            options,
            multi_select: false,
            custom_option_index: None,
            ..PromptDraft::default()
        },
        PromptInternal {
            responder: "pi-thinking".to_string(),
            menu_labels,
            selected_index,
            ..PromptInternal::default()
        },
        HashedOverrides::default(),
    ))
}

pub fn parse_pi_dialog(screen: &str, moved: bool) -> Option<ParsedPrompt> {
    let lines = plain_lines(screen, true);
    let menu_re = pi_menu_hint_re()?;
    let input_re = pi_input_hint_re()?;
    let hint_index = find_last_index(&lines, |_, idx| {
        let w = wrapped(&lines, idx, 3);
        menu_re.is_match(&w) || input_re.is_match(&w)
    })?;
    let block = pi_dialog_rows(&lines, hint_index);
    if block.rows.is_empty() {
        return None;
    }
    if input_re.is_match(&wrapped(&lines, hint_index, 3)) {
        let line_re = pi_input_line_re()?;
        if !block.rows.iter().all(|row| line_re.is_match(&row.line)) {
            return None;
        }
        let uncounted_words = uncounted(&block.title);
        return Some(finish_prompt(
            "pi",
            PromptDraft {
                kind: PromptKind::Question,
                title: CardWords::Plain(rest_of(&block.title).unwrap_or_default()),
                question: CardWords::Plain(own_line(&block.title)),
                body: None,
                options: vec![PromptDraftOption {
                    action: None,
                    label: CardWords::Owned(own("Type your answer")),
                    description: None,
                    recommended: None,
                }],
                multi_select: false,
                custom_option_index: Some(0),
                ..PromptDraft::default()
            },
            PromptInternal {
                responder: "pi-input".to_string(),
                menu_labels: Vec::new(),
                selected_index: 0,
                custom_menu_index: Some(0),
                ..PromptInternal::default()
            },
            HashedOverrides {
                title: Some(Some(rest_of(&uncounted_words).unwrap_or_default())),
                question: Some(Some(own_line(&uncounted_words))),
                ..HashedOverrides::default()
            },
        ));
    }
    let row_re = pi_row_re()?;
    let mut matched_labels: Vec<String> = Vec::with_capacity(block.rows.len());
    for row in &block.rows {
        let caps = row_re.captures(&row.line)?;
        let cap2 = caps.get(2)?.as_str();
        matched_labels.push(cap2.to_string());
    }
    if matched_labels.len() < 2 {
        return None;
    }
    if matched_labels
        .iter()
        .any(|cap2| has_double_js_whitespace(cap2))
    {
        return None;
    }
    let cursor = block.rows.iter().position(|row| row.cursor);
    let cursor_idx = if moved {
        cursor?
    } else if cursor == Some(0) {
        0
    } else {
        return None;
    };
    let labels: Vec<String> = matched_labels
        .iter()
        .map(|cap2| js_trim(cap2).to_string())
        .collect();
    let confirming = labels.len() == 2
        && yes_re().is_some_and(|re| re.is_match(&labels[0]))
        && no_re().is_some_and(|re| re.is_match(&labels[1]));
    let approval_command = if confirming {
        None
    } else {
        permission_command(&lines, block.top, &labels)
    };
    let permission = matches!(approval_command, Some(Some(_)));
    let (title, question, body) = if confirming {
        (
            own_line(&block.title),
            rest_of(&block.title).unwrap_or_else(|| own_line(&block.title)),
            None,
        )
    } else if let Some(Some(cmd)) = &approval_command {
        (
            String::new(),
            PERMISSION_HEADER.to_string(),
            Some(cmd.clone()),
        )
    } else {
        (String::new(), block.title.join(" "), None)
    };
    let uncounted_words = uncounted(&block.title);
    let (h_title, h_question, h_body) = if confirming {
        (
            own_line(&uncounted_words),
            rest_of(&uncounted_words).unwrap_or_else(|| own_line(&uncounted_words)),
            None,
        )
    } else if permission {
        (String::new(), PERMISSION_HEADER.to_string(), body.clone())
    } else {
        (String::new(), uncounted_words.join(" "), None)
    };
    let hashed = HashedOverrides {
        title: Some(Some(h_title)),
        question: Some(Some(h_question)),
        body: if permission { Some(Some(h_body)) } else { None },
        ..HashedOverrides::default()
    };
    Some(finish_prompt(
        "pi",
        PromptDraft {
            kind: if confirming {
                PromptKind::Approval
            } else {
                PromptKind::Question
            },
            title: CardWords::Plain(title),
            question: CardWords::Plain(question),
            body: body.map(CardWords::Plain),
            options: labels
                .iter()
                .map(|label| PromptDraftOption {
                    action: None,
                    label: CardWords::Plain(label.clone()),
                    description: None,
                    recommended: None,
                })
                .collect(),
            multi_select: false,
            custom_option_index: None,
            hash_body_before_title: true,
            ..PromptDraft::default()
        },
        PromptInternal {
            responder: if confirming {
                "pi-confirm".to_string()
            } else {
                "pi-question".to_string()
            },
            menu_labels: block.rows.into_iter().map(|row| row.line).collect(),
            selected_index: cursor_idx as isize,
            approval_command,
            ..PromptInternal::default()
        },
        hashed,
    ))
}

pub fn readers() -> Vec<DialogReader> {
    vec![
        dialog_reader(
            "pi-thinking",
            &["pi"],
            10,
            |screen, _ctx| parse_pi_thinking(screen),
            DialogReaderOptions {
                reread: Some(RereadMode::BeforeCommit),
                interaction: Some(menu_picker_interaction(parse_pi_thinking)),
                ..DialogReaderOptions::default()
            },
        ),
        dialog_reader(
            "pi-model",
            &["pi"],
            10,
            |screen, _ctx| parse_pi_model(screen),
            DialogReaderOptions {
                reread: Some(RereadMode::BeforeCommit),
                interaction: Some(menu_picker_interaction(parse_pi_model)),
                ..DialogReaderOptions::default()
            },
        ),
        dialog_reader(
            "pi-question",
            DIALOG_AGENTS,
            90,
            |screen, _ctx| parse_pi_dialog(screen, false),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "pi-confirm",
            DIALOG_AGENTS,
            90,
            |screen, _ctx| parse_pi_dialog(screen, false),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "pi-input",
            DIALOG_AGENTS,
            90,
            |screen, _ctx| parse_pi_dialog(screen, false),
            DialogReaderOptions::default(),
        ),
    ]
}

#[cfg(test)]
mod carbon_004_regression {
    use super::*;

    #[test]
    fn pi_readers_exclude_pruned_omo_agent() {
        // Carbon 004 #6: pruned engine "omo" must not be registered by pi::readers()
        for r in readers() {
            assert!(
                !r.agents.iter().any(|a| a == "omo"),
                "reader {} must not register pruned engine omo",
                r.id
            );
        }
    }
}
