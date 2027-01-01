use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use regex::Regex;

use crate::claude_model_switch::parse_claude_model_switch;
use crate::interaction_plan::picker_plan;
use crate::pi_ask_tabs::pi_active_tab;
use crate::shared::{
    AnswerStep, CardTextVar, CardWords, DialogReader, DialogReaderOptions, EditorCursor,
    HashedOverrides, InteractivePromptAnswer, ListMode, NumberedRow, OptionPreview, ParsedPrompt,
    PromptDraft, PromptDraftOption, PromptDraftStep, PromptInternal, PromptKind, RereadMode,
    TabIdentity, ansi_re, byte_to_utf16_index, cached_regex, clean_line, dialog_reader,
    display_width, editor_rows_match, english_of, find_last_index, finish_prompt, grapheme_width,
    graphemes_with_indices, is_divider, join_wrapped, key, key_steps, key_steps_str, list_names,
    list_rows, menu_rows, navigation_keys, nearest_question, normalize_text, numbered_option_re,
    own, own_vars, parse_numbered_rows, plain_lines, screen_width, selected_re, sequential_rows,
    slider_keys, solid_rule_re, split_raw_lines, strip_ansi, utf16_index_of, wrapped,
};

pub const CLAUDE_ASK_HINT_PATTERN: &str =
    r"(?i)enter to select.*(?:↑/↓|tab/arrow keys) to navigate.*esc to cancel";
pub const CLAUDE_CONFIRM_HINT_PATTERN: &str =
    r"(?i)enter to confirm.*esc to (?:cancel|exit|go back)";
pub const CLAUDE_EFFORT_HINT_PATTERN: &str =
    r"(?i)←/→ to adjust\s*·\s*enter to confirm\s*·\s*s for this session only\s*·\s*esc to cancel";
pub const CLAUDE_REWIND_OPEN_MESSAGE: &str =
    "Claude Code's rewind dialog is open; finish or close it in the terminal (Esc), then send";
pub const INVISIBLE_CHAR_PATTERN: &str = r"[\p{Cf}\p{Mn}\p{Me}\u{115F}\u{1160}\u{3164}\u{FFA0}]";

const CLAUDE_TABS_PATTERN: &str = r"^←\s+[☐☒☑✔]";
const CLAUDE_HELD_HINT_PATTERN: &str =
    r"(?i)^Removed (\d+) invisible characters?\s*·\s*review and press \S+ to send$";
const CLAUDE_HINT_LINES: usize = 16;
const CLAUDE_PREVIEW_HINT_PATTERN: &str = r"(?i)\bn to add notes\b";
const PREVIEW_EDGE: &str = "┌│└├╭╰┐┘╮╯";
const CLAUDE_SIDE_PANEL_MIN_COLUMN: usize = 40;
const CLAUDE_SIDE_PANEL_MIN_ROWS: usize = 8;
const CLAUDE_PREVIEW_MIN_WIDTH: usize = 20;
pub(crate) const CLAUDE_CALL_PATTERN: &str = r"^[●⏺]\s+(?:[A-Za-z0-9_.:/-]+|\S.* \(MCP\))\(";
const CLAUDE_COLLAPSED_PATTERN: &str = r"(?i)\(ctrl\+o\s+to\s+expand\)";
const OWN_LINE_PATTERN: &str = r"^\s*(?:(?:[-*•]|\d+[.)])\s|[│├└┌┬┼─╭╰])";
const PROSE_PATTERN: &str = r#"^[\p{L}\p{N}\s.,:;!?'"’‘“”()\-–—…%&。、，！？：；「」『』（）]+$"#;
const OPTION_PATTERN: &str = r"(?:^|\s)--?\w";
const COMMAND_LINE_PATTERN: &str = r"^\s*(?:\$\s+\S|(?:git|gh|npm|npx|bun|bunx|yarn|pnpm|node|deno|python3?|pip3?|uv|cargo|rustc|go|make|cd|ls|rm|cp|mv|mkdir|cat|echo|curl|wget|ssh|scp|rsync|sudo|docker|kubectl|helm|terraform|export|source|chmod|chown|tar|grep|rg|sed|awk|find|touch|kill|systemctl|brew|apt|apt-get|dnf|herdr|claude|codex|tmux)(?:\s|$)|\S*(?:/|\w\.[a-z][a-z0-9]{0,5}\b)\S*[.,;:]?\s*$)";
const SENTENCE_END_PATTERN: &str = r#"[.!?\u{2026}\u{3002}\u{ff01}\u{ff1f}]["'\u{201d}\u{2019})\u{005d}\u{300d}\u{300f}\u{ff09}]*$"#;
const UNSPACED_PATTERN: &str = r"[\p{scx=Han}\p{scx=Hiragana}\p{scx=Katakana}]";
const CLAUDE_GOAL_STATUS_PATTERN: &str =
    r"^running \d+[dhms](?: \d+[dhms])* · \d[\d,.]*[kKmM]? tokens$";
const CLAUDE_MODEL_ROW_PATTERN: &str = r"^\s*([❯›>↑↓])?\s*(\d+)\.\s+(\S.*)$";
const CLAUDE_MODEL_MORE_PATTERN: &str = r"^…\s*\+(\d+) models?$";
const CLAUDE_MODEL_UNDER_LINES: usize = 3;
const CLAUDE_EFFORT_LEVEL_PATTERN: &str = r"\b(?:low|medium|high|xhigh|max)\b";
const CLAUDE_EFFORT_ALIGN: f64 = 3.0;
const CLAUDE_EFFORT_UNDER_LINES: usize = 12;
const CLAUDE_ULTRACODE_STATE_PATTERN: &str = r"(?:^|\s{2,})Ultracode {2}(on|off)$";
const CLAUDE_ULTRACODE_KEY_PATTERN: &str = r"(?:^|\s{2,})(\S+(?: \S+)*) to toggle$";
const CLAUDE_ULTRACODE_LINE_PATTERN: &str = r"^Ultracode:(?:\s|…|$)";
const CLAUDE_TASKS_HEAD_PATTERN: &str =
    r"^(\d+) tasks \(\d+ done, (?:\d+ in progress, )?\d+ open\)$";
const CLAUDE_TASK_ROW_PATTERN: &str = r"^[◻◼✔]\s";
const CLAUDE_TASKS_MORE_PATTERN: &str = r"^…\s\+\d+ pending$";
const LABELED_RULE_PATTERN: &str = r"^─{3,}\s.*─$";
const CLAUDE_HINT_TAIL_PATTERN: &str = r"(?i)\besc to (?:cancel|exit|go back)\b";

fn build_guard_pattern(parts: &[&str]) -> String {
    let mut out = String::from("(?i)");
    for (pi, part) in parts.iter().enumerate() {
        if pi > 0 {
            out.push_str(".*");
        }
        let non_ws: Vec<char> = part.chars().filter(|c| !c.is_whitespace()).collect();
        for (ci, ch) in non_ws.iter().enumerate() {
            if ci > 0 {
                out.push_str(r"\s*");
            }
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            out.push_str(&regex::escape(s));
        }
    }
    out
}

pub fn claude_ask_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, CLAUDE_ASK_HINT_PATTERN)
}

pub fn claude_confirm_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, CLAUDE_CONFIRM_HINT_PATTERN)
}

pub fn claude_effort_hint_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, CLAUDE_EFFORT_HINT_PATTERN)
}

pub fn claude_effort_guard_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let pat = build_guard_pattern(&["←/→ to adjust · Enter to confirm", "Esc to cancel"]);
    cached_regex(&RE, &pat)
}

pub fn claude_model_guard_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let pat = build_guard_pattern(&[
        "Enter to set as default",
        "s to use this session only",
        "Esc to cancel",
    ]);
    cached_regex(&RE, &pat)
}

pub fn invisible_char_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, INVISIBLE_CHAR_PATTERN)
}

fn compact_lines(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        let c = clean_line(line);
        if !is_divider(&c) {
            for ch in c.chars() {
                if !ch.is_whitespace() {
                    out.push(ch);
                }
            }
        }
    }
    out
}

fn hint_at(lines: &[String], index: usize, re: &Regex, end: usize) -> bool {
    let Some(line) = lines.get(index) else {
        return false;
    };
    let c = clean_line(line);
    if c.is_empty() || is_divider(&c) {
        return false;
    }
    let slice_end = end.min(lines.len());
    re.find(&compact_lines(&lines[index..slice_end]))
        .is_some_and(|m| m.start() == 0)
}

// ---------------------------------------------------------------------------
// Side panel & preview box helpers
// ---------------------------------------------------------------------------

fn index_at_column(line: &str, column: usize) -> Option<usize> {
    let mut width = 0usize;
    for (byte_idx, seg) in graphemes_with_indices(line) {
        if width == column {
            return Some(byte_idx);
        }
        width += grapheme_width(seg);
    }
    if width == column {
        Some(line.len())
    } else {
        None
    }
}

