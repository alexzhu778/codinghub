//! Port of `ovis/server/dialogs/devin.ts`.
//!
//! Parses Devin's folder-trust prompt (`devin-trust`) and exposes its [`DialogReader`].

use std::sync::OnceLock;

use ovis_dialogs_core::shared::{
    DialogReader, DialogReaderOptions, HashedOverrides, ListMode, ParsedPrompt, PromptDraft,
    PromptDraftOption, PromptInternal, PromptKind, RereadMode, cached_regex, clean_line,
    dialog_reader, finish_prompt, join_wrapped, own, screen_width, strip_ansi,
};
use ovis_dialogs_core::trust::{FolderTrust, trust_rows};
use regex::Regex;

/// JavaScript `\s` whitespace character class.
const JS_WS_CLASS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";
const NOT_JS_WS_CLASS: &str = r"[^\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

fn devin_trust_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        &format!(
            r"(?i)^↑↓{ws}*select{ws}*·{ws}*↵{ws}*confirm{ws}*·{ws}*esc{ws}*cancel$",
            ws = JS_WS_CLASS
        ),
    )
}

fn devin_trust_question_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        &format!(r"(?i)^(?:✱{ws}*)?Do you trust\b", ws = JS_WS_CLASS),
    )
}

fn devin_trust_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        &format!(
            r"^([❭❯›>])?{ws}*([0-9]){ws}+({nws}.*)$",
            ws = JS_WS_CLASS,
            nws = NOT_JS_WS_CLASS
        ),
    )
}

fn paragraph_start(lines: &[String], end: usize) -> usize {
    let mut start = end;
    while start > 0 && !lines[start - 1].is_empty() {
        start -= 1;
    }
    start
}

fn last_shown(lines: &[String], from: isize) -> Option<usize> {
    let mut at = from;
    while at >= 0 && lines[at as usize].is_empty() {
        at -= 1;
    }
    if at < 0 { None } else { Some(at as usize) }
}

fn devin_folder_trust_prompt(trust: &FolderTrust) -> ParsedPrompt {
    let options = trust
        .labels
        .iter()
        .enumerate()
        .map(|(index, _)| {
            let label = if index == trust.trust_index {
                own("Trust this folder")
            } else {
                own("Cancel (exit)")
            };
            PromptDraftOption::new(label, None)
        })
        .collect();

    finish_prompt(
        "devin",
        PromptDraft {
            kind: PromptKind::Approval,
            title: own("Folder access").into(),
            question: own("Trust this folder?").into(),
            body: Some(format!("{}\n{}", trust.folder, trust.note).into()),
            options,
            multi_select: false,
            custom_option_index: None,
            default_option_index: Some(trust.selected_index),
            ..Default::default()
        },
        PromptInternal {
            responder: "devin-trust".to_string(),
            menu_labels: trust.labels.to_vec(),
            selected_index: trust.selected_index as isize,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            ..Default::default()
        },
        HashedOverrides {
            default_option_index: Some(None),
            ..Default::default()
        },
    )
}

/// Parses Devin's folder-trust prompt from a terminal screen capture.
#[must_use]
pub fn parse_devin_trust(screen: &str) -> Option<ParsedPrompt> {
    let stripped = strip_ansi(screen);
    let raw: Vec<String> = stripped
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect();
    let lines: Vec<String> = raw.iter().map(|line| clean_line(line)).collect();
    let last = last_shown(&lines, (lines.len() as isize) - 1)?;
    let hint_re = devin_trust_hint_re()?;
    let hint_rows = if hint_re.is_match(&lines[last]) {
        1usize
    } else if last > 0
        && [" ", ""].iter().any(|glue| {
            let joined = format!("{}{glue}{}", lines[last - 1], lines[last]);
            hint_re.is_match(&joined)
        })
    {
        2usize
    } else {
        0usize
    };
    if hint_rows == 0 {
        return None;
    }

    let rows_end = last_shown(&lines, (last as isize) - (hint_rows as isize))?;
    let rows_start = paragraph_start(&lines, rows_end);
    let shown = &lines[rows_start..=rows_end];
    let row_re = devin_trust_row_re()?;
    let mut rows: Vec<(bool, String)> = Vec::new();
    for (index, line) in shown.iter().enumerate() {
        let Some(caps) = row_re.captures(line) else {
            continue;
        };
        let num = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        if num == (index + 1).to_string() {
            let marked = caps.get(1).is_some();
            let label = caps.get(3).map(|m| m.as_str()).unwrap_or("").to_string();
            rows.push((marked, label));
        }
    }
    if rows.len() != shown.len() {
        return None;
    }
    let labels: Vec<String> = rows.iter().map(|(_, label)| label.clone()).collect();
    let named = trust_rows(&labels)?;
    let marked: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, (is_marked, _))| if *is_marked { Some(index) } else { None })
        .collect();
    if marked.len() != 1 {
        return None;
    }

    let folder_end = last_shown(&lines, (rows_start as isize) - 1)?;
    let folder_start = paragraph_start(&lines, folder_end);
    let question_end = last_shown(&lines, (folder_start as isize) - 1)?;
    let question_start = paragraph_start(&lines, question_end);
    let asked_rel = lines[question_start..=question_end]
        .iter()
        .position(|line| line.ends_with('?'))?;
    let asked = question_start + asked_rel;
    if !devin_trust_question_re()?.is_match(&lines[question_start]) || asked == question_end {
        return None;
    }

    let trust = FolderTrust {
        folder: lines[folder_start..=folder_end].join("\n"),
        note: join_wrapped(&raw[asked + 1..=question_end], screen_width(&raw), None),
        labels: named.labels,
        trust_index: named.trust_index,
        selected_index: marked[0],
    };
    Some(devin_folder_trust_prompt(&trust))
}

/// Returns the registered dialog readers for Devin (`devin-trust`).
#[must_use]
pub fn devin_dialog_readers() -> Vec<DialogReader> {
    vec![dialog_reader(
        "devin-trust",
        &["devin"],
        10,
        |screen, _ctx| parse_devin_trust(screen),
        DialogReaderOptions {
            reread: Some(RereadMode::BeforeCommit),
            list: Some(ListMode::None),
            ..Default::default()
        },
    )]
}
