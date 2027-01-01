//! Port of `ovis/server/dialogs/copilot-question.ts`.

use std::collections::HashSet;
use std::sync::OnceLock;

use js_blank::{is_js_blank, js_trim, js_trim_end};
use ovis_dialogs_core::shared::{
    CardWords, DialogReader, DialogReaderOptions, HashedOverrides, ListMode, ParsedPrompt,
    PromptDraft, PromptDraftOption, PromptInternal, PromptKind, RereadMode, dialog_reader,
    finish_prompt, key, key_steps, key_steps_str, navigation_keys, own, solid_rule_re, strip_ansi,
};
use regex::Regex;

const HINT: &str = "↑/↓ select · enter accept · ctrl+d decline · esc cancel";
const OTHER: &str = "Other (type your answer)";
const EDITING: &str = "Other (type your answer below)";

fn title_line_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ [^ ].*:$").ok()).as_ref()
}

fn desc_line_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ [^ ❯✓]").ok()).as_ref()
}

fn row_line_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ (❯ |✓ |  )(\S.*)$").ok())
        .as_ref()
}

fn split_screen_lines(screen: &str) -> Vec<String> {
    let stripped = strip_ansi(screen);
    let trimmed = js_trim_end(&stripped);
    trimmed
        .split('\n')
        .map(|raw| {
            let without_cr = raw.strip_suffix('\r').unwrap_or(raw);
            js_trim_end(without_cr).to_string()
        })
        .collect()
}

/// Dialog readers exported by `copilot-question.ts`.
#[must_use]
pub fn readers() -> Vec<DialogReader> {
    vec![dialog_reader(
        "copilot-question",
        &["copilot"],
        20,
        |_screen, _ctx| None,
        DialogReaderOptions {
            reread: Some(RereadMode::EachMove),
            list: Some(ListMode::None),
            ..DialogReaderOptions::default()
        },
    )]
}

/// The detection frame has no editor-buffer metadata: placeholder and typed text can be identical.
#[must_use]
pub fn copilot_other_editor(screen: &str) -> bool {
    let Some(rule_re) = solid_rule_re() else {
        return false;
    };
    let lines = split_screen_lines(screen);
    let Some(footer) = lines.iter().rposition(|line| js_trim(line) == HINT) else {
        return false;
    };
    if footer < 2 {
        return false;
    }
    let cursor_line = lines[footer - 2].as_str();
    let matches_cursor =
        cursor_line == format!(" ❯ {EDITING}") || cursor_line == format!(" ❯ {OTHER}");
    let after_footer = lines.get(footer + 1).map_or("", |s| js_trim(s));
    let last_line = lines.last().map_or("", |s| js_trim(s));
    matches_cursor
        && lines[footer - 1].is_empty()
        && rule_re.is_match(after_footer)
        && rule_re.is_match(last_line)
}

