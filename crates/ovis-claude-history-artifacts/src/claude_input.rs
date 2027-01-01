//! Port of `server/claude-input.ts`.
//!
//! Pure terminal-screen parsing for Claude Code's input box: suggestions, grey/NO_COLOR detection,
//! IDE pill stripping, draft/empty detection, clearable single-row drafts, folded paste/image
//! placeholders, rewind dialog detection, restored-draft matching, and viewport/history verification.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end};
use crate::stubs::{
    ClaudeInputPromptStub, JS_WS_CLASS, claude_rewind_panel_below, is_solid_rule, normalize_text,
    slice_utf16, strip_ansi_and_osc, utf16_len,
};

pub const SUGGESTION_READ_MS: u64 = 1_500;

/// What empties a one-row Claude input box: the row after the cursor, then before it.
pub const CLAUDE_CLEAR_INPUT_KEYS: [&str; 2] = ["ctrl+k", "ctrl+u"];

pub const INPUT_BOX_SHOWN_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollOffset {
    pub offset_from_bottom: i64,
}

fn claude_tip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r#"^Try ""#).expect("valid regex")
    })
}

fn claude_tip_row_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r#"^Try "[^"]+"$"#).expect("valid regex")
    })
}

fn claude_ide_pill_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[ \u{00a0}]?\[⧉ [^\]\n]+\] ?").expect("valid regex")
    })
}

fn sgr_escape_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"\x1b(?:\[([0-?]*)[ -/]*([@-~])|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])")
            .expect("valid regex")
    })
}

fn box_labeled_rule_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(r"^─{{2,}}{JS_WS_CLASS}.*─$");
        #[allow(clippy::expect_used)]
        Regex::new(&pattern).expect("valid regex")
    })
}

fn sgr_color_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"\x1b\[([0-9;:]*)m").expect("valid regex")
    })
}

fn folded_whole_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(
            r"\[(?:Pastedtext#\d+(?:\+\d+lines?)?|Image#\d+)\]|\[\.\.\.Truncatedtext#\d+(?:\+\d+lines?)?\.\.\.\]",
        )
        .expect("valid regex")
    })
}

fn folded_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"\[(?:Pastedtext#\d+|Image#\d+|(?:\.\.\.)?Truncatedtext#\d+)")
            .expect("valid regex")
    })
}

fn without_ide_pill(after_prompt: &str) -> String {
    claude_ide_pill_re().replace(after_prompt, " ").into_owned()
}

fn ide_pill_chars(after_prompt: &str) -> usize {
    claude_ide_pill_re()
        .find(after_prompt)
        .map_or(0, |m| m.as_str().chars().count())
}

/// SGR 38/48/58 colors are skipped whole: the 2 of `38;2;r;g;b` is a color mode, not dim.
fn sgr_runs(line: &str) -> Vec<(&str, bool, bool)> {
    let mut runs: Vec<(&str, bool, bool)> = Vec::new();
    let mut dim = false;
    let mut inverse = false;
    let mut offset = 0usize;
    for caps in sgr_escape_re().captures_iter(line) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        if full.start() > offset {
            runs.push((&line[offset..full.start()], dim, inverse));
        }
        offset = full.end();
        if caps.get(2).map(|m| m.as_str()) != Some("m") {
            continue;
        }
        let params = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let params = if params.is_empty() { "0" } else { params };
        let codes: Vec<Option<u32>> = params
            .split(';')
            .map(|c| {
                if c.is_empty() {
                    Some(0)
                } else {
                    c.parse::<u32>().ok()
                }
            })
            .collect();
        let mut index = 0usize;
        while index < codes.len() {
            match codes[index] {
                Some(38 | 48 | 58) => {
                    let next = codes.get(index + 1).copied().flatten();
                    if next == Some(5) {
                        index += 2;
                    } else if next == Some(2) {
                        index += 4;
                    }
                }
                Some(0) => {
                    dim = false;
                    inverse = false;
                }
                Some(22) => dim = false,
                Some(2) => dim = true,
                Some(27) => inverse = false,
                Some(7) => inverse = true,
                _ => {}
            }
            index += 1;
        }
    }
    if offset < line.len() {
        runs.push((&line[offset..], dim, inverse));
    }
    runs
}