pub fn without_claude_side_panel(screen: &str) -> String {
    let lines = plain_lines(screen, false);
    let edges = |line: &str| -> Vec<usize> {
        let mut columns = Vec::new();
        let mut width = 0usize;
        for (_, seg) in graphemes_with_indices(line) {
            if seg == "│" {
                columns.push(width);
            }
            width += grapheme_width(seg);
        }
        columns
    };
    let top: Vec<usize> = edges(lines.first().map_or("", String::as_str))
        .into_iter()
        .filter(|&at| at >= CLAUDE_SIDE_PANEL_MIN_COLUMN)
        .collect();
    if top.is_empty() {
        return without_claude_edgeless_panel(screen, &lines);
    }
    let row_edges: Vec<Vec<usize>> = lines
        .iter()
        .enumerate()
        .map(
            |(index, line)| {
                if index == 0 { top.clone() } else { edges(line) }
            },
        )
        .collect();
    let rows_at = |column: usize| -> usize {
        let mut rows = 0usize;
        while rows < lines.len() && row_edges[rows].contains(&column) {
            rows += 1;
        }
        rows
    };
    let through_footer = |rows: usize| -> bool {
        rows >= CLAUDE_SIDE_PANEL_MIN_ROWS
            && lines[rows..].iter().all(|line| line.trim().is_empty())
    };
    let Some(&column) = top.iter().find(|&&at| through_footer(rows_at(at))) else {
        return without_claude_edgeless_panel(screen, &lines);
    };
    let rows = rows_at(column);
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if index < rows
                && let Some(at) = index_at_column(line, column)
            {
                line[..at].trim_end().to_string()
            } else {
                line.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn without_claude_edgeless_panel(screen: &str, lines: &[String]) -> String {
    let column = lines
        .iter()
        .map(|line| line.chars().take_while(|&c| c == '─').count())
        .max()
        .unwrap_or(0);
    if column < CLAUDE_SIDE_PANEL_MIN_COLUMN {
        return screen.to_string();
    }
    // Some(Some(at)) = cuttable at byte `at`; Some(None) = line shorter/equal to column; None = invalid
    let mut starts: Vec<Option<usize>> = Vec::with_capacity(lines.len());
    for line in lines {
        if display_width(line) <= column {
            starts.push(None);
        } else if let Some(at) = index_at_column(line, column)
            && line.get(at..).is_some_and(|s| s.starts_with(' '))
        {
            starts.push(Some(at));
        } else {
            return screen.to_string();
        }
    }
    let closable = lines
        .iter()
        .take(3)
        .enumerate()
        .any(|(index, line)| starts[index].is_some() && line.trim_end().ends_with('✕'));
    if !closable {
        return screen.to_string();
    }
    split_raw_lines(screen)
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if starts.get(index).copied().flatten().is_some() {
                colored_before(line, column)
            } else {
                (*line).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn colored_before(line: &str, column: usize) -> String {
    let Some(re) = ansi_re() else {
        return line.trim_end().to_string();
    };
    let mut kept = String::new();
    let mut width = 0usize;
    let mut last = 0usize;
    for m in re.find_iter(line) {
        let plain_part = &line[last..m.start()];
        for (_, seg) in graphemes_with_indices(plain_part) {
            width += grapheme_width(seg);
            if width > column {
                return kept.trim_end().to_string();
            }
            kept.push_str(seg);
        }
        kept.push_str(m.as_str());
        last = m.end();
    }
    let tail = &line[last..];
    for (_, seg) in graphemes_with_indices(tail) {
        width += grapheme_width(seg);
        if width > column {
            return kept.trim_end().to_string();
        }
        kept.push_str(seg);
    }
    kept.trim_end().to_string()
}

struct PreviewBox {
    top: usize,
    column: usize,
    inner: usize,
}

fn preview_box(lines: &[String], from: usize, to: usize) -> Option<PreviewBox> {
    static CORNER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static RIGHT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let corner_re = cached_regex(&CORNER_RE, r"\s{2,}[┌╭]")?;
    let right_re = cached_regex(&RIGHT_RE, r"^[─━]*[┐╮]")?;

    let to = to.min(lines.len().saturating_sub(1));
    for (index, line) in lines.iter().enumerate().take(to + 1).skip(from) {
        let Some(corner) = corner_re.find_iter(line).last() else {
            continue;
        };
        let corner_str = corner.as_str();
        let last_ch = corner_str.chars().next_back()?;
        let left_byte = corner.end() - last_ch.len_utf8();
        let after_corner = &line[corner.end()..];
        let inner = match right_re.find(after_corner) {
            None => 0,
            Some(m) => m.as_str().chars().count().saturating_sub(1),
        };
        return Some(PreviewBox {
            top: index,
            column: display_width(&line[..left_byte]),
            inner,
        });
    }
    None
}

fn preview_text(lines: &[String], box_: &PreviewBox) -> Option<(String, Option<usize>)> {
    static HIDDEN_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let hidden_re = cached_regex(&HIDDEN_RE, r"(?i)(\d+)\s+lines?\s+hidden")?;

    let mut rows = Vec::new();
    let mut hidden: Option<usize> = None;
    for line in lines.iter().skip(box_.top + 1) {
        let at = index_at_column(line, box_.column)?;
        let edge = line.get(at..)?.chars().next()?;
        if edge == '│' {
            let right = index_at_column(line, box_.column + box_.inner + 1)?;
            if !line.get(right..).is_some_and(|s| s.starts_with('│')) {
                return None;
            }
            let content_start = at + '│'.len_utf8();
            let inner = line.get(content_start..right)?;
            let trimmed = inner.strip_prefix(' ').unwrap_or(inner).trim_end();
            rows.push(trimmed.to_string());
        } else if edge == '├' {
            if let Some(n) = hidden_re
                .captures(line)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<usize>().ok())
                .filter(|&n| n > 0)
            {
                hidden = Some(n);
            }
        } else if edge == '└' || edge == '╰' {
            let joined = rows.join("\n");
            let text = joined.trim_matches('\n').to_string();
            return if text.is_empty() {
                None
            } else {
                Some((text, hidden))
            };
        } else {
            return None;
        }
    }
    None
}

fn without_preview(lines: &[String], from: usize, to: usize) -> Vec<String> {
    static NOTES_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let notes_re = cached_regex(&NOTES_RE, r"(?i)^\s*Notes:\s+press n to add notes\b.*$");

    let first = menu_rows(lines, from, to).first().map(|r| r.line_index);
    let box_ = first
        .and_then(|f| preview_box(lines, f, f))
        .or_else(|| preview_box(lines, from, to));
    let column = box_.as_ref().map(|b| b.column);
    let top = box_.as_ref().map(|b| b.top).unwrap_or(usize::MAX);

    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let cut = if let Some(col) = column
                && col >= 2
                && index >= top
                && let Some(at) = index_at_column(line, col)
                && let Some(edge) = line.get(at..).and_then(|s| s.chars().next())
                && PREVIEW_EDGE.contains(edge)
                && at >= 2
                && line.get(at - 2..at) == Some("  ")
            {
                line[..at].trim_end().to_string()
            } else {
                line.clone()
            };
            match notes_re {
                Some(re) => re.replace(&cut, "").into_owned(),
                None => cut,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Claude question & tabs
// ---------------------------------------------------------------------------

struct ClaudeTabBar {
    index: usize,
    whole: bool,
    tabs: Vec<(String, bool)>,
}

fn claude_chip(lines: &[String], first_row: usize) -> Option<String> {
    static TABS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CHIP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let tabs_re = cached_regex(&TABS_RE, CLAUDE_TABS_PATTERN)?;
    let chip_re = cached_regex(&CHIP_RE, r"^[☐☒☑✔]\s+(\S.*)$")?;

    let min_idx = first_row.saturating_sub(40);
    for index in (min_idx..first_row).rev() {
        let line = clean_line(&lines[index]);
        if is_divider(&line) || tabs_re.is_match(&line) {
            return None;
        }
        if let Some(caps) = chip_re.captures(&line)
            && let Some(m) = caps.get(1)
        {
            return Some(m.as_str().trim().to_string());
        }
    }
    None
}

fn parse_claude_tab_entries(line: &str) -> Vec<(String, bool)> {
    let s = line.strip_prefix('←').unwrap_or(line);
    let s = s.strip_suffix('→').unwrap_or(s);

    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < s.len() {
        let rest = &s[pos..];
        let Some(rel) = rest.find(['☐', '☒', '☑', '✔']) else {
            break;
        };
        let mark_start = pos + rel;
        let Some(mark) = s[mark_start..].chars().next() else {
            break;
        };
        let after_mark = mark_start + mark.len_utf8();
        let after_ws_rel = s[after_mark..]
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(s.len() - after_mark);
        if after_ws_rel == 0 {
            pos = after_mark;
            continue;
        }
        let label_start = after_mark + after_ws_rel;
        if label_start >= s.len() {
            break;
        }
        // Scan until 2+ whitespace chars or end-of-string
        let tail = &s[label_start..];
        let mut label_end_rel = tail.len();
        let mut chars = tail.char_indices().peekable();
        while let Some((idx, ch)) = chars.next() {
            if ch.is_whitespace() {
                if let Some(&(_, next_ch)) = chars.peek() {
                    if next_ch.is_whitespace() {
                        label_end_rel = idx;
                        break;
                    }
                } else {
                    label_end_rel = idx;
                    break;
                }
            }
        }
        let label = tail[..label_end_rel].trim();
        if !label.is_empty() && mark != '✔' {
            out.push((label.to_string(), mark != '☐'));
        }
        pos = label_start + label_end_rel;
    }
    out
}

fn claude_tabs(lines: &[String], before_index: usize) -> Option<ClaudeTabBar> {
    static TABS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let tabs_re = cached_regex(&TABS_RE, CLAUDE_TABS_PATTERN)?;
    let rule_re = solid_rule_re()?;

    let min_idx = before_index.saturating_sub(60);
    for index in (min_idx..before_index).rev() {
        let line = clean_line(&lines[index]);
        if rule_re.is_match(&line) {
            return None;
        }
        if !tabs_re.is_match(&line) {
            continue;
        }
        let tabs = parse_claude_tab_entries(&line);
        let whole = line.ends_with('→');
        return Some(ClaudeTabBar { index, whole, tabs });
    }
    None
}

struct ClaudeTabSteps {
    steps: Vec<PromptDraftStep>,
    index: usize,
    identity: String,
}

fn claude_tab_steps(colored_line: &str, bar: &ClaudeTabBar) -> Option<ClaudeTabSteps> {
    if !bar.whole || bar.tabs.len() < 2 {
        return None;
    }
    let plain = strip_ansi(colored_line);
    let marks: Vec<(usize, char)> = plain
        .char_indices()
        .filter(|&(_, c)| matches!(c, '☐' | '☒' | '☑' | '✔'))
        .collect();
    if marks.len() != bar.tabs.len() + 1 || marks.last().map(|&(_, c)| c) != Some('✔') {
        return None;
    }
    let markers: Vec<usize> = marks
        .iter()
        .map(|&(byte_idx, _)| byte_to_utf16_index(&plain, byte_idx))
        .collect();
    let index = pi_active_tab(colored_line, &markers, true)?;

    let mut steps: Vec<PromptDraftStep> = Vec::with_capacity(bar.tabs.len() + 1);
    for (at, (label, answered)) in bar.tabs.iter().enumerate() {
        steps.push(PromptDraftStep {
            label: label.clone().into(),
            answered: *answered,
            current: at == index,
            can_navigate: if at != index { Some(true) } else { None },
        });
    }
    let submit_at = bar.tabs.len();
    steps.push(PromptDraftStep {
        label: "Submit".into(),
        answered: false,
        current: submit_at == index,
        can_navigate: if submit_at != index { Some(true) } else { None },
    });

    let pairs: Vec<serde_json::Value> = bar
        .tabs
        .iter()
        .map(|(label, answered)| serde_json::json!([label, answered]))
        .collect();
    let identity = serde_json::to_string(&pairs).unwrap_or_default();

    Some(ClaudeTabSteps {
        steps,
        index,
        identity,
    })
}

fn claude_question_text(lines: &[String], tabs_index: isize, first_row: usize) -> Option<String> {
    static TABS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CHIP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let tabs_re = cached_regex(&TABS_RE, CLAUDE_TABS_PATTERN)?;
    let chip_re = cached_regex(&CHIP_RE, r"^[☐☒☑✔]\s+\S")?;

    let mut text = Vec::new();
    let lower = tabs_index.max(first_row as isize - 30);
    let mut index = first_row as isize - 1;
    while index > lower {
        let line = clean_line(&lines[index as usize]);
        if line.is_empty() {
            if !text.is_empty() {
                break;
            }
            index -= 1;
            continue;
        }
        if chip_re.is_match(&line) || is_divider(&line) || tabs_re.is_match(&line) {
            break;
        }
        text.push(line);
        index -= 1;
    }
    text.reverse();
    if text.is_empty() {
        None
    } else {
        Some(normalize_text(&text.join(" ")))
    }
}

fn claude_words_above(lines: &[String], first_row: usize) -> Option<String> {
    static STOP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CALL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static COLLAPSED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static OWN_LINE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PROSE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static OPTION_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CMD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SENTENCE_END_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static UNSPACED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BULLET_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static INDENT_HOOK_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let rule_re = solid_rule_re()?;
    let stop_re = cached_regex(&STOP_RE, r"^[❯●⏺⎿✻]")?;
    let call_re = cached_regex(&CALL_RE, CLAUDE_CALL_PATTERN)?;
    let collapsed_re = cached_regex(&COLLAPSED_RE, CLAUDE_COLLAPSED_PATTERN)?;
    let own_line_re = cached_regex(&OWN_LINE_RE, OWN_LINE_PATTERN)?;
    let prose_re = cached_regex(&PROSE_RE, PROSE_PATTERN)?;
    let option_re = cached_regex(&OPTION_RE, OPTION_PATTERN)?;
    let cmd_re = cached_regex(&CMD_RE, COMMAND_LINE_PATTERN)?;
    let sentence_end_re = cached_regex(&SENTENCE_END_RE, SENTENCE_END_PATTERN)?;
    let unspaced_re = cached_regex(&UNSPACED_RE, UNSPACED_PATTERN)?;
    let bullet_re = cached_regex(&BULLET_RE, r"^[●⏺]\s+")?;
    let indent_hook_re = cached_regex(&INDENT_HOOK_RE, r"^\s*⎿")?;

    let mut rule: Option<usize> = None;
    let min_idx = first_row.saturating_sub(60);
    for index in (min_idx..first_row).rev() {
        let line = clean_line(&lines[index]);
        if rule_re.is_match(&line) {
            rule = Some(index);
            break;
        } else if stop_re.is_match(&line) {
            return None;
        }
    }
    let rule = rule?;
    let width = display_width(&clean_line(&lines[rule]));

    let mut block: Vec<(String, String)> = Vec::new();
    let mut start: Option<usize> = None;
    for index in (0..rule).rev() {
        let drawn = strip_ansi(&lines[index]).trim_end().to_string();
        if collapsed_re.is_match(&drawn) || indent_hook_re.is_match(&drawn) {
            return None;
        }
        if drawn.is_empty() {
            block.push((drawn, String::new()));
        } else if let Some(rest) = drawn.strip_prefix("  ") {
            let text = rest.to_string();
            block.push((drawn, text));
        } else if bullet_re.is_match(&drawn) && !call_re.is_match(&drawn) {
            let text = bullet_re.replace(&drawn, "").into_owned();
            block.push((drawn, text));
            start = Some(index);
            break;
        } else {
            return None;
        }
    }
    start?;
    block.reverse();

    let all_joined: String = block
        .iter()
        .map(|(_, text)| text.trim())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed_re.is_match(&all_joined) {
        return None;
    }

    let mut groups: Vec<Vec<(String, String)>> = vec![Vec::new()];
    for item in block {
        if !item.1.is_empty() {
            if let Some(g) = groups.last_mut() {
                g.push(item);
            }
        } else if groups.last().is_some_and(|g| !g.is_empty()) {
            groups.push(Vec::new());
        }
    }

    let mut paragraphs: Vec<String> = Vec::new();
    for group in groups.into_iter().filter(|g| !g.is_empty()) {
        let sentence = group
            .last()
            .is_some_and(|(_, t)| sentence_end_re.is_match(t.trim_end()));
        let mut paragraph = String::new();
        let mut prev_drawn = String::new();
        let mut prev_text = String::new();
        for (drawn, text) in group {
            if paragraph.is_empty() {
                paragraph = text.clone();
            } else if !sentence {
                paragraph.push('\n');
                paragraph.push_str(&text);
            } else {
                let next = text.trim_start();
                let first = next.split_whitespace().next().unwrap_or("");
                let before_char = prev_text.trim_end().chars().next_back();
                let mut before_buf = [0u8; 4];
                let before_str = before_char.map_or("", |c| c.encode_utf8(&mut before_buf));
                let next_first_char = next.chars().next();
                let mut next_buf = [0u8; 4];
                let next_first_str = next_first_char.map_or("", |c| c.encode_utf8(&mut next_buf));

                let unspaced =
                    unspaced_re.is_match(before_str) || unspaced_re.is_match(next_first_str);
                let prose = prose_re.is_match(&prev_text)
                    && prose_re.is_match(&text)
                    && !option_re.is_match(&prev_text)
                    && !option_re.is_match(&text)
                    && !cmd_re.is_match(&prev_text)
                    && !cmd_re.is_match(&text)
                    && !own_line_re.is_match(&text)
                    && before_char != Some(':');
                let full = if unspaced {
                    display_width(&prev_drawn) >= width.saturating_sub(1)
                } else {
                    display_width(&prev_drawn) + 1 + display_width(first) >= width
                };
                if prose && full {
                    if !unspaced {
                        paragraph.push(' ');
                    }
                    paragraph.push_str(next);
                } else {
                    paragraph.push('\n');
                    paragraph.push_str(&text);
                }
            }
            prev_drawn = drawn;
            prev_text = text;
        }
        paragraphs.push(paragraph);
    }

    let words: String = paragraphs.join("\n\n").chars().take(12_000).collect();
    if words.trim().is_empty() {
        None
    } else {
        Some(words)
    }
}

pub fn parse_claude_question(screen: &str) -> Option<ParsedPrompt> {
    static PREVIEW_HINT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SUBMIT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TYPE_SOMETHING_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static MULTI_ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static EDITOR_FIRST_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static DIVIDER_DASH_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let ask_hint_re = claude_ask_hint_re()?;
    let preview_hint_re = cached_regex(&PREVIEW_HINT_RE, CLAUDE_PREVIEW_HINT_PATTERN)?;
    let submit_re = cached_regex(&SUBMIT_RE, r"^(?:[›>❯]\s*)?Submit$")?;
    let type_something_re = cached_regex(&TYPE_SOMETHING_RE, r"(?i)^Type something\.?$")?;
    let multi_row_re = cached_regex(&MULTI_ROW_RE, r"^\s*(?:[›>❯]\s*)?\d+\.\s+\[[ xX✓✔]\]")?;
    let editor_first_re = cached_regex(
        &EDITOR_FIRST_RE,
        r"^(\s*(?:[›>❯]\s*)?\d+\. (?:\[[ xX✓✔]\] )?)(.*)$",
    )?;
    let divider_dash_re = cached_regex(&DIVIDER_DASH_RE, r"^─{3,}\s*$")?;
    let sel_re = selected_re()?;

    let colored = split_raw_lines(screen);
    let raw = plain_lines(screen, false);
    let hint_index = find_last_index(&raw, |_, index| {
        ask_hint_re.is_match(&wrapped(&raw, index, 3))
    })?;
    let preview = preview_hint_re.is_match(&wrapped(&raw, hint_index, 3));
    let lines = if preview {
        without_preview(&raw, hint_index.saturating_sub(64), hint_index)
    } else {
        raw.clone()
    };
    let end = if preview {
        find_last_index(&lines[..hint_index], |line, _| is_divider(line))?
    } else {
        hint_index
    };
    let rows = menu_rows(&lines, hint_index.saturating_sub(64), end);

    let submit_line: Option<String> = if rows.len() < 2 {
        None
    } else {
        let prev_idx = rows[rows.len() - 2].line_index + 1;
        let last_idx = rows[rows.len() - 1].line_index;
        lines[prev_idx..last_idx]
            .iter()
            .map(|l| clean_line(l))
            .find(|l| submit_re.is_match(l))
    };
    let on_submit = submit_line.as_ref().is_some_and(|l| sel_re.is_match(l));
    let expected_selected = if on_submit { 0 } else { 1 };
    if !sequential_rows(&rows) || rows.iter().filter(|r| r.selected).count() != expected_selected {
        return None;
    }

    let chat_index = rows.iter().position(|r| r.label == "Chat about this");
    let mut custom_index = rows
        .iter()
        .position(|r| type_something_re.is_match(&r.label));
    let drafted = custom_index.is_none()
        && !preview
        && chat_index.is_some_and(|ci| {
            ci > 1
                && lines[rows[ci - 1].line_index + 1..rows[ci].line_index]
                    .iter()
                    .any(|line| is_divider(line))
        });
    if drafted && let Some(ci) = chat_index {
        custom_index = Some(ci - 1);
    }

    if preview {
        if custom_index.is_some() || chat_index.is_some() {
            return None;
        }
    } else {
        let ci = chat_index?;
        let cust = custom_index?;
        if ci != rows.len() - 1 || cust != ci - 1 || cust < 1 {
            return None;
        }
    }

    let tabs = claude_tabs(&lines, rows[0].line_index);
    let tabs_idx = tabs.as_ref().map_or(-1isize, |t| t.index as isize);
    let question = claude_question_text(&lines, tabs_idx, rows[0].line_index)
        .or_else(|| nearest_question(&lines, rows[0].line_index))?;
    let chip = if tabs.is_none() {
        claude_chip(&lines, rows[0].line_index)
    } else {
        None
    };

    let option_rows: &[NumberedRow] = if preview {
        &rows
    } else {
        &rows[..custom_index.unwrap_or(rows.len())]
    };
    let multi_select = option_rows
        .iter()
        .any(|row| multi_row_re.is_match(&lines[row.line_index]));
    if on_submit && !multi_select {
        return None;
    }
    let submit = multi_select && submit_line.is_some();
    let row_at = rows.iter().position(|r| r.selected);
    let selected_index: isize = if on_submit {
        (rows.len() - 1) as isize
    } else if let Some(ra) = row_at {
        if submit && ra == rows.len() - 1 {
            (ra + 1) as isize
        } else {
            ra as isize
        }
    } else {
        -1
    };

    let shown = tabs.as_ref().and_then(|bar| {
        let colored_line = colored.get(bar.index).copied().unwrap_or("");
        claude_tab_steps(colored_line, bar)
    });
    let open = tabs
        .as_ref()
        .and_then(|bar| bar.tabs.iter().position(|(_, answered)| !*answered));

    let nav = shown.filter(|s| tabs.as_ref().is_some_and(|bar| s.index < bar.tabs.len()));

    let current_tab = nav.as_ref().map(|n| n.index).or(open);
    let title: CardWords = if let (Some(bar), Some(cur)) = (&tabs, current_tab) {
        if bar.whole && bar.tabs.len() > 1 {
            own_vars(
                "{label} · {n} of {total}",
                vec![
                    ("label", CardTextVar::Str(bar.tabs[cur].0.clone())),
                    ("n", CardTextVar::Num((cur + 1) as i64)),
                    ("total", CardTextVar::Num(bar.tabs.len() as i64)),
                ],
            )
            .into()
        } else {
            bar.tabs[cur].0.clone().into()
        }
    } else if let Some(c) = chip {
        c.into()
    } else if multi_select {
        own("Multiple choice").into()
    } else {
        own("Question").into()
    };

    let words = claude_words_above(&raw, rows[0].line_index);
    let custom_option_index = if preview || (multi_select && !submit) {
        None
    } else {
        custom_index
    };
    let menu_labels: Vec<String> = if submit {
        let mut labels: Vec<String> = rows[..rows.len() - 1]
            .iter()
            .map(|r| r.label.clone())
            .collect();
        labels.push("Submit".to_string());
        if let Some(last) = rows.last() {
            labels.push(last.label.clone());
        }
        labels
    } else {
        rows.iter().map(|r| r.label.clone()).collect()
    };
    let checked_option_indices: Vec<usize> = option_rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| if r.checked { Some(i) } else { None })
        .collect();

    let custom_steps: Option<crate::shared::CustomStepsFn> =
        if drafted && let Some(cust) = custom_index {
            let sel = selected_index;
            let ms = multi_select;
            Some(Arc::new(move |text: &str, _| {
                let mut keys = navigation_keys(cust as isize - sel);
                keys.push("ctrl+k".to_string());
                keys.push("ctrl+u".to_string());
                let mut steps = key_steps(&keys);
                steps.push(AnswerStep::text(text));
                if ms {
                    steps.extend(key_steps_str(&[key::DOWN, key::ENTER]));
                } else {
                    steps.extend(key_steps_str(&[key::ENTER]));
                }
                steps
            }))
        } else {
            None
        };

    let mut parsed = finish_prompt(
        "claude",
        PromptDraft {
            kind: PromptKind::Question,
            title,
            question: question.clone().into(),
            body: None,
            options: option_rows
                .iter()
                .map(|r| {
                    PromptDraftOption::new(r.label.clone(), r.description.clone().map(Into::into))
                })
                .collect(),
            multi_select,
            custom_option_index,
            steps: nav.as_ref().map(|n| n.steps.clone()),
            can_step_back: nav.as_ref().map(|n| n.index > 0),
            ..Default::default()
        },
        PromptInternal {
            responder: "claude-question".to_string(),
            claude_tabs: nav.as_ref().map(|n| TabIdentity {
                identity: n.identity.clone(),
                index: n.index,
            }),
            approval_command: if tabs.is_none() {
                Some(Some(question))
            } else {
                None
            },
            approval_kind: if tabs.is_none() {
                Some("question".to_string())
            } else {
                None
            },
            menu_labels,
            selected_index,
            checked_option_indices,
            custom_menu_index: if preview { None } else { custom_index },
            reject_with_escape_index: None,
            custom_steps,
            ..Default::default()
        },
        HashedOverrides {
            steps: Some(None),
            can_step_back: Some(None),
            ..Default::default()
        },
    );

    if preview
        && let Some(box_) = preview_box(&raw, rows[0].line_index, rows[0].line_index)
        && box_.column >= 2
        && box_.inner >= CLAUDE_PREVIEW_MIN_WIDTH
        && let Some(ra) = row_at
        && ra < option_rows.len()
        && let Some((text, hidden_lines)) = preview_text(&raw, &box_)
    {
        parsed.prompt.option_preview = Some(OptionPreview {
            option_index: ra,
            text,
            hidden_lines,
        });
    }

    if let Some(cust) = custom_index
        && let Some(editor) = rows.get(cust)
        && drafted
        && (!multi_select || editor.checked)
    {
        let parsed_id = parsed.prompt.id.clone();
        let parsed_tabs = parsed.claude_tabs.clone();
        let parsed_checked = parsed.checked_option_indices.clone();
        let editor_selected = editor.selected;
        let editor_line_idx = editor.line_index;
        let chat_line_idx = chat_index.and_then(|ci| rows.get(ci)).map(|r| r.line_index);
        let raw_clone = raw.clone();

        parsed.custom_editor_matches = Some(Arc::new(move |expected, text, cursor| {
            let cursor_ok = if multi_select && cursor == EditorCursor::Submit {
                on_submit
            } else {
                editor_selected
            };
            if !cursor_ok
                || parsed_id != expected.prompt.id
                || parsed_tabs != expected.claude_tabs
                || parsed_checked != expected.checked_option_indices
            {
                return false;
            }
            let Some(ed_line) = raw_clone.get(editor_line_idx) else {
                return false;
            };
            let Some(caps) = editor_first_re.captures(ed_line) else {
                return false;
            };
            let prefix = caps.get(1).map_or("", |m| m.as_str());
            let first_rest = caps.get(2).map_or("", |m| m.as_str());
            let indent = " ".repeat(display_width(prefix));
            let rest_end = chat_line_idx.unwrap_or(raw_clone.len());
            let rest = &raw_clone[editor_line_idx + 1..rest_end];
            let Some(divider) = find_last_index(rest, |line, _| divider_dash_re.is_match(line))
            else {
                return false;
            };
            let submit_idx = if multi_select {
                match find_last_index(rest, |line, _| submit_re.is_match(&clean_line(line))) {
                    Some(i) => i,
                    None => return false,
                }
            } else {
                divider
            };
            let wrapped_rows = &rest[..divider.min(submit_idx)];
            if !wrapped_rows.iter().all(|line| line.starts_with(&indent)) {
                return false;
            }
            let mut all_rows = Vec::with_capacity(1 + wrapped_rows.len());
            all_rows.push(first_rest.to_string());
            for line in wrapped_rows {
                all_rows.push(line.get(indent.len()..).unwrap_or("").to_string());
            }
            editor_rows_match(&all_rows, text)
        }));
    }

    if let Some(w) = words {
        parsed.prompt.screen_words = Some(w);
    }

    Some(parsed)
}

// ---------------------------------------------------------------------------
// Claude submit / review
// ---------------------------------------------------------------------------

struct ClaudeReview {
    answers: Vec<InteractivePromptAnswer>,
    notes: Vec<String>,
}

fn claude_review_answers(panel: &[String], width: usize) -> Option<ClaudeReview> {
    static REVIEW_HEAD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BULLET_Q_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ARROW_A_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static INDENT_OR_BAR_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BULLET_LEAD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ARROW_LEAD_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let review_head_re = cached_regex(&REVIEW_HEAD_RE, r"(?i)^Review your answers$")?;
    let bullet_q_re = cached_regex(&BULLET_Q_RE, r"^●\s")?;
    let arrow_a_re = cached_regex(&ARROW_A_RE, r"^→\s")?;
    let indent_or_bar_re = cached_regex(&INDENT_OR_BAR_RE, r"^\s|^│")?;
    let bullet_lead_re = cached_regex(&BULLET_LEAD_RE, r"^●\s+")?;
    let arrow_lead_re = cached_regex(&ARROW_LEAD_RE, r"^→\s+")?;

    struct Item {
        question: Vec<String>,
        answer: Option<Vec<String>>,
    }

    let mut items: Vec<Item> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut lead: Vec<String> = Vec::new();

    for raw in panel {
        let line = clean_line(raw);
        if line.is_empty() || is_divider(&line) || review_head_re.is_match(&line) {
            continue;
        }
        if bullet_q_re.is_match(&line) {
            if items.is_empty() && !lead.is_empty() {
                items.push(Item {
                    question: Vec::new(),
                    answer: Some(std::mem::take(&mut lead)),
                });
            }
            items.push(Item {
                question: vec![raw.clone()],
                answer: None,
            });
        } else if arrow_a_re.is_match(&line) {
            if let Some(open) = items.last_mut()
                && open.answer.is_none()
            {
                open.answer = Some(vec![raw.clone()]);
            } else {
                let q = if items.is_empty() {
                    std::mem::take(&mut lead)
                } else {
                    Vec::new()
                };
                items.push(Item {
                    question: q,
                    answer: Some(vec![raw.clone()]),
                });
            }
        } else if !indent_or_bar_re.is_match(&strip_ansi(raw)) {
            notes.push(line);
        } else if let Some(open) = items.last_mut() {
            if let Some(ans) = &mut open.answer {
                ans.push(raw.clone());
            } else {
                open.question.push(raw.clone());
            }
        } else {
            lead.push(raw.clone());
        }
    }

    if items.is_empty() {
        return None;
    }

    let cut = |text: String, whole: bool| -> Option<String> {
        if text.is_empty() {
            None
        } else if whole {
            Some(text)
        } else {
            Some(format!("…{text}"))
        }
    };

    let answers = items
        .into_iter()
        .map(|item| {
            let q_whole = item
                .question
                .first()
                .is_some_and(|f| bullet_q_re.is_match(&clean_line(f)));
            let question = cut(
                join_wrapped(&item.question, width, Some(bullet_lead_re)),
                q_whole,
            );
            let answer = item.answer.and_then(|ans| {
                let a_whole = ans
                    .first()
                    .is_some_and(|f| arrow_a_re.is_match(&clean_line(f)));
                cut(join_wrapped(&ans, width, Some(arrow_lead_re)), a_whole)
            });
            InteractivePromptAnswer {
                question,
                answer,
                note: None,
            }
        })
        .collect();

    Some(ClaudeReview { answers, notes })
}

pub fn parse_claude_submit(screen: &str) -> Option<ParsedPrompt> {
    static READY_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SUBMIT_ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static REVIEW_HEAD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TABS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ARROW_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let ready_re = cached_regex(&READY_RE, r"(?i)^Ready to submit your answers\?$")?;
    let submit_row_re = cached_regex(&SUBMIT_ROW_RE, r"(?i)^(?:[›>❯]\s*)?1\.\s+Submit answers$")?;
    let review_head_re = cached_regex(&REVIEW_HEAD_RE, r"(?i)^Review your answers$")?;
    let tabs_re = cached_regex(&TABS_RE, CLAUDE_TABS_PATTERN)?;
    let arrow_re = cached_regex(&ARROW_RE, r"^→\s")?;

    let lines = plain_lines(screen, false);
    let ready_idx = find_last_index(&lines, |line, _| ready_re.is_match(&clean_line(line)));
    let asked = ready_idx.is_some();
    let question_index = match ready_idx {
        Some(idx) => idx,
        None => {
            let submit_idx =
                find_last_index(&lines, |line, _| submit_row_re.is_match(&clean_line(line)))?;
            find_last_index(&lines[..submit_idx], |line, _| {
                review_head_re.is_match(&clean_line(line))
            })?;
            submit_idx.checked_sub(1)?
        }
    };

    let tabs_index = find_last_index(&lines[..question_index], |line, _| {
        tabs_re.is_match(&clean_line(line))
    });
    let panel_start = tabs_index.map_or(0, |t| t + 1);
    let panel = &lines[panel_start..question_index];
    if panel.iter().any(|line| is_divider(line)) {
        return None;
    }

    let rows = parse_numbered_rows(&lines, question_index + 1, lines.len());
    if !sequential_rows(&rows) || rows.len() < 2 || rows.iter().filter(|r| r.selected).count() != 1
    {
        return None;
    }
    if (tabs_index.is_none() || !asked)
        && (!panel
            .iter()
            .any(|line| arrow_re.is_match(&clean_line(line)))
            || rows
                .iter()
                .map(|r| r.label.as_str())
                .collect::<Vec<_>>()
                .join("\n")
                != "Submit answers\nCancel")
    {
        return None;
    }

    let review = claude_review_answers(panel, screen_width(&lines));
    let body = match &review {
        Some(r) => r.notes.join("\n"),
        None => panel
            .iter()
            .map(|l| clean_line(l))
            .filter(|l| !l.is_empty() && !is_divider(l) && !review_head_re.is_match(l))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let answers = review.map(|r| r.answers);

    let bar = tabs_index.and_then(|ti| claude_tabs(&lines, ti + 1));
    let raw_lines = split_raw_lines(screen);
    let shown = bar.as_ref().and_then(|b| {
        let colored_line = tabs_index
            .and_then(|ti| raw_lines.get(ti))
            .copied()
            .unwrap_or("");
        claude_tab_steps(colored_line, b)
    });
    let nav = shown.filter(|s| bar.as_ref().is_some_and(|b| s.index == b.tabs.len()));

    let selected_index = rows.iter().position(|r| r.selected)? as isize;
    let menu_labels: Vec<String> = rows.iter().map(|r| r.label.clone()).collect();
    let options: Vec<PromptDraftOption> = rows
        .iter()
        .map(|r| PromptDraftOption::new(r.label.clone(), None))
        .collect();

    Some(finish_prompt(
        "claude",
        PromptDraft {
            kind: PromptKind::Menu,
            title: own("Review your answers").into(),
            question: if asked {
                clean_line(&lines[question_index]).into()
            } else {
                own("Submit your answers?").into()
            },
            body: if body.is_empty() {
                None
            } else {
                Some(body.into())
            },
            answers,
            hash_answers_before_options: true,
            options,
            multi_select: false,
            custom_option_index: None,
            steps: nav.as_ref().map(|n| n.steps.clone()),
            can_step_back: if nav.is_some() { Some(true) } else { None },
            ..Default::default()
        },
        PromptInternal {
            responder: "claude-submit".to_string(),
            menu_labels,
            selected_index,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            claude_tabs: nav.map(|n| TabIdentity {
                identity: n.identity,
                index: n.index,
            }),
            ..Default::default()
        },
        HashedOverrides {
            steps: Some(None),
            can_step_back: Some(None),
            ..Default::default()
        },
    ))
}

// ---------------------------------------------------------------------------
// Claude approval & plan
// ---------------------------------------------------------------------------

pub use crate::claude_approval::parse_claude_approval;

// ---------------------------------------------------------------------------
// Claude held message, goal, rewind, invisible chars
// ---------------------------------------------------------------------------

pub fn removed_invisible(sent: &str, shown: &str) -> usize {
    let Some(inv_re) = invisible_char_re() else {
        return 0;
    };
    let a: Vec<char> = sent
        .chars()
        .filter(|&c| c == '\u{FEFF}' || !c.is_whitespace())
        .collect();
    let b: Vec<char> = shown
        .chars()
        .filter(|&c| c == '\u{FEFF}' || !c.is_whitespace())
        .collect();
    let mut i = 0usize;
    let mut removed = 0usize;
    for ch in a {
        if i < b.len() && b[i] == ch {
            i += 1;
            continue;
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        if !inv_re.is_match(s) {
            return 0;
        }
        removed += 1;
    }
    if i == b.len() { removed } else { 0 }
}

pub fn parse_claude_held(screen: &str, sent: Option<&str>, working: bool) -> Option<ParsedPrompt> {
    static HELD_HINT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BOX_FIRST_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BOX_PREFIX_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static BOX_INDENT_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let held_hint_re = cached_regex(&HELD_HINT_RE, CLAUDE_HELD_HINT_PATTERN)?;
    let box_first_re = cached_regex(&BOX_FIRST_RE, r"^\s*❯")?;
    let box_prefix_re = cached_regex(&BOX_PREFIX_RE, r"^\s*❯\s?")?;
    let box_indent_re = cached_regex(&BOX_INDENT_RE, r"^ {0,2}")?;

    let lines = plain_lines(screen, false);
    let bottom = find_last_index(&lines, |line, _| is_divider(line))?;
    let footer: Vec<String> = lines[bottom + 1..]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty())
        .collect();
    if footer.len() > 8 || footer.iter().any(|l| l.starts_with('❯')) {
        return None;
    }
    let mut top = bottom as isize - 1;
    while top >= 0 && !is_divider(&lines[top as usize]) {
        top -= 1;
    }
    if top < 0 || bottom - (top as usize) > 40 {
        return None;
    }
    let top = top as usize;
    let box_lines: Vec<&str> = lines[top + 1..bottom]
        .iter()
        .map(|l| l.trim_end())
        .collect();
    if !box_lines.first().is_some_and(|l| box_first_re.is_match(l)) {
        return None;
    }
    let message = box_lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if index == 0 {
                box_prefix_re.replace(line, "").into_owned()
            } else {
                box_indent_re.replace(line, "").into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    if message.is_empty() {
        return None;
    }

    let mut above = top as isize - 1;
    while above >= 0 && clean_line(&lines[above as usize]).is_empty() {
        above -= 1;
    }
    let above_line = if above >= 0 {
        Some(clean_line(&lines[above as usize]))
    } else {
        None
    };
    let removed = match above_line.as_deref().and_then(|l| held_hint_re.captures(l)) {
        Some(caps) => caps
            .get(1)
            .and_then(|m| m.as_str().parse::<usize>().ok())
            .unwrap_or(0),
        None => sent.map_or(0, |s| removed_invisible(s, &message)),
    };
    if removed == 0 {
        return None;
    }

    let title: CardWords = if removed == 1 {
        own("Claude Code removed 1 invisible character").into()
    } else {
        own_vars(
            "Claude Code removed {count} invisible characters",
            vec![("count", CardTextVar::Num(removed as i64))],
        )
        .into()
    };

    let mut choices: Vec<(CardWords, Vec<AnswerStep>)> =
        vec![(own("Send").into(), key_steps_str(&[key::ENTER]))];
    if !working {
        choices.push((own("Discard").into(), key_steps_str(&["ctrl+c"])));
    }
    let menu_labels: Vec<String> = choices.iter().map(|(l, _)| english_of(l)).collect();
    let options: Vec<PromptDraftOption> = choices
        .iter()
        .map(|(l, _)| PromptDraftOption::new(l.clone(), None))
        .collect();
    let option_steps: Vec<Vec<AnswerStep>> = choices.into_iter().map(|(_, s)| s).collect();

    Some(finish_prompt(
        "claude",
        PromptDraft {
            kind: PromptKind::Approval,
            title,
            question: own("The message waits in its input. Send it as it is now?").into(),
            body: Some(message.into()),
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "claude-held".to_string(),
            menu_labels,
            selected_index: -1,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            option_steps: Some(option_steps),
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

fn goal_card(title: CardWords, question: CardWords, status: Option<String>) -> ParsedPrompt {
    finish_prompt(
        "claude",
        PromptDraft {
            kind: PromptKind::Menu,
            title,
            question,
            body: status.map(Into::into),
            options: vec![PromptDraftOption::new(own("Close"), None)],
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "claude-goal".to_string(),
            menu_labels: vec!["Close".to_string()],
            selected_index: -1,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            option_steps: Some(vec![key_steps_str(&[key::ESCAPE])]),
            ..Default::default()
        },
        HashedOverrides {
            body: Some(Some(None)),
            ..Default::default()
        },
    )
}

pub fn parse_claude_goal(screen: &str) -> Option<ParsedPrompt> {
    static STATUS_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static GOAL_START_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static GOAL_LEAD_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let status_re = cached_regex(&STATUS_RE, CLAUDE_GOAL_STATUS_PATTERN)?;
    let goal_start_re = cached_regex(&GOAL_START_RE, r"^Goal:\s*\S")?;
    let goal_lead_re = cached_regex(&GOAL_LEAD_RE, r"^Goal:\s*")?;

    let lines = plain_lines(screen, false);
    let rule = find_last_index(&lines, |line, _| clean_line(line).starts_with('▔'))?;
    let mut blocks: Vec<Vec<String>> = vec![Vec::new()];
    for line in lines[rule + 1..].iter().map(|l| clean_line(l)) {
        if line.is_empty() {
            if blocks.last().is_some_and(|b| !b.is_empty()) {
                blocks.push(Vec::new());
            }
        } else if let Some(b) = blocks.last_mut() {
            b.push(line);
        }
    }
    if blocks.last().is_some_and(Vec::is_empty) {
        blocks.pop();
    }
    if blocks.len() != 3 {
        return None;
    }
    let head = &blocks[0];
    let middle = &blocks[1];
    let hint = &blocks[2];
    let hinted = normalize_text(&hint.join(" "));

    if head.len() == 1 && head[0] == "Goal" {
        if normalize_text(&middle.join(" ")) != "No goal set /goal <condition> to set one"
            || hinted != "Esc to dismiss"
        {
            return None;
        }
        return Some(goal_card(
            own("Goal").into(),
            own("No goal set").into(),
            None,
        ));
    }
    if head.len() == 2
        && head[0] == "◎ Goal active"
        && status_re.is_match(&head[1])
        && middle.first().is_some_and(|m| goal_start_re.is_match(m))
        && hinted == "/goal clear to stop early · Esc to dismiss"
    {
        let q = join_wrapped(middle, screen_width(&lines), Some(goal_lead_re));
        return Some(goal_card(
            own("Goal active").into(),
            q.into(),
            Some(head[1].clone()),
        ));
    }
    None
}

pub fn claude_rewind_panel_below(screen: &str) -> Option<String> {
    let lines = plain_lines(screen, true);
    let rule = find_last_index(&lines, |line, _| {
        let c = clean_line(line);
        c.starts_with('▔')
            || c.ends_with('▔')
            || (c.chars().count() >= 8 && c.chars().all(|ch| ch == '─'))
    })?;
    let below = &lines[rule + 1..];
    let mut blocks: Vec<Vec<&str>> = vec![Vec::new()];
    for line in below {
        if line.trim().is_empty() {
            if blocks.last().is_some_and(|b| !b.is_empty()) {
                blocks.push(Vec::new());
            }
        } else if let Some(b) = blocks.last_mut() {
            b.push(line.as_str());
        }
    }
    if blocks.last().is_some_and(Vec::is_empty) {
        blocks.pop();
    }
    let is_old_rule = clean_line(&lines[rule]).starts_with('▔') || clean_line(&lines[rule]).ends_with('▔');
    if blocks.len() >= 3
        && blocks[0].len() == 1
        && clean_line(blocks[0][0]) == "Rewind"
        && (is_old_rule || below.iter().any(|l| l.to_ascii_lowercase().contains("esc to cancel")))
    {
        Some(below.join("\n"))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Claude confirm, model, effort, tasks
// ---------------------------------------------------------------------------

pub fn parse_claude_confirm(screen: &str) -> Option<ParsedPrompt> {
    static ASKED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let hint_re = claude_confirm_hint_re()?;
    let sel_re = selected_re()?;
    let num_re = numbered_option_re()?;
    let asked_re = cached_regex(&ASKED_RE, r"(?:^|[.:!]\s+)([^.:!?]*\?)")?;

    let lines = plain_lines(screen, false);
    let hint_index = find_last_index(&lines, |_, index| {
        hint_re.is_match(&wrapped(&lines, index, 3))
    })?;
    let mut end = hint_index as isize - 1;
    while end >= 0 && clean_line(&lines[end as usize]).is_empty() {
        end -= 1;
    }
    if end < 0 {
        return None;
    }
    let end = end as usize;
    let mut start = end;
    while start > 0 && !clean_line(&lines[start - 1]).is_empty() && !is_divider(&lines[start - 1]) {
        start -= 1;
    }

    let width = lines
        .iter()
        .enumerate()
        .filter(|&(index, _)| index < start || index > end)
        .map(|(_, line)| line.trim_end().chars().count())
        .max()
        .unwrap_or(0);

    let mut unsure = false;
    let mut rows: Vec<(String, bool, usize)> = Vec::new();
    for index in start..=end {
        let line = clean_line(&lines[index]);
        let selected = sel_re.is_match(&line);
        if let Some(prev) = rows.last_mut()
            && !selected
        {
            let above_len = lines[index - 1].trim_end().chars().count();
            let first_word_len = line
                .split_whitespace()
                .next()
                .map_or(0, |w| w.chars().count());
            if above_len + 1 + first_word_len > width {
                if above_len > width {
                    unsure = true;
                }
                prev.0 = normalize_text(&format!("{} {line}", prev.0));
                continue;
            }
        }
        let label = sel_re.replace(&line, "").trim().to_string();
        rows.push((label, selected, index));
    }
    if unsure {
        return None;
    }
    if rows.len() < 2
        || rows.len() > 9
        || rows.iter().filter(|r| r.1).count() != 1
        || rows.iter().any(|r| r.0.is_empty() || num_re.is_match(&r.0))
    {
        return None;
    }

    let mut top = start as isize - 1;
    while top >= 0 && !is_divider(&lines[top as usize]) && (start as isize - top) <= 30 {
        top -= 1;
    }
    let panel_start = (top + 1) as usize;
    let panel: Vec<String> = lines[panel_start..start]
        .iter()
        .map(|l| clean_line(l))
        .filter(|l| !l.is_empty())
        .collect();
    let title: CardWords = match panel.first() {
        Some(first) => first.strip_suffix(':').unwrap_or(first).to_string().into(),
        None => own("Choose an option").into(),
    };
    let prose = normalize_text(&panel.get(1..).unwrap_or(&[]).join(" "));
    let asked = asked_re
        .captures(&prose)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());
    let body = panel.get(1..).unwrap_or(&[]).join("\n");
    let selected_index = rows.iter().position(|r| r.1)? as isize;
    let menu_labels: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let options: Vec<PromptDraftOption> = rows
        .iter()
        .map(|r| PromptDraftOption::new(r.0.clone(), None))
        .collect();

    Some(finish_prompt(
        "claude",
        PromptDraft {
            kind: PromptKind::Menu,
            title: title.clone(),
            question: match asked {
                Some(q) => q.into(),
                None => title,
            },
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
            responder: "claude-confirm".to_string(),
            menu_labels,
            selected_index,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

pub fn claude_model_list_waits_with(screen: &str, hint: &Regex) -> bool {
    let visible: Vec<String> = plain_lines(screen, false)
        .into_iter()
        .map(|l| clean_line(&l))
        .filter(|l| !l.is_empty() && !is_divider(l))
        .collect();
    let ends = |lines: &[String], end: usize| -> bool {
        let min_from = end.saturating_sub(CLAUDE_HINT_LINES);
        for from in (min_from..end).rev() {
            if hint.is_match(&compact_lines(&lines[from..end])) {
                return hint_at(lines, from, hint, end)
                    && !hint.is_match(&compact_lines(&lines[from..end - 1]));
            }
        }
        false
    };
    let shown = without_claude_tasks_with(visible, ends);
    ends(&shown, shown.len())
}

pub fn claude_model_list_waits(screen: &str) -> bool {
    claude_model_guard_re().is_some_and(|re| claude_model_list_waits_with(screen, re))
}

pub fn claude_effort_list_waits(screen: &str) -> bool {
    claude_effort_guard_re().is_some_and(|re| claude_model_list_waits_with(screen, re))
}

pub fn parse_claude_model(screen: &str) -> Option<ParsedPrompt> {
    static ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static MORE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TICK_STRIP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TICK_CHECK_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static REC_STRIP_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let guard_re = claude_model_guard_re()?;
    let row_re = cached_regex(&ROW_RE, CLAUDE_MODEL_ROW_PATTERN)?;
    let more_re = cached_regex(&MORE_RE, CLAUDE_MODEL_MORE_PATTERN)?;
    let tick_strip_re = cached_regex(&TICK_STRIP_RE, r"\s*[✔✓]$")?;
    let tick_check_re = cached_regex(&TICK_CHECK_RE, r"\s[✔✓]$")?;
    let rec_strip_re = cached_regex(&REC_STRIP_RE, r"(?i)\s*\(recommended\)$")?;

    let lines = plain_lines(screen, true);
    let hint_index = find_last_index(&lines, |_, index| {
        hint_at(&lines, index, guard_re, index + CLAUDE_HINT_LINES)
    })?;
    let res = list_rows(&lines, hint_index, row_re, Some(more_re));
    let after_last = (res.last + 1).max(0) as usize;
    let under = lines[after_last..hint_index]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .count();
    let selected_index = res.rows.iter().position(|r| r.cursor)?;
    if res.unread
        || under > CLAUDE_MODEL_UNDER_LINES
        || res.rows.len() < 2
        || res.rows.iter().filter(|r| r.cursor).count() != 1
    {
        return None;
    }
    let names = list_names(&res.rows)?;
    let options: Vec<(String, Option<String>)> = names
        .iter()
        .map(|n| {
            (
                tick_strip_re.replace(&n.name, "").into_owned(),
                n.said.clone(),
            )
        })
        .collect();
    let hidden = res.rows[0].number.saturating_sub(1) + res.below;
    let current = names.iter().position(|n| tick_check_re.is_match(&n.name));
    let asked = match current {
        Some(c) => own_vars(
            "Select model for this session (currently {model})",
            vec![(
                "model",
                CardTextVar::Str(rec_strip_re.replace(&options[c].0, "").into_owned()),
            )],
        ),
        None => own("Select model for this session"),
    };
    let question = if hidden == 0 {
        asked
    } else if hidden == 1 {
        own_vars(
            "{question}. 1 more model is listed in the terminal.",
            vec![("question", CardTextVar::Text(asked))],
        )
    } else {
        own_vars(
            "{question}. {count} more models are listed in the terminal.",
            vec![
                ("question", CardTextVar::Text(asked)),
                ("count", CardTextVar::Num(hidden as i64)),
            ],
        )
    };

    let menu_labels: Vec<String> = res
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            format!(
                "{}. {}  {}",
                row.number,
                options[index].0,
                options[index].1.as_deref().unwrap_or("")
            )
        })
        .collect();
    let option_steps: Vec<Vec<AnswerStep>> = (0..res.rows.len())
        .map(|index| {
            let mut steps = key_steps(&navigation_keys(index as isize - selected_index as isize));
            steps.push(AnswerStep::text("s"));
            steps
        })
        .collect();

    Some(finish_prompt(
        "claude",
        PromptDraft {
            kind: PromptKind::Question,
            title: "".into(),
            question: question.into(),
            body: None,
            options: options
                .into_iter()
                .map(|(label, desc)| PromptDraftOption::new(label, desc.map(Into::into)))
                .collect(),
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "claude-model".to_string(),
            menu_labels,
            selected_index: selected_index as isize,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            option_steps: Some(option_steps),
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

fn claude_effort_levels_only(line: &str) -> bool {
    static KEY_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LEVEL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(key_re) = cached_regex(&KEY_RE, CLAUDE_ULTRACODE_KEY_PATTERN) else {
        return false;
    };
    let Some(level_re) = cached_regex(&LEVEL_RE, CLAUDE_EFFORT_LEVEL_PATTERN) else {
        return false;
    };
    let names = key_re.replace(line, "");
    level_re.is_match(&names) && level_re.replace_all(&names, "").trim().is_empty()
}

struct UltracodeSwitch {
    on: bool,
    key: Option<String>,
}

/// Returns `Err(())` for invalid/ambiguous state (TS `undefined`), `Ok(None)` for no switch, `Ok(Some(_))` for valid switch.
fn claude_ultracode_switch(
    lines: &[String],
    labels_index: usize,
    hint_index: usize,
) -> Result<Option<UltracodeSwitch>, ()> {
    static STATE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static KEY_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let state_re = cached_regex(&STATE_RE, CLAUDE_ULTRACODE_STATE_PATTERN).ok_or(())?;
    let key_re = cached_regex(&KEY_RE, CLAUDE_ULTRACODE_KEY_PATTERN).ok_or(())?;

    let beside_state = state_re.captures(&lines[labels_index - 1]);
    let beside_key = key_re.captures(&lines[labels_index]);
    let mut under: Vec<UltracodeSwitch> = Vec::new();
    for index in labels_index..hint_index {
        let state = state_re.captures(lines[index].trim());
        let key_cap = key_re.captures(lines[index + 1].trim());
        if let Some(st) = state {
            under.push(UltracodeSwitch {
                on: st.get(1).is_some_and(|m| m.as_str() == "on"),
                key: key_cap
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().to_string()),
            });
        } else if key_cap.is_some() {
            return Err(());
        }
    }
    if (beside_key.is_some() && beside_state.is_none())
        || under.len() > 1
        || (beside_state.is_some() && !under.is_empty())
    {
        return Err(());
    }
    if let Some(st) = beside_state {
        return Ok(Some(UltracodeSwitch {
            on: st.get(1).is_some_and(|m| m.as_str() == "on"),
            key: beside_key
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string()),
        }));
    }
    Ok(under.into_iter().next())
}

pub fn parse_claude_effort(screen: &str) -> Option<ParsedPrompt> {
    static TRACK_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SCALE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ULTRA_LINE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static KEY_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LEVEL_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let hint_re = claude_effort_hint_re()?;
    let track_re = cached_regex(&TRACK_RE, r"^\s*─*▲")?;
    let scale_re = cached_regex(&SCALE_RE, r"^\s*[─▲]+")?;
    let ultra_line_re = cached_regex(&ULTRA_LINE_RE, CLAUDE_ULTRACODE_LINE_PATTERN)?;
    let key_re = cached_regex(&KEY_RE, CLAUDE_ULTRACODE_KEY_PATTERN)?;
    let level_re = cached_regex(&LEVEL_RE, CLAUDE_EFFORT_LEVEL_PATTERN)?;

    let lines = plain_lines(screen, true);
    let hint_index = find_last_index(&lines, |_, index| {
        hint_re.is_match(&wrapped(&lines, index, 3))
    })?;

    let mut labels_index: Option<usize> = None;
    let mut index = hint_index as isize - 1;
    while index > 0 && (hint_index as isize - index) <= (CLAUDE_EFFORT_UNDER_LINES as isize + 1) {
        let idx = index as usize;
        if claude_effort_levels_only(&lines[idx])
            && track_re.is_match(&lines[idx - 1])
            && !claude_effort_levels_only(&lines[idx + 1])
        {
            labels_index = Some(idx);
            break;
        }
        index -= 1;
    }
    let labels_index = labels_index?;
    let labels = &lines[labels_index];
    let track = &lines[labels_index - 1];
    let scale = scale_re.find(track).map_or("", |m| m.as_str());
    let title_start = labels_index.saturating_sub(4);
    let title_end = labels_index.saturating_sub(1);
    let titled = lines[title_start..title_end]
        .iter()
        .any(|line| line.trim() == "Effort");
    if !titled || scale.split('▲').count() != 2 {
        return None;
    }

    let ultracode = claude_ultracode_switch(&lines, labels_index, hint_index).ok()?;
    let under = lines[labels_index + 1].trim();
    let said = ultra_line_re.is_match(under);
    let agrees = match &ultracode {
        None => !said,
        Some(u) if u.on => said,
        Some(_) => under.is_empty(),
    };
    if !agrees {
        return None;
    }

    let arrow = utf16_index_of(track, '▲')? as f64;
    let stripped_labels = key_re.replace(labels, "");
    let levels: Vec<(String, f64)> = level_re
        .find_iter(&stripped_labels)
        .map(|m| {
            let start_u16 = byte_to_utf16_index(&stripped_labels, m.start()) as f64;
            let len_u16 = m.as_str().encode_utf16().count() as f64;
            (m.as_str().to_string(), start_u16 + len_u16 / 2.0)
        })
        .collect();
    let unique_count: HashSet<&str> = levels.iter().map(|(n, _)| n.as_str()).collect();
    if levels.len() < 2 || unique_count.len() != levels.len() {
        return None;
    }

    let mut selected_index = 0usize;
    let mut best_dist = (levels[0].1 - arrow).abs();
    for (idx, (_, mid)) in levels.iter().enumerate().skip(1) {
        let d = (mid - arrow).abs();
        if d < best_dist {
            best_dist = d;
            selected_index = idx;
        }
    }
    if best_dist > CLAUDE_EFFORT_ALIGN {
        return None;
    }

    let names: Vec<String> = levels.into_iter().map(|(n, _)| n).collect();
    let toggle = ultracode.as_ref().is_some_and(|u| {
        u.key
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case("tab"))
    });

    let mut options: Vec<PromptDraftOption> = names
        .iter()
        .map(|label| PromptDraftOption::new(label.clone(), None))
        .collect();
    if toggle && let Some(u) = &ultracode {
        options.push(PromptDraftOption::new(
            own(if u.on {
                "Turn Ultracode off"
            } else {
                "Turn Ultracode on"
            }),
            Some(own("Keeps the effort level, for this session only").into()),
        ));
    }

    let mut option_steps: Vec<Vec<AnswerStep>> = (0..names.len())
        .map(|idx| {
            let mut steps = key_steps(&slider_keys(idx as isize - selected_index as isize));
            steps.push(AnswerStep::text("s"));
            steps
        })
        .collect();
    if toggle {
        option_steps.push(vec![
            AnswerStep::keys(vec![key::TAB.to_string()]),
            AnswerStep::text("s"),
        ]);
    }

    Some(finish_prompt(
        "claude",
        PromptDraft {
            kind: PromptKind::Question,
            title: "".into(),
            question: own("Set effort for this session").into(),
            body: None,
            options,
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "claude-effort".to_string(),
            menu_labels: names,
            selected_index: selected_index as isize,
            checked_option_indices: Vec::new(),
            custom_menu_index: None,
            reject_with_escape_index: None,
            option_steps: Some(option_steps),
            claude_ultracode: Some(ultracode.map(|u| u.on)),
            ..Default::default()
        },
        HashedOverrides::default(),
    ))
}

pub fn without_claude_tasks_with(
    shown: Vec<String>,
    hint_ends: impl Fn(&[String], usize) -> bool,
) -> Vec<String> {
    static HEAD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static MORE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LABELED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LEAD_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let Some(head_re) = cached_regex(&HEAD_RE, CLAUDE_TASKS_HEAD_PATTERN) else {
        return shown;
    };
    let Some(row_re) = cached_regex(&ROW_RE, CLAUDE_TASK_ROW_PATTERN) else {
        return shown;
    };
    let Some(more_re) = cached_regex(&MORE_RE, CLAUDE_TASKS_MORE_PATTERN) else {
        return shown;
    };
    let Some(labeled_re) = cached_regex(&LABELED_RE, LABELED_RULE_PATTERN) else {
        return shown;
    };
    let Some(lead_re) = cached_regex(&LEAD_RE, r"^[❯>›●⏺]") else {
        return shown;
    };

    let mut end = shown.len();
    if let Some(head) = find_last_index(&shown, |line, _| head_re.is_match(line))
        && let Some(total) = head_re
            .captures(&shown[head])
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<usize>().ok())
    {
        let mut rows = 0usize;
        let mut in_progress = false;
        let mut list = true;
        for (index, line) in shown.iter().enumerate().skip(head + 1) {
            if !list {
                break;
            }
            if row_re.is_match(line) {
                rows += 1;
                in_progress = line.starts_with('◼');
            } else if more_re.is_match(line) {
                list = index == shown.len() - 1;
            } else if in_progress && line.ends_with('…') && !lead_re.is_match(line) {
                in_progress = false;
            } else {
                list = false;
            }
        }
        if list && rows > 0 && rows <= total {
            end = head;
        }
    }

    if end > 0 && labeled_re.is_match(&shown[end - 1]) {
        end -= 1;
    }
    if end < shown.len() && hint_ends(&shown, end) {
        shown[..end].to_vec()
    } else {
        shown
    }
}

pub fn without_claude_tasks(shown: Vec<String>) -> Vec<String> {
    static TAIL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    without_claude_tasks_with(shown, |lines, end| {
        let Some(tail_re) = cached_regex(&TAIL_RE, CLAUDE_HINT_TAIL_PATTERN) else {
            return false;
        };
        end > 0 && tail_re.is_match(&lines[end - 1])
    })
}

pub fn readers() -> Vec<DialogReader> {
    vec![
        dialog_reader(
            "claude-goal",
            &["claude"],
            5,
            |screen, _| parse_claude_goal(screen),
            DialogReaderOptions {
                reread: Some(RereadMode::BeforeCommit),
                list: Some(ListMode::None),
                ..Default::default()
            },
        ),
        dialog_reader(
            "claude-question",
            &["claude"],
            10,
            |screen, _| parse_claude_question(screen),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "claude-submit",
            &["claude"],
            20,
            |screen, _| parse_claude_submit(screen),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "claude-approval",
            &["claude"],
            30,
            |screen, _| parse_claude_approval(screen),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "claude-plan",
            &["claude"],
            30,
            |screen, _| parse_claude_approval(screen),
            DialogReaderOptions::default(),
        ),
        dialog_reader(
            "claude-confirm",
            &["claude"],
            40,
            |screen, _| {
                parse_claude_model_switch(screen, without_claude_tasks)
                    .or_else(|| parse_claude_confirm(screen))
            },
            DialogReaderOptions {
                reread: Some(RereadMode::BeforeCommit),
                list: Some(ListMode::None),
                ..Default::default()
            },
        ),
        dialog_reader(
            "claude-model",
            &["claude"],
            50,
            |screen, _| parse_claude_model(screen),
            DialogReaderOptions {
                reread: Some(RereadMode::BeforeCommit),
                list: Some(ListMode::LetterWindow),
                interaction: Some(Arc::new(|parsed| {
                    picker_plan(
                        parsed.clone(),
                        parse_claude_model,
                        parsed.option_steps.clone().unwrap_or_default(),
                        |shown, cursor, _| {
                            if cursor < 0 {
                                None
                            } else {
                                shown.menu_labels.get(cursor as usize).cloned()
                            }
                        },
                    )
                })),
                ..Default::default()
            },
        ),
        dialog_reader(
            "claude-effort",
            &["claude"],
            60,
            |screen, _| parse_claude_effort(screen),
            DialogReaderOptions {
                reread: Some(RereadMode::BeforeCommit),
                list: Some(ListMode::Slider),
                interaction: Some(Arc::new(|parsed| {
                    picker_plan(
                        parsed.clone(),
                        parse_claude_effort,
                        parsed.option_steps.clone().unwrap_or_default(),
                        |shown, cursor, toggles| {
                            let label = if cursor < 0 {
                                "undefined"
                            } else {
                                shown
                                    .menu_labels
                                    .get(cursor as usize)
                                    .map_or("undefined", String::as_str)
                            };
                            let drawn = shown.claude_ultracode.flatten();
                            let state = match drawn {
                                None => "no switch",
                                Some(d) => {
                                    if d != (toggles % 2 == 1) {
                                        "on"
                                    } else {
                                        "off"
                                    }
                                }
                            };
                            Some(format!("{label} {state}"))
                        },
                    )
                })),
                ..Default::default()
            },
        ),
        dialog_reader(
            "claude-held",
            &["claude"],
            70,
            |screen, ctx| parse_claude_held(screen, ctx.sent.as_deref(), ctx.working),
            DialogReaderOptions::default(),
        ),
    ]
}

#[cfg(test)]
mod i647_tests {
    use super::parse_claude_approval;
    use crate::claude_approval::is_scroll_hint_line;

    fn i647_fixture(name: &str) -> String {
        std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/i647")
                .join(name),
        )
        .expect("read i647 fixture")
    }

    fn option_labels(prompt: &crate::shared::ParsedPrompt) -> Vec<String> {
        prompt
            .prompt
            .options
            .iter()
            .map(|o| o.label.clone())
            .collect()
    }

    #[test]
    fn i647_raw_screen_ignores_internal_rule_and_strips_scroll_hint() {
        let parsed = parse_claude_approval(&i647_fixture("raw-screen.txt")).expect("parsed");
        assert_eq!(parsed.prompt.title, "Command approval");
        let body = parsed.prompt.body.as_deref().unwrap_or("");
        assert!(body.contains("s209-part1-line-25-$i"));
        assert!(body.contains("S209_LONG_CMD_DONE"));
        assert_eq!(option_labels(&parsed), vec!["Yes", "No"]);
    }

    #[test]
    fn i647_other_real_fixtures_parse_as_command_approval() {
        for (name, first_marker) in [
            ("small-raw-screen.txt", "s209-part2-line-02-$k"),
            ("no-rule-raw-screen.txt", "s209-part1-line-22-$i"),
            ("no-rule-small-raw-screen.txt", "s209-part2-line-02-$k"),
        ] {
            let parsed = parse_claude_approval(&i647_fixture(name)).expect(name);
            assert_eq!(parsed.prompt.title, "Command approval", "{name}");
            let body = parsed.prompt.body.as_deref().unwrap_or("");
            assert!(body.contains(first_marker), "{name}");
            assert!(body.contains("S209_LONG_CMD_DONE"), "{name}");
            assert_eq!(option_labels(&parsed), vec!["Yes", "No"], "{name}");
        }
    }

    #[test]
    fn i647_scroll_hint_strip_preserves_command_text() {
        assert!(is_scroll_hint_line("↑ 32 more lines"));
        assert!(is_scroll_hint_line("  ↓ 12 more lines  "));
        assert!(is_scroll_hint_line("↑ 1 more line"));
        assert!(!is_scroll_hint_line(r#" │   echo "↑ 32 more lines""#));

        let screen = i647_fixture("raw-screen.txt")
            .replace(
                r#" │   echo "s209-part1-line-26-$i""#,
                r#" │   echo "↑ 32 more lines""#,
            )
            .replace(" ↑ 32 more lines", " ↑ 32 more lines
 ↓ 12 more lines");
        let parsed = parse_claude_approval(&screen).expect("parsed");
        let body = parsed.prompt.body.as_deref().unwrap_or("");
        assert!(body.contains(r#"echo "↑ 32 more lines""#));
        assert_eq!(option_labels(&parsed), vec!["Yes", "No"]);
    }

    #[test]
    fn i647_erratum1_earlier_visible_line_changes_prompt_id() {
        let base = i647_fixture("raw-screen.txt");
        let modified = base.replace(
            r#"echo "s209-part1-line-25-$i""#,
            r#"rm -rf /tmp/changed"#,
        );
        let p1 = parse_claude_approval(&base).expect("base");
        let p2 = parse_claude_approval(&modified).expect("modified");
        assert_ne!(p1.prompt.id, p2.prompt.id);
    }

    #[test]
    fn i647_erratum2_chat_prose_with_numbered_options_returns_none() {
        let prose = [
            "Here are two options we discussed:",
            "Do you want to proceed?",
            "❯ 1. Yes",
            "  2. No",
        ]
        .join("\n");
        assert!(parse_claude_approval(&prose).is_none());
    }

    #[test]
    fn i647_r2_2a_idle_chat_prose_with_esc_hint_returns_none() {
        let screen = [
            "Here is the example prompt:",
            "Do you want to proceed?",
            "> 1. Yes",
            "  2. No",
            "esc to cancel",
            "────────────────────────────────────────",
            "❯ ",
            "────────────────────────────────────────",
            "  ⏵⏵ accept edits on (shift+tab to cycle)",
        ]
        .join("\n");
        assert!(parse_claude_approval(&screen).is_none());
    }

    #[test]
    fn i647_r2_2b_streaming_log_tail_with_esc_hint_returns_none() {
        let screen = [
            "```text",
            "Do you want to proceed?",
            "❯ 1. Yes",
            "  2. No",
            "esc to cancel",
        ]
        .join("\n");
        assert!(parse_claude_approval(&screen).is_none());
    }

    #[test]
    fn i647_r2_read_file_without_call_row_both_forms() {
        let form1 = [
            "  Reading /etc/hosts…",
            "────────────────────────────────────────",
            "Read file",
            "/etc/hosts",
            "Do you want to read this file?",
            "❯ 1. Yes",
            "  2. Yes, allow reading from /etc/ during this session",
            "  3. No, and tell Claude what to do differently (esc)",
        ]
        .join("\n");
        let p1 = parse_claude_approval(&form1).expect("read file form 1");
        assert_eq!(p1.prompt.title, "Read file");
        let b1 = p1.prompt.body.as_deref().unwrap_or("");
        assert!(!b1.contains("Reading /etc/hosts"));

        let form2 = [
            "❯ Read /etc/hosts",
            "  Reading /etc/hosts…",
            "────────────────────────────────────────",
            "Read file",
            "/etc/hosts",
            "Do you want to read this file?",
            "❯ 1. Yes",
            "  2. No",
            "Esc to cancel · Tab to amend",
        ]
        .join("\n");
        let p2 = parse_claude_approval(&form2).expect("read file form 2");
        assert_eq!(p2.prompt.title, "Read file");
        let b2 = p2.prompt.body.as_deref().unwrap_or("");
        assert!(!b2.contains("Reading /etc/hosts"));
    }

    #[test]
    fn i647_r2_unboxed_body_scroll_hint_preserved_and_hashed() {
        let screen_a = [
            "────────────────────────────────────────",
            "Bash command",
            "echo hello",
            "Do you want to proceed?",
            "❯ 1. Yes",
            "  2. No",
            "esc to cancel",
        ]
        .join("\n");
        let screen_b = [
            "────────────────────────────────────────",
            "Bash command",
            "echo hello",
            "↑ 5 more lines",
            "Do you want to proceed?",
            "❯ 1. Yes",
            "  2. No",
            "esc to cancel",
        ]
        .join("\n");
        let p_a = parse_claude_approval(&screen_a).expect("screen_a");
        let p_b = parse_claude_approval(&screen_b).expect("screen_b");
        let body_b = p_b.prompt.body.as_deref().unwrap_or("");
        assert!(body_b.contains("↑ 5 more lines"), "body_b={body_b:?}");
        assert_ne!(p_a.prompt.id, p_b.prompt.id);
    }

    #[test]
    fn i647_r2_hidden_line_count_changes_prompt_id() {
        let s32 = i647_fixture("raw-screen.txt");
        let s33 = s32.replacen("↑ 32 more lines", "↑ 33 more lines", 1);
        assert_ne!(s32, s33);
        let p32 = parse_claude_approval(&s32).expect("p32");
        let p33 = parse_claude_approval(&s33).expect("p33");
        assert_eq!(option_labels(&p32), vec!["Yes", "No"]);
        assert_eq!(option_labels(&p33), vec!["Yes", "No"]);
        assert_ne!(p32.prompt.id, p33.prompt.id);
    }
}
