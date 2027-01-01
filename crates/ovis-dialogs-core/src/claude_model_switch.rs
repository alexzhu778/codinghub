use std::sync::OnceLock;

use regex::Regex;

use crate::shared::{
    HashedOverrides, ParsedPrompt, PromptDraft, PromptDraftOption, PromptInternal, PromptKind,
    cached_regex, clean_line, find_last_index, finish_prompt, normalize_text, parse_numbered_rows,
    plain_lines, sequential_rows,
};

const TITLE: &str = "Switch model?";
const COST: &str = "Your next response will be slower and use more tokens";
const HINT: &str = "Enter to confirm · Esc to cancel";

/// Claude 2.1.330's numbered confirmation after /model in a conversation with history.
/// `without_footer` takes off what Claude draws under an open dialog (`claude::without_claude_tasks`).
pub fn parse_claude_model_switch(
    screen: &str,
    without_footer: impl Fn(Vec<String>) -> Vec<String>,
) -> Option<ParsedPrompt> {
    static TOP_RULE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CACHE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let top_rule_re = cached_regex(&TOP_RULE_RE, r"^▔{3,}")?;
    let cache_re = cached_regex(
        &CACHE_RE,
        r"^This conversation is cached for the current model\. Switching to (.+) means the full history gets re-read\.$",
    )?;

    let cleaned: Vec<String> = plain_lines(screen, false)
        .into_iter()
        .map(|l| clean_line(&l))
        .filter(|l| !l.is_empty())
        .collect();
    let lines = without_footer(cleaned);

    let head = find_last_index(&lines, |line, _| line == TITLE)?;
    if head < 1 || !top_rule_re.is_match(&lines[head - 1]) {
        return None;
    }

    let hint = lines
        .iter()
        .enumerate()
        .skip(head + 1)
        .find(|(_, line)| line.starts_with("Enter to confirm"))
        .map(|(i, _)| i)?;
    if normalize_text(&lines[hint..].join(" ")) != HINT {
        return None;
    }

    let rows = parse_numbered_rows(&lines, head + 1, hint);
    if rows.len() != 2 || !sequential_rows(&rows) {
        return None;
    }
    let yes = &rows[0];
    let no = &rows[1];
    if yes.selected == no.selected || yes.checked || no.checked {
        return None;
    }

    let body = normalize_text(&lines[head + 1..yes.line_index].join(" "));
    let cost_prefix = format!("{COST} ");
    let rest = body.strip_prefix(&cost_prefix)?;
    let model = cache_re.captures(rest)?.get(1)?.as_str().to_string();

    let labels: Vec<String> = rows
        .iter()
        .map(|row| {
            let desc = row.description.as_deref().unwrap_or("");
            normalize_text(&format!("{} {}", row.label, desc))
        })
        .collect();
    if labels[0] != format!("Yes, switch to {model}") || labels[1] != "No, go back" {
        return None;
    }

    let options = labels
        .iter()
        .map(|label| PromptDraftOption::new(label.clone(), None))
        .collect();

    Some(finish_prompt(
        "claude",
        PromptDraft {
            kind: PromptKind::Menu,
            title: TITLE.into(),
            question: TITLE.into(),
            body: Some(body.into()),
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "claude-confirm".to_string(),
            claude_model_switch: Some(model),
            menu_labels: labels,
            selected_index: if yes.selected { 0 } else { 1 },
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}