/// The prompt Claude Code suggests next, grey in its empty input box.
#[must_use]
pub fn parse_claude_suggestion(ansi: &str) -> Option<String> {
    let grey = claude_grey_input(ansi)?;
    if claude_tip_re().is_match(&grey) {
        None
    } else {
        Some(grey)
    }
}

/// What Claude Code's input box shows in grey while it is empty (a suggested prompt, or the
/// new-session tip), `None` when the box holds typed text or nothing.
#[must_use]
pub fn claude_grey_input(ansi: &str) -> Option<String> {
    let lines: Vec<&str> = ansi
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let plain: Vec<String> = lines.iter().map(|l| strip_ansi_and_osc(l)).collect();
    let mut index = plain.len() as isize - 1;
    while index >= 0 && !is_solid_rule(js_trim(&plain[index as usize])) {
        index -= 1;
    }
    index -= 1;
    if index < 1 {
        return None;
    }
    let idx = index as usize;
    let prompt_line = &plain[idx];
    let has_prompt_ws = prompt_line
        .strip_prefix('❯')
        .and_then(|rest| rest.chars().next())
        .is_some_and(is_js_whitespace);
    if !has_prompt_ws || !is_solid_rule(js_trim(&plain[idx - 1])) {
        return None;
    }
    let mut text = String::new();
    let mut seen_prompt = false;
    let mut cursor = false;
    let after_prompt_byte = prompt_line.find('❯').map_or(0, |p| p + '❯'.len_utf8());
    let mut pill = ide_pill_chars(&prompt_line[after_prompt_byte..]);
    let runs = sgr_runs(lines[idx]);
    for &(run, dim, inverse) in &runs {
        for ch in run.chars() {
            if !seen_prompt {
                if ch == '❯' {
                    seen_prompt = true;
                }
                continue;
            }
            if pill > 0 {
                pill -= 1;
                continue;
            }
            let blank = is_js_whitespace(ch);
            if !(dim || blank || (inverse && is_js_blank(&text) && !cursor)) {
                return None;
            }
            if !dim && !blank {
                cursor = true;
            }
            text.push(ch);
        }
    }
    if cursor && !runs.iter().any(|&(run, dim, _)| dim && !is_js_blank(run)) {
        return None;
    }
    let replaced = text.replace('\u{00a0}', " ");
    let suggestion = js_trim(&replaced);
    if suggestion.is_empty() {
        None
    } else {
        Some(suggestion.to_owned())
    }
}

enum InputBox<'a> {
    Whole {
        plain: Vec<String>,
        raw: Vec<&'a str>,
    },
    Clipped,
}

fn is_box_rule(line: &str) -> bool {
    let trimmed = js_trim(line);
    is_solid_rule(trimmed) || box_labeled_rule_re().is_match(trimmed)
}

fn claude_input_box(screen: &str) -> Option<InputBox<'_>> {
    let raw: Vec<&str> = screen
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let plain: Vec<String> = raw
        .iter()
        .map(|l| js_trim_end(&strip_ansi_and_osc(l)).to_owned())
        .collect();
    let mut end = plain.len() as isize - 1;
    while end >= 0 && !is_box_rule(&plain[end as usize]) {
        end -= 1;
    }
    if end < 0 {
        return None;
    }
    let mut start = end - 1;
    while start >= 0 && !is_box_rule(&plain[start as usize]) {
        start -= 1;
    }
    if start < 0 {
        return Some(InputBox::Clipped);
    }
    let s = (start + 1) as usize;
    let e = end as usize;
    Some(InputBox::Whole {
        plain: plain[s..e].to_vec(),
        raw: raw[s..e].to_vec(),
    })
}