/// Matches the live single-choice Copilot question panel, never a quoted copy above the composer.
#[must_use]
pub fn copilot_question(screen: &str, call: &str) -> Option<ParsedPrompt> {
    let rule_re = solid_rule_re()?;
    let title_re = title_line_re()?;
    let desc_re = desc_line_re()?;
    let row_re = row_line_re()?;

    let mut lines = split_screen_lines(screen);
    let last_rule = lines.pop()?;
    if !rule_re.is_match(js_trim(&last_rule)) {
        return None;
    }
    let hint_line = lines.pop()?;
    if js_trim(&hint_line) != HINT {
        return None;
    }
    let blank_line = lines.pop()?;
    if !blank_line.is_empty() {
        return None;
    }

    let header = lines
        .iter()
        .rposition(|line| line == " Copilot needs information.")?;
    if header < 1 || !rule_re.is_match(js_trim(&lines[header - 1])) {
        return None;
    }

    let panel = &lines[header + 1..];
    let split = panel.iter().position(String::is_empty)?;
    if split != 1
        || is_js_blank(&panel[0])
        || !title_re.is_match(panel.get(2).map_or("", String::as_str))
    {
        return None;
    }

    let mut first = 3usize;
    while panel.get(first).is_some_and(|line| desc_re.is_match(line)) {
        first += 1;
    }
    let desc_joined = panel[3..first]
        .iter()
        .map(|line| js_trim(line))
        .collect::<Vec<_>>()
        .join(" ");
    let description = if desc_joined.is_empty() {
        None
    } else {
        Some(desc_joined)
    };

    let row_slice = &panel[first..];
    if row_slice.is_empty() {
        return None;
    }

    let mut markers: Vec<&str> = Vec::with_capacity(row_slice.len());
    let mut labels: Vec<String> = Vec::with_capacity(row_slice.len());
    for line in row_slice {
        let caps = row_re.captures(line)?;
        markers.push(caps.get(1)?.as_str());
        labels.push(caps.get(2)?.as_str().to_string());
    }

    let cursor_count = markers.iter().filter(|&&m| m == "❯ ").count();
    let default_count = markers.iter().filter(|&&m| m == "✓ ").count();
    if cursor_count != 1 || default_count > 1 {
        return None;
    }

    let unique: HashSet<&str> = labels.iter().map(String::as_str).collect();
    if unique.len() != labels.len() {
        return None;
    }

    let choices: &[String] = if labels.last().map(String::as_str) == Some(OTHER) {
        &labels[..labels.len() - 1]
    } else {
        &labels[..]
    };

    let selected_index = markers.iter().position(|&m| m == "❯ ")?;
    if labels.iter().any(|l| l == EDITING) || selected_index >= choices.len() {
        return None;
    }

    let title_trimmed = js_trim(&panel[2]);
    let title = title_trimmed
        .strip_suffix(':')
        .unwrap_or(title_trimmed)
        .to_string();
    let question = js_trim(&panel[0]).to_string();

    let mut options: Vec<PromptDraftOption> = choices
        .iter()
        .map(|label| PromptDraftOption::new(label.clone(), None))
        .collect();
    options.push(PromptDraftOption::new(
        CardWords::Owned(own("Decline")),
        None,
    ));
    options.push(PromptDraftOption::new(
        CardWords::Owned(own("Cancel")),
        None,
    ));

    let mut menu_labels: Vec<String> = choices.to_vec();
    menu_labels.push("Decline".to_string());
    menu_labels.push("Cancel".to_string());

    let mut option_steps = Vec::with_capacity(choices.len() + 2);
    for index in 0..choices.len() {
        let delta = index as isize - selected_index as isize;
        let mut keys = navigation_keys(delta);
        keys.push(key::ENTER.to_string());
        option_steps.push(key_steps(&keys));
    }
    option_steps.push(key_steps_str(&["ctrl+d"]));
    option_steps.push(key_steps_str(&[key::ESCAPE]));

    Some(finish_prompt(
        "copilot",
        PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Plain(title),
            question: CardWords::Plain(question),
            body: description.map(CardWords::Plain),
            options,
            multi_select: false,
            custom_option_index: None,
            ..PromptDraft::default()
        },
        PromptInternal {
            responder: "copilot-question".to_string(),
            menu_labels,
            selected_index: selected_index as isize,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: Some((choices.len() + 1) as isize),
            option_steps: Some(option_steps),
            ..PromptInternal::default()
        },
        HashedOverrides {
            call: Some(call.to_string()),
            ..HashedOverrides::default()
        },
    ))
}

/// The question and its named choices, Decline and Cancel left out: what the transcript's pending call names.
#[must_use]
pub fn copilot_question_command(card: &ParsedPrompt) -> String {
    let keep = card.prompt.options.len().saturating_sub(2);
    let labels: Vec<&str> = card.prompt.options[..keep]
        .iter()
        .map(|opt| opt.label.as_str())
        .collect();
    serde_json::to_string(&(&card.prompt.question, labels)).unwrap_or_default()
}