/// Whether an ANSI read sets no color and no dim anywhere, as Claude Code draws under `NO_COLOR`.
fn colorless(ansi: &str) -> bool {
    for caps in sgr_color_re().captures_iter(ansi) {
        let params = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let params = if params.is_empty() { "0" } else { params };
        for token in params.split([';', ':']) {
            let code = if token.is_empty() {
                Some(0u32)
            } else {
                token.parse::<u32>().ok()
            };
            if let Some(c) = code
                && (c == 2
                    || (30..=38).contains(&c)
                    || (40..=48).contains(&c)
                    || (90..=97).contains(&c)
                    || (100..=107).contains(&c))
            {
                return false;
            }
        }
    }
    true
}

/// Whether Claude Code's input box is not known to be empty.
#[must_use]
pub fn claude_input_draft(live: &str, colors: Option<&str>) -> bool {
    let Some(box_state) = claude_input_box(live) else {
        return false;
    };
    let InputBox::Whole { plain, .. } = box_state else {
        return true;
    };
    let Some(first_row) = plain.first() else {
        return true;
    };
    if !first_row.starts_with('❯') {
        return true;
    }
    let after_prompt = &first_row['❯'.len_utf8()..];
    let after_pill = without_ide_pill(after_prompt);
    let mut rest_joined = String::from(&after_pill);
    for row in &plain[1..] {
        rest_joined.push('\n');
        rest_joined.push_str(row);
    }
    if is_js_blank(&rest_joined.replace('\u{00a0}', " ")) {
        return false;
    }
    let plain_joined = plain.join("\n");
    if folded_placeholder(&plain_joined, false) {
        return true;
    }
    let Some(colors_str) = colors else {
        return true;
    };
    let Some(InputBox::Whole {
        plain: shown_plain,
        raw: shown_raw,
    }) = claude_input_box(colors_str)
    else {
        return true;
    };
    if shown_plain.join("\n") != plain_joined {
        return true;
    }
    if plain.len() == 1
        && claude_tip_row_re().is_match(js_trim(&after_pill.replace('\u{00a0}', " ")))
        && colorless(colors_str)
    {
        return false;
    }
    let mut prompt = false;
    let mut pill = ide_pill_chars(after_prompt);
    let mut first = true;
    let mut cursor = false;
    let mut grey = false;
    for row in shown_raw {
        for (run, dim, inverse) in sgr_runs(row) {
            for ch in run.chars() {
                if !prompt {
                    prompt = ch == '❯';
                    continue;
                }
                if pill > 0 {
                    pill -= 1;
                    continue;
                }
                if is_js_whitespace(ch) {
                    continue;
                }
                if dim {
                    grey = true;
                } else if first && inverse {
                    cursor = true;
                } else {
                    return true;
                }
                first = false;
            }
        }
    }
    cursor && !grey
}

#[must_use]
pub fn claude_input_empty(live: &str, colors: Option<&str>) -> bool {
    matches!(
        claude_input_box(live),
        Some(InputBox::Whole { ref plain, .. }) if plain.first().is_some_and(|r| r.starts_with('❯'))
    ) && !claude_input_draft(live, colors)
}

/// Clearable single-row draft text, or `None` when not safely clearable with `CLAUDE_CLEAR_INPUT_KEYS`.
#[must_use]
pub fn claude_clearable_draft(live: &str, colors: Option<&str>) -> Option<String> {
    let colors_str = colors?;
    if !claude_input_draft(live, Some(colors_str)) {
        return None;
    }
    let Some(InputBox::Whole { plain, raw }) = claude_input_box(live) else {
        return None;
    };
    if plain.len() != 1 || !plain[0].starts_with('❯') {
        return None;
    }
    if folded_placeholder(&plain[0], false) {
        return None;
    }
    let row = strip_ansi_and_osc(raw[0]);
    let Some(InputBox::Whole { raw: shown_raw, .. }) = claude_input_box(colors_str) else {
        return None;
    };
    if shown_raw.len() != 1 || strip_ansi_and_osc(shown_raw[0]) != row {
        return None;
    }
    let after_prompt = &row['❯'.len_utf8()..];
    let draft = match claude_ide_pill_re().find(after_prompt) {
        Some(m) => &after_prompt[m.end()..],
        None => after_prompt
            .strip_prefix(' ')
            .or_else(|| after_prompt.strip_prefix('\u{00a0}'))
            .unwrap_or(after_prompt),
    };
    if is_js_blank(draft) {
        None
    } else {
        Some(draft.to_owned())
    }
}

/// The live input box as plain text, whole, or `None` when missing or clipped.
#[must_use]
pub fn claude_input_box_content(live: &str) -> Option<String> {
    let Some(InputBox::Whole { plain, .. }) = claude_input_box(live) else {
        return None;
    };
    let joined = plain
        .iter()
        .map(|row| js_trim_end(&row.replace('\u{00a0}', " ")).to_owned())
        .collect::<Vec<_>>()
        .join("\n");
    Some(js_trim(&joined).to_owned())
}

/// Whether `text` contains a folded paste/image/truncated placeholder (ignoring whitespace wraps).
#[must_use]
pub fn folded_placeholder(text: &str, whole: bool) -> bool {
    let compact: String = text.chars().filter(|&c| !is_js_whitespace(c)).collect();
    if whole {
        folded_whole_re().is_match(&compact)
    } else {
        folded_start_re().is_match(&compact)
    }
}

/// The box a refusal may offer to send anyway over, or `None` when missing or clipped.
#[must_use]
pub fn claude_send_anyway_box(live: &str) -> Option<String> {
    claude_input_box_content(live)
}

/// Whether Claude Code's rewind dialog is open without Claude's input box below it.
#[must_use]
pub fn claude_rewind_open(screen: &str) -> bool {
    claude_rewind_panel_below(screen)
        .is_some_and(|below| claude_input_box_content(&below).is_none())
}

#[must_use]
pub fn shown_input_box(content: &str) -> String {
    if utf16_len(content) > INPUT_BOX_SHOWN_CHARS {
        format!("{}…", slice_utf16(content, INPUT_BOX_SHOWN_CHARS))
    } else {
        content.to_owned()
    }
}

#[must_use]
pub fn claude_input_box_text(live: &str) -> String {
    shown_input_box(&claude_input_box_content(live).unwrap_or_default())
}

/// Whether the chat's own last message `sent` is back in Claude Code's input box as typed text.
#[must_use]
pub fn claude_restored_draft(
    live: &str,
    colors: Option<&str>,
    sent: Option<&str>,
) -> Option<String> {
    let sent_str = sent?;
    if is_js_blank(sent_str) {
        return None;
    }
    let colors_str = colors?;
    if !claude_input_draft(live, Some(colors_str)) {
        return None;
    }
    let Some(InputBox::Whole { plain, .. }) = claude_input_box(live) else {
        return None;
    };
    if !plain.first().is_some_and(|r| r.starts_with('❯')) {
        return None;
    }
    if folded_placeholder(&plain.join("\n"), false) {
        return None;
    }
    let rows: Vec<String> = plain
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let body = if idx == 0 {
                without_ide_pill(&row['❯'.len_utf8()..])
            } else {
                row.clone()
            };
            js_trim(&body.replace('\u{00a0}', " ")).to_owned()
        })
        .collect();
    let text_owned = js_trim(&sent_str.replace('\u{00a0}', " ")).to_owned();
    let text = text_owned.as_str();
    let mut at: HashSet<usize> = HashSet::new();
    at.insert(0);
    for (idx, row) in rows.iter().enumerate() {
        let mut next: HashSet<usize> = HashSet::new();
        for &from in &at {
            let mut starts = Vec::with_capacity(2);
            starts.push(from);
            if idx > 0
                && let Some(ch) = text.get(from..).and_then(|s| s.chars().next())
                && is_js_whitespace(ch)
            {
                starts.push(from + ch.len_utf8());
            }
            for start in starts {
                if text
                    .get(start..)
                    .is_some_and(|s| s.starts_with(row.as_str()))
                {
                    next.insert(start + row.len());
                }
            }
        }
        at = next;
    }
    if at.contains(&text.len()) {
        Some(sent_str.to_owned())
    } else {
        None
    }
}

fn screen_lines(text: &str) -> String {
    let stripped = strip_ansi_and_osc(text);
    let joined = stripped
        .split('\n')
        .map(|l| js_trim_end(l.strip_suffix('\r').unwrap_or(l)))
        .collect::<Vec<_>>()
        .join("\n");
    js_trim_end(&joined).to_owned()
}

fn tail_slice<'a>(arr: &'a [&'a str], n: usize) -> &'a [&'a str] {
    if n == 0 || n >= arr.len() {
        arr
    } else {
        &arr[arr.len() - n..]
    }
}

fn same_bottom(colors: &[&str], live: &[&str], from: Option<usize>) -> bool {
    let Some(n) = from else {
        return colors == live;
    };
    colors.len() == live.len() && tail_slice(colors, n) == tail_slice(live, n)
}

/// Whether a colored read shows the live screen.
#[must_use]
pub fn viewport_shows_live(
    scroll_before: Option<ScrollOffset>,
    scroll_after: Option<ScrollOffset>,
    colors: &str,
    before: &str,
    live: &str,
    from: Option<usize>,
) -> bool {
    let at_bottom = match (scroll_before, scroll_after) {
        (Some(sb), Some(sa)) => sb.offset_from_bottom == 0 && sa.offset_from_bottom == 0,
        (None, None) => {
            let c_str = screen_lines(colors);
            let l_str = screen_lines(live);
            let c_lines: Vec<&str> = c_str.split('\n').collect();
            let l_lines: Vec<&str> = l_str.split('\n').collect();
            same_bottom(&c_lines, &l_lines, from)
        }
        _ => false,
    };
    at_bottom && live == before
}

/// How many rows from the bottom Claude's input box starts (its top rule), or `None` without a whole box.
#[must_use]
pub fn claude_box_rows(screen: &str) -> Option<usize> {
    let lines_str = screen_lines(screen);
    let plain: Vec<&str> = lines_str.split('\n').collect();
    let mut end = plain.len() as isize - 1;
    while end >= 0 && !is_box_rule(plain[end as usize]) {
        end -= 1;
    }
    let mut start = end - 1;
    while start >= 0 && !is_box_rule(plain[start as usize]) {
        start -= 1;
    }
    if end < 0 || start < 0 {
        None
    } else {
        Some(plain.len() - start as usize)
    }
}

/// Whether a colored read of the history's last rows shows the live screen.
#[must_use]
pub fn history_end_shows_live(colors: &str, colors_after: &str, lives: &[&str]) -> bool {
    colors == colors_after
        && !colorless(colors)
        && !lives.is_empty()
        && lives.iter().all(|&l| l == lives[0])
        && screen_lines(colors) == screen_lines(lives[0])
}

#[must_use]
pub fn is_claude_held(prompt: &ClaudeInputPromptStub) -> bool {
    prompt.responder.as_deref() == Some("claude-held")
}

/// Pure injectable version of `claudeHeldIsGrey`: given the ANSI viewport read (or `None` on failure).
#[must_use]
pub fn claude_held_is_grey(prompt: &ClaudeInputPromptStub, viewport_ansi: Option<&str>) -> bool {
    if !is_claude_held(prompt) {
        return false;
    }
    let Some(ansi) = viewport_ansi else {
        return false;
    };
    let Some(grey) = claude_grey_input(ansi) else {
        return false;
    };
    normalize_text(&grey) == normalize_text(prompt.body.as_deref().unwrap_or(""))
}
