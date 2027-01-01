//! Terminal input-row recognition and ANSI screen parsing (`shared/input-row.ts`).
//!
//! Strictly scoped to the 12 retained dedicated engines + `gemini` exception:
//! `agy`, `claude`, `codex`, `copilot`, `devin`, `gemini`, `grok`, `kimi`, `muse`,
//! `omp`, `opencode`, `pi`, `zcode`.

use std::sync::OnceLock;

use js_blank::{is_js_blank, js_trim, js_trim_end};
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Recognized state of an agent's terminal input row (`InputRowState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputRowState {
    Ready,
    Covered,
    Draft,
    Gone,
    Unknown,
}

/// One cell of a parsed ANSI terminal row (`ScreenCell`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCell {
    pub ch: String,
    pub dim: bool,
    pub italic: bool,
    pub inverse: bool,
    pub fg_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
}

/// One row of a parsed ANSI terminal screen (`ScreenRow`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRow {
    pub text: String,
    pub cells: Vec<ScreenCell>,
}

/// Parsed ANSI screen snapshot (`ScreenSnapshot`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSnapshot {
    pub cols: usize,
    pub rows: Vec<ScreenRow>,
}

const BOX_MAX_ROWS: usize = 8;

/// pi-powerline-footer's upper working border pattern (`POWERLINE_WORKING_RULE`).
#[must_use]
pub fn powerline_working_rule_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ ── [^─]+ ─+(?: ↑ \d+ more ─+)?$").ok())
        .as_ref()
}

/// Returns `true` if `row` matches [`powerline_working_rule_re`].
#[must_use]
pub fn is_powerline_working_rule(row: &str) -> bool {
    powerline_working_rule_re().is_some_and(|re| re.is_match(row))
}

fn is_rule(text: &str) -> bool {
    text.chars().count() >= 10 && text.chars().all(|c| c == '─')
}

fn is_full_rule(text: &str) -> bool {
    let trimmed = js_trim(text);
    trimmed.chars().count() >= 10 && trimmed.chars().all(|c| c == '─')
}

fn is_powerline_rule(text: &str) -> bool {
    let mut chars = text.chars();
    if chars.next() != Some(' ') {
        return false;
    }
    let Some(second) = chars.next() else {
        return false;
    };
    if !matches!(second, '↑' | '↓' | '─') {
        return false;
    }
    let rest: Vec<char> = chars.collect();
    rest.len() >= 9 && rest.iter().all(|&c| c == '─')
}

fn is_blank_cell(cell: &ScreenCell) -> bool {
    is_js_blank(&cell.ch)
}

fn filled_rows(screen: &ScreenSnapshot) -> Vec<usize> {
    screen
        .rows
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| (!is_js_blank(&row.text)).then_some(idx))
        .collect()
}

fn cells_from(row: &ScreenRow, index: usize) -> &[ScreenCell] {
    if index >= row.cells.len() {
        &[]
    } else {
        &row.cells[index..]
    }
}

fn blank_or(cells: &[ScreenCell], pred: impl Fn(&ScreenCell) -> bool) -> bool {
    cells.iter().all(|cell| is_blank_cell(cell) || pred(cell))
}

fn claude_rule(text: &str) -> bool {
    let t = js_trim(text);
    if t.chars().count() >= 8 && t.chars().all(|c| c == '─' || c == '━') {
        return true;
    }
    static LABELED: OnceLock<Option<Regex>> = OnceLock::new();
    LABELED
        .get_or_init(|| Regex::new(r"^─{2,}\s.*─$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(t))
}

/// Claude Code input-row recognizer (`claudeInputRow`).
#[must_use]
pub fn claude_input_row(screen: &ScreenSnapshot) -> InputRowState {
    static IDE_PILL: OnceLock<Option<Regex>> = OnceLock::new();
    static TIP_ROW: OnceLock<Option<Regex>> = OnceLock::new();
    static PASTED: OnceLock<Option<Regex>> = OnceLock::new();

    let mut end = screen.rows.len();
    while end > 0 {
        end -= 1;
        if claude_rule(&screen.rows[end].text) {
            break;
        }
        if end == 0 {
            return InputRowState::Gone;
        }
    }
    if screen.rows.is_empty() || !claude_rule(&screen.rows[end].text) {
        return InputRowState::Gone;
    }
    let Some(start) = (0..end).rev().find(|&i| claude_rule(&screen.rows[i].text)) else {
        return InputRowState::Gone;
    };
    let box_rows = &screen.rows[start + 1..end];
    let Some(first) = box_rows.first() else {
        return InputRowState::Gone;
    };
    if !first.text.starts_with('❯') {
        return if first.text.starts_with('!') {
            InputRowState::Draft
        } else {
            InputRowState::Gone
        };
    }
    let after_prompt = first.text.strip_prefix('❯').unwrap_or("");
    let pill = IDE_PILL
        .get_or_init(|| Regex::new(r"^[ \u{00a0}]?\[⧉ [^\]\n]+\] ?").ok())
        .as_ref()
        .and_then(|re| re.find(after_prompt))
        .map_or("", |m| m.as_str());
    let mut words = String::from(&after_prompt[pill.len()..]);
    for row in &box_rows[1..] {
        words.push('\n');
        words.push_str(&row.text);
    }
    if is_js_blank(&words) {
        return InputRowState::Ready;
    }
    if PASTED
        .get_or_init(|| Regex::new(r"\[(?:Pasted text #\d+|Pasted Content |paste #\d+|Image #\d+|\.\.\.Truncated text #\d+)").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(&words))
    {
        return InputRowState::Draft;
    }
    let colorless = screen
        .rows
        .iter()
        .all(|r| r.cells.iter().all(|c| c.fg_default && !c.dim));
    if box_rows.len() == 1
        && colorless
        && TIP_ROW
            .get_or_init(|| Regex::new(r#"^Try "[^"]+"$"#).ok())
            .as_ref()
            .is_some_and(|re| re.is_match(js_trim(&words)))
    {
        return InputRowState::Ready;
    }
    let mut cursor = false;
    let mut grey = false;
    let mut first_seen = false;
    let skip = 1 + pill.chars().count();
    for (idx, row) in box_rows.iter().enumerate() {
        for cell in cells_from(row, if idx == 0 { skip } else { 0 }) {
            if is_blank_cell(cell) {
                continue;
            }
            if cell.dim {
                grey = true;
            } else if !first_seen && cell.inverse {
                cursor = true;
            } else {
                return InputRowState::Draft;
            }
            first_seen = true;
        }
    }
    if cursor && !grey {
        InputRowState::Draft
    } else {
        InputRowState::Ready
    }
}

/// Codex input-row recognizer (`codexInputRow`).
#[must_use]
pub fn codex_input_row(
    screen: &ScreenSnapshot,
    typed: Option<&mut Vec<ScreenCell>>,
) -> InputRowState {
    static CODEX_HINT: OnceLock<Option<Regex>> = OnceLock::new();
    static NUMBERED: OnceLock<Option<Regex>> = OnceLock::new();
    let rows = filled_rows(screen);
    let numbered = NUMBERED.get_or_init(|| Regex::new(r"^[›»] \d+\.").ok());
    let at = rows.iter().copied().rfind(|&index| {
        let text = &screen.rows[index].text;
        let starts_prompt =
            text.starts_with("› ") || text == "›" || text.starts_with("» ") || text == "»";
        starts_prompt && !numbered.as_ref().is_some_and(|re| re.is_match(text))
    });
    let Some(at) = at else {
        return InputRowState::Gone;
    };
    let row = &screen.rows[at];
    if row.cells.first().is_some_and(|c| c.inverse) {
        return InputRowState::Gone;
    }
    let below: Vec<&str> = rows
        .iter()
        .copied()
        .filter(|&idx| idx > at)
        .map(|idx| screen.rows[idx].text.as_str())
        .collect();
    let hint_re = CODEX_HINT.get_or_init(|| {
        Regex::new(
            r"\besc (back|cancel|close|exit|dismiss)\b|\bq close\b|\benter (select|submit|save|continue|open|resume)\b",
        )
        .ok()
    });
    if below.iter().any(|text| {
        let trimmed = js_trim(text);
        trimmed == "↑" || trimmed == "↓" || hint_re.as_ref().is_some_and(|re| re.is_match(text))
    }) {
        return InputRowState::Gone;
    }
    let after_mark = cells_from(row, 2);
    if !blank_or(after_mark, |c| c.dim) {
        if !below.is_empty()
            && !below.iter().take(4).any(|t| t.contains("? for"))
            && let Some(out) = typed
        {
            out.extend_from_slice(after_mark);
        }
        return InputRowState::Draft;
    }
    if below.iter().take(4).any(|t| t.contains("? for")) {
        InputRowState::Ready
    } else {
        InputRowState::Covered
    }
}

/// omp 18.8.7 framed input-row recognizer (`ompInputRow`).
#[must_use]
pub fn omp_input_row(screen: &ScreenSnapshot) -> InputRowState {
    static EMPTY_BOTTOM: OnceLock<Option<Regex>> = OnceLock::new();
    static BOX_BOTTOM: OnceLock<Option<Regex>> = OnceLock::new();
    let rows = filled_rows(screen);
    let text = |index: usize| screen.rows[index].text.as_str();
    let Some(bar) = rows.iter().copied().rfind(|&idx| {
        let t = text(idx);
        t.starts_with("╭──") && t.contains('π') && t.ends_with('╮')
    }) else {
        return InputRowState::Gone;
    };
    let after: Vec<usize> = rows.iter().copied().filter(|&idx| idx > bar).collect();
    let Some(&first_after) = after.first() else {
        return InputRowState::Gone;
    };
    if !text(first_after).starts_with("╰─") {
        return InputRowState::Gone;
    }
    if !EMPTY_BOTTOM
        .get_or_init(|| Regex::new(r"^╰─\s+─╯$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(text(first_after)))
    {
        return InputRowState::Draft;
    }
    if after.len() > 1 {
        return InputRowState::Covered;
    }
    if let Some(above) = rows.iter().copied().rfind(|&idx| idx < bar)
        && BOX_BOTTOM
            .get_or_init(|| Regex::new(r"^╰─+╯$").ok())
            .as_ref()
            .is_some_and(|re| re.is_match(text(above)))
    {
        let mut idx = above;
        while idx > 0 {
            idx -= 1;
            if text(idx).starts_with('╭') {
                break;
            }
            if text(idx).contains('⎋') {
                return InputRowState::Covered;
            }
        }
    }
    InputRowState::Ready
}

/// omp 18.14 unframed draft recognizer (`ompDraftInputRow`).
fn omp_draft_input_row(
    screen: &ScreenSnapshot,
    typed: Option<&mut Vec<ScreenCell>>,
) -> InputRowState {
    static BAR: OnceLock<Option<Regex>> = OnceLock::new();
    let bar_re = BAR.get_or_init(|| Regex::new(r"^ ?π > .*▶").ok());
    let bar = filled_rows(screen).into_iter().rfind(|&idx| {
        bar_re
            .as_ref()
            .is_some_and(|re| re.is_match(&screen.rows[idx].text))
    });
    let Some(bar) = bar else {
        return omp_input_row(screen);
    };
    if !screen
        .rows
        .get(bar + 1)
        .is_some_and(|r| r.text.starts_with("╰─"))
    {
        return omp_input_row(screen);
    }
    let mut end = (bar + 2).min(screen.rows.len());
    let limit = (bar + 2 + BOX_MAX_ROWS).min(screen.rows.len());
    for idx in (bar + 2)..limit {
        let t = &screen.rows[idx].text;
        if is_js_blank(t) {
            continue;
        }
        if !t.starts_with("   ") {
            break;
        }
        end = idx + 1;
    }
    let cells: Vec<ScreenCell> = screen.rows[bar + 1..end]
        .iter()
        .flat_map(|row| cells_from(row, 3).iter().cloned())
        .collect();
    if cells.iter().all(is_blank_cell) {
        return if screen.rows[end..].iter().any(|r| !is_js_blank(&r.text)) {
            InputRowState::Covered
        } else {
            InputRowState::Ready
        };
    }
    if let Some(out) = typed {
        out.extend(cells);
    }
    InputRowState::Draft
}

/// pi input-row recognizer (`piInputRow`).
#[must_use]
pub fn pi_input_row(
    screen: &ScreenSnapshot,
    mut typed: Option<&mut Vec<ScreenCell>>,
) -> InputRowState {
    let stock = pi_stock_input_row(screen, typed.as_deref_mut());
    if stock == InputRowState::Gone {
        pi_powerline_input_row(screen, typed)
    } else {
        stock
    }
}

fn pi_stock_input_row(
    screen: &ScreenSnapshot,
    typed: Option<&mut Vec<ScreenCell>>,
) -> InputRowState {
    static ARROW_PREFIX: OnceLock<Option<Regex>> = OnceLock::new();
    static PROMPT_PREFIX: OnceLock<Option<Regex>> = OnceLock::new();
    let arrow_re = ARROW_PREFIX.get_or_init(|| Regex::new(r"^\s*→ ").ok());
    let prompt_re = PROMPT_PREFIX.get_or_init(|| Regex::new(r"^\s*>(?: |$)").ok());

    let rows = filled_rows(screen);
    let text = |index: usize| screen.rows[index].text.as_str();
    let rules: Vec<usize> = rows
        .iter()
        .copied()
        .filter(|&idx| is_rule(text(idx)))
        .collect();
    let Some(&lower) = rules.last() else {
        return InputRowState::Gone;
    };
    let footer: Vec<usize> = rows.iter().copied().filter(|&idx| idx > lower).collect();
    if footer.is_empty() || footer.len() > 4 {
        return InputRowState::Gone;
    }
    if footer
        .iter()
        .any(|&idx| arrow_re.as_ref().is_some_and(|re| re.is_match(text(idx))))
    {
        return InputRowState::Draft;
    }
    if footer.len() > 3 {
        return InputRowState::Gone;
    }
    let Some(upper) = rules.iter().copied().rfind(|&idx| idx < lower) else {
        return InputRowState::Gone;
    };
    let inner_indices: Vec<usize> = (upper + 1..lower).collect();
    if inner_indices.len() == 1 && is_js_blank(text(inner_indices[0])) {
        return InputRowState::Ready;
    }
    let has_colored_cursor = inner_indices.iter().any(|&idx| {
        let Some(m) = arrow_re.as_ref().and_then(|re| re.find(text(idx))) else {
            return false;
        };
        let char_pos = m.as_str().chars().position(|c| c == '→');
        char_pos.is_some_and(|pos| {
            screen.rows[idx]
                .cells
                .get(pos)
                .is_some_and(|c| !c.fg_default)
        })
    });
    let dialog = has_colored_cursor
        && inner_indices
            .iter()
            .any(|&idx| prompt_re.as_ref().is_some_and(|re| re.is_match(text(idx))));
    let indent_or_dialog_ok = if typed.is_none() {
        inner_indices
            .iter()
            .all(|&idx| !text(idx).starts_with("  "))
    } else {
        !dialog
    };
    if !inner_indices.is_empty()
        && inner_indices.len() <= 6
        && indent_or_dialog_ok
        && inner_indices.iter().any(|&idx| !is_js_blank(text(idx)))
        && !inner_indices.iter().any(|&idx| js_trim(text(idx)) == ">")
    {
        if let Some(out) = typed {
            for &idx in &inner_indices {
                out.extend_from_slice(&screen.rows[idx].cells);
            }
        }
        return InputRowState::Draft;
    }
    InputRowState::Gone
}

fn pi_powerline_input_row(
    screen: &ScreenSnapshot,
    typed: Option<&mut Vec<ScreenCell>>,
) -> InputRowState {
    let rows = filled_rows(screen);
    let text = |index: usize| screen.rows[index].text.as_str();
    let Some(&last) = rows.last() else {
        return InputRowState::Gone;
    };
    let lower = if text(last).starts_with(" ↳ ") {
        if rows.len() >= 2 {
            rows[rows.len() - 2]
        } else {
            return InputRowState::Gone;
        }
    } else {
        last
    };
    if !is_powerline_rule(text(lower)) {
        return InputRowState::Gone;
    }
    let Some(upper) = rows.iter().copied().rfind(|&idx| {
        idx < lower && (is_powerline_rule(text(idx)) || is_powerline_working_rule(text(idx)))
    }) else {
        return InputRowState::Gone;
    };
    if lower - upper < 2 {
        return InputRowState::Gone;
    }
    let inner: Vec<usize> = (upper + 1..lower).collect();
    let first_text = text(inner[0]);
    let valid_first = first_text == " >"
        || first_text.starts_with(" > ")
        || first_text == " $"
        || first_text.starts_with(" $ ");
    if !valid_first
        || inner[1..]
            .iter()
            .any(|&idx| !text(idx).is_empty() && !text(idx).starts_with("   "))
    {
        return InputRowState::Gone;
    }
    if inner.len() == 1 && js_trim(first_text).chars().count() == 1 {
        return InputRowState::Ready;
    }
    if let Some(out) = typed {
        for &idx in &inner {
            for cell in cells_from(&screen.rows[idx], 3) {
                let mut cloned = cell.clone();
                cloned.inverse = false;
                out.push(cloned);
            }
        }
    }
    InputRowState::Draft
}

/// Devin input-row recognizer (`devinInputRow`).
#[must_use]
pub fn devin_input_row(screen: &ScreenSnapshot) -> InputRowState {
    static LABELED_RULE: OnceLock<Option<Regex>> = OnceLock::new();
    let labeled = LABELED_RULE.get_or_init(|| Regex::new(r"^─+ \S.* ──$").ok());
    let rows = filled_rows(screen);
    let text = |index: usize| screen.rows[index].text.as_str();
    let tail_start = rows.len().saturating_sub(10);
    let rules: Vec<usize> = rows[tail_start..]
        .iter()
        .copied()
        .filter(|&idx| {
            is_rule(text(idx)) || labeled.as_ref().is_some_and(|re| re.is_match(text(idx)))
        })
        .collect();
    if rules.len() < 2 {
        return InputRowState::Gone;
    }
    let upper = rules[rules.len() - 2];
    let lower = rules[rules.len() - 1];
    let box_rows: Vec<usize> = rows
        .iter()
        .copied()
        .filter(|&idx| idx > upper && idx < lower)
        .collect();
    if box_rows.is_empty() || !text(box_rows[0]).starts_with('❭') {
        return InputRowState::Gone;
    }
    if !is_rule(text(upper)) || !is_rule(text(lower)) {
        return InputRowState::Gone;
    }
    let mut cells: Vec<ScreenCell> = cells_from(&screen.rows[box_rows[0]], 2).to_vec();
    for &idx in &box_rows[1..] {
        if !text(idx).starts_with("  ") {
            return InputRowState::Gone;
        }
        cells.extend_from_slice(&screen.rows[idx].cells);
    }
    let joined: String = cells.iter().map(|c| c.ch.as_str()).collect();
    let words = js_trim(&joined);
    let placeholder =
        words.starts_with("Ask Devin") && cells.iter().all(|c| is_blank_cell(c) || !c.fg_default);
    if !words.is_empty() && !placeholder {
        return InputRowState::Draft;
    }
    let footer: Vec<usize> = rows.iter().copied().filter(|&idx| idx > lower).collect();
    if footer
        .iter()
        .any(|&idx| text(idx).contains("esc back to chat"))
    {
        return InputRowState::Gone;
    }
    if !footer.is_empty() && footer.len() <= 2 {
        InputRowState::Ready
    } else {
        InputRowState::Covered
    }
}

/// Returns `true` when an agy footer row advertises the idle shortcuts hint and
/// is not a cancel/interrupt overlay footer.
fn agy_idle_footer(footer: &str) -> bool {
    if !footer.contains("? for shortcuts") {
        return false;
    }
    let lower = footer.to_lowercase();
    !lower.contains("esc to cancel") && !lower.contains("esc to interrupt")
}

/// Returns `true` when a tray row carries an interactive prompt (selector,
/// numbered option, confirmation key, approval prompt, cancel hint or a
/// question) and must never be classified as a continuation row.
fn agy_interactive_row(raw: &str) -> bool {
    static OPTION: OnceLock<Option<Regex>> = OnceLock::new();
    static NUMBERED: OnceLock<Option<Regex>> = OnceLock::new();
    static KEYS: OnceLock<Option<Regex>> = OnceLock::new();
    static APPROVAL: OnceLock<Option<Regex>> = OnceLock::new();
    static APPROVAL_START: OnceLock<Option<Regex>> = OnceLock::new();

    let lower = raw.to_lowercase();
    if lower.contains("esc to cancel") || lower.contains("esc to interrupt") {
        return true;
    }
    let option = OPTION
        .get_or_init(|| Regex::new(r"^\s*[❯›>]\s*").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(raw));
    let numbered = NUMBERED
        .get_or_init(|| Regex::new(r"^\s*(?:[❯›>]\s*)?\d+\.\s+").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(raw));
    if option || numbered {
        return true;
    }
    let keys = KEYS
        .get_or_init(|| Regex::new(r"(?i)\(y\)|\(n\)|\[y/n\]|\[Y/n\]|\[y/N\]").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(raw));
    if keys {
        return true;
    }
    let trimmed = js_trim(raw);
    if trimmed.ends_with('?') {
        return true;
    }
    let approval = APPROVAL
        .get_or_init(|| Regex::new(r"(?i)allow\s+once|reject|deny|approve").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(raw));
    approval
        && APPROVAL_START
            .get_or_init(|| Regex::new(r"(?i)^\s*(?:allow\s+once|reject|deny|approve)\b").ok())
            .as_ref()
            .is_some_and(|re| re.is_match(raw))
}

/// agy input-row recognizer (`agyInputRow`).
#[must_use]
pub fn agy_input_row(screen: &ScreenSnapshot) -> InputRowState {
    static TRAY_ROW: OnceLock<Option<Regex>> = OnceLock::new();
    static TRAY_MORE: OnceLock<Option<Regex>> = OnceLock::new();
    static TRAY_CONT: OnceLock<Option<Regex>> = OnceLock::new();
    let tray_row = TRAY_ROW.get_or_init(|| {
        Regex::new(r"^\s*[●○◐◓◑◒⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]\s+\[\d{2}:\d{2}:\d{2}\]\s+").ok()
    });
    let tray_more = TRAY_MORE.get_or_init(|| Regex::new(r"^\s*…\s*\+\d+\s+more\b").ok());
    let tray_cont = TRAY_CONT.get_or_init(|| Regex::new(r"^\s{2,}\S").ok());
    let rows = filled_rows(screen);
    let text = |index: usize| screen.rows[index].text.as_str();
    let rules: Vec<usize> = rows
        .iter()
        .copied()
        .filter(|&idx| is_rule(text(idx)))
        .collect();
    for pos in (1..rules.len()).rev() {
        let upper = rules[pos - 1];
        let lower = rules[pos];
        let box_rows: Vec<usize> = rows
            .iter()
            .copied()
            .filter(|&idx| idx > upper && idx < lower)
            .collect();
        if box_rows.is_empty()
            || !text(box_rows[0]).starts_with('>')
            || !box_rows[1..].iter().all(|&idx| text(idx).starts_with("  "))
        {
            continue;
        }
        if js_trim(text(box_rows[0])) != ">" || box_rows.len() > 1 {
            return InputRowState::Draft;
        }
        let after: Vec<usize> = rows.iter().copied().filter(|&idx| idx > lower).collect();
        let ready = if after.len() == 1 && agy_idle_footer(text(after[0])) {
            true
        } else if after.len() >= 3 {
            let footer = after[after.len() - 1];
            let bottom_rule = after[after.len() - 2];
            let middle = &after[..after.len() - 2];
            agy_idle_footer(text(footer))
                && is_rule(text(bottom_rule))
                && !middle
                    .iter()
                    .any(|&idx| agy_interactive_row(text(idx)))
                && middle.first().is_some_and(|&idx| {
                    tray_row
                        .as_ref()
                        .is_some_and(|re| re.is_match(text(idx)))
                })
                && middle[1..].iter().all(|&idx| {
                    let t = text(idx);
                    tray_row.as_ref().is_some_and(|re| re.is_match(t))
                        || tray_more.as_ref().is_some_and(|re| re.is_match(t))
                        || tray_cont.as_ref().is_some_and(|re| re.is_match(t))
                })
        } else {
            false
        };
        return if ready {
            InputRowState::Ready
        } else {
            InputRowState::Covered
        };
    }
    InputRowState::Gone
}

/// Grok input-row recognizer (`grokInputRow`).
#[must_use]
pub fn grok_input_row(screen: &ScreenSnapshot) -> InputRowState {
    static PROMPT_ROW: OnceLock<Option<Regex>> = OnceLock::new();
    static SEARCH_ROW: OnceLock<Option<Regex>> = OnceLock::new();
    static BOTTOM_ROW: OnceLock<Option<Regex>> = OnceLock::new();
    static MODAL_TITLE: OnceLock<Option<Regex>> = OnceLock::new();
    let prompt_re = PROMPT_ROW.get_or_init(|| Regex::new(r"^\s*│ [❯?]").ok());
    let search_re = SEARCH_ROW.get_or_init(|| Regex::new(r"^\s*│ \?").ok());
    let bottom_re = BOTTOM_ROW.get_or_init(|| Regex::new(r"^\s*╰").ok());
    let modal_re = MODAL_TITLE.get_or_init(|| Regex::new(r"┌─ .* ─").ok());

    let rows = filled_rows(screen);
    let text = |index: usize| screen.rows[index].text.as_str();
    let Some(at) = rows
        .iter()
        .copied()
        .rfind(|&idx| prompt_re.as_ref().is_some_and(|re| re.is_match(text(idx))))
    else {
        return InputRowState::Gone;
    };
    let stripped_lead = prompt_re.as_ref().map_or(text(at), |re| {
        re.find(text(at)).map_or(text(at), |m| &text(at)[m.end()..])
    });
    let body = js_trim(js_trim_end(stripped_lead).trim_end_matches('│'));
    let last_two: Vec<&str> = rows[rows.len().saturating_sub(2)..]
        .iter()
        .map(|&idx| text(idx))
        .collect();
    if last_two.join(" ").contains("Enter:create")
        || search_re.as_ref().is_some_and(|re| re.is_match(text(at)))
    {
        return InputRowState::Gone;
    }
    if body
        .chars()
        .any(|c| matches!(c, '│' | '└' | '┘' | '┌' | '┐'))
    {
        return InputRowState::Covered;
    }
    let bottom = rows
        .iter()
        .copied()
        .find(|&idx| idx > at && bottom_re.as_ref().is_some_and(|re| re.is_match(text(idx))));
    let extra_non_empty = rows.iter().copied().any(|idx| {
        if idx > at && bottom.is_some_and(|b| idx < b) {
            let t = js_trim(text(idx));
            let t = t.strip_prefix('│').unwrap_or(t);
            let t = t.strip_suffix('│').unwrap_or(t);
            !is_js_blank(t)
        } else {
            false
        }
    });
    if !body.is_empty() || extra_non_empty {
        return InputRowState::Draft;
    }
    let modal = screen.rows.iter().any(|row| {
        row.text.contains("Esc close")
            || row.text.contains("F2/Esc close")
            || row.text.contains("Esc:cancel")
            || modal_re.as_ref().is_some_and(|re| re.is_match(&row.text))
    });
    if modal || !last_two.iter().any(|r| r.contains("Ctrl+.:shortcuts")) {
        InputRowState::Covered
    } else {
        InputRowState::Ready
    }
}

fn box_row(
    screen: &ScreenSnapshot,
    mark: &Regex,
    above: impl Fn(&str) -> bool,
    below: impl Fn(&str) -> bool,
    typed: Option<&mut Vec<ScreenCell>>,
) -> InputRowState {
    let rows = filled_rows(screen);
    let text = |index: usize| screen.rows[index].text.as_str();
    for pos in (1..rows.len()).rev() {
        let idx = rows[pos];
        let Some(found) = mark.find(text(idx)) else {
            continue;
        };
        if !above(text(rows[pos - 1])) {
            continue;
        }
        let window_end = (pos + 1 + BOX_MAX_ROWS).min(rows.len());
        let Some(end) = rows[pos + 1..window_end]
            .iter()
            .position(|&r| below(text(r)))
        else {
            return InputRowState::Gone;
        };
        let skip = found.as_str().chars().count();
        let mut cells: Vec<ScreenCell> = cells_from(&screen.rows[idx], skip)
            .iter()
            .filter(|c| c.ch != "│")
            .cloned()
            .collect();
        for &r in &rows[pos + 1..pos + 1 + end] {
            cells.extend(screen.rows[r].cells.iter().filter(|c| c.ch != "│").cloned());
        }
        if cells.iter().all(is_blank_cell) {
            return InputRowState::Ready;
        }
        if let Some(out) = typed {
            out.extend(cells);
        }
        return InputRowState::Draft;
    }
    InputRowState::Gone
}

fn muse_input_row(screen: &ScreenSnapshot, typed: Option<&mut Vec<ScreenCell>>) -> InputRowState {
    static MARK: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(mark) = MARK.get_or_init(|| Regex::new(r"^❯ ?").ok()).as_ref() else {
        return InputRowState::Gone;
    };
    box_row(screen, mark, is_full_rule, is_full_rule, typed)
}

fn kimi_input_row(screen: &ScreenSnapshot, typed: Option<&mut Vec<ScreenCell>>) -> InputRowState {
    static MARK: OnceLock<Option<Regex>> = OnceLock::new();
    static ABOVE: OnceLock<Option<Regex>> = OnceLock::new();
    static BELOW: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(mark) = MARK.get_or_init(|| Regex::new(r"^\s*│ > ?").ok()).as_ref() else {
        return InputRowState::Gone;
    };
    let above_re = ABOVE.get_or_init(|| Regex::new(r"^\s*╭─+╮$").ok());
    let below_re = BELOW.get_or_init(|| Regex::new(r"^\s*╰─+╯$").ok());
    box_row(
        screen,
        mark,
        |s| above_re.as_ref().is_some_and(|re| re.is_match(s)),
        |s| below_re.as_ref().is_some_and(|re| re.is_match(s)),
        typed,
    )
}

fn gemini_input_row(screen: &ScreenSnapshot, typed: Option<&mut Vec<ScreenCell>>) -> InputRowState {
    static MARK: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(mark) = MARK.get_or_init(|| Regex::new(r"^\s*> ?").ok()).as_ref() else {
        return InputRowState::Gone;
    };
    box_row(
        screen,
        mark,
        |s| !s.is_empty() && s.chars().all(|c| c == '▄'),
        |s| !s.is_empty() && s.chars().all(|c| c == '▀'),
        typed,
    )
}

/// Returns `true` if `agent` has a retained input-row recognizer (`readsInputRow`).
#[must_use]
pub fn reads_input_row(agent: Option<&str>) -> bool {
    matches!(
        agent,
        Some("claude" | "codex" | "omp" | "pi" | "devin" | "agy" | "grok")
    )
}

/// Evaluates the retained input-row recognizer for `agent` on `screen` (`inputRowState`).
#[must_use]
pub fn input_row_state(agent: Option<&str>, screen: &ScreenSnapshot) -> Option<InputRowState> {
    if !reads_input_row(agent) {
        return None;
    }
    if screen.rows.iter().all(|row| is_js_blank(&row.text)) {
        return Some(InputRowState::Unknown);
    }
    let state = match agent? {
        "claude" => claude_input_row(screen),
        "codex" => codex_input_row(screen, None),
        "omp" => omp_input_row(screen),
        "pi" => pi_input_row(screen, None),
        "devin" => devin_input_row(screen),
        "agy" => agy_input_row(screen),
        "grok" => grok_input_row(screen),
        _ => return None,
    };
    Some(state)
}

/// Returns `true` if `agent` reports typed drafts in `freeAgentInput` (`readsTypedDraft`).
///
/// Pruned to the retained 12 + `gemini` engines: `codex`, `pi`, `omp`, `muse`, `kimi`, `gemini`.
#[must_use]
pub fn reads_typed_draft(agent: Option<&str>) -> bool {
    matches!(
        agent,
        Some("codex" | "pi" | "omp" | "muse" | "kimi" | "gemini")
    )
}

fn typed_colours_for(agent: &str) -> &'static [&'static str] {
    match agent {
        "omp" => &["5;254"],
        "muse" => &["2;204;211;219"],
        "gemini" => &["2;255;255;255"],
        _ => &[],
    }
}

/// Returns `true` if `agent`'s input box on `screen` holds text a person typed (`typedDraft`).
#[must_use]
pub fn typed_draft(agent: Option<&str>, screen: &ScreenSnapshot) -> bool {
    if !reads_typed_draft(agent) {
        return false;
    }
    let Some(agent_name) = agent else {
        return false;
    };
    let mut typed = Vec::new();
    let state = match agent_name {
        "codex" => codex_input_row(screen, Some(&mut typed)),
        "pi" => pi_input_row(screen, Some(&mut typed)),
        "omp" => omp_draft_input_row(screen, Some(&mut typed)),
        "muse" => muse_input_row(screen, Some(&mut typed)),
        "kimi" => kimi_input_row(screen, Some(&mut typed)),
        "gemini" => gemini_input_row(screen, Some(&mut typed)),
        _ => return false,
    };
    if state != InputRowState::Draft {
        return false;
    }
    let colours = typed_colours_for(agent_name);
    static VISIBLE: OnceLock<Option<Regex>> = OnceLock::new();
    let visible_re = VISIBLE.get_or_init(|| Regex::new(r"[^\p{Z}\p{C}]|\p{Co}").ok());
    typed.iter().any(|cell| {
        let visible = visible_re.as_ref().is_some_and(|re| re.is_match(&cell.ch));
        visible
            && !cell.dim
            && !cell.italic
            && !cell.inverse
            && (cell.fg_default || cell.fg.as_deref().is_some_and(|fg| colours.contains(&fg)))
    })
}

/// Returns `true` if `text` carries any SGR colour or style (2, 3, 7, 30..=38, 40..=48, 90..=97, 100..=107)
/// (`drawsColour`).
#[must_use]
pub fn draws_colour(text: &str) -> bool {
    static SGR: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = SGR
        .get_or_init(|| Regex::new(r"\x1b\[([0-9;:]*)m").ok())
        .as_ref()
    else {
        return false;
    };
    for caps in re.captures_iter(text) {
        let params = caps.get(1).map_or("0", |m| m.as_str());
        let params = if params.is_empty() { "0" } else { params };
        for param in params.split(';') {
            let head = param.split(':').next().unwrap_or("0");
            let code = head.parse::<u32>().unwrap_or(0);
            if matches!(code, 2 | 3 | 7 | 30..=38 | 40..=48 | 90..=97 | 100..=107) {
                return true;
            }
        }
    }
    false
}

/// Parses an ANSI screen read into a [`ScreenSnapshot`] (`screenFromAnsi`).
#[must_use]
pub fn screen_from_ansi(text: &str) -> ScreenSnapshot {
    static ESCAPE: OnceLock<Option<Regex>> = OnceLock::new();
    let escape_re = ESCAPE.get_or_init(|| {
        Regex::new(r"\x1b(?:\[([0-?]*)[ -/]*([@-~])|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])").ok()
    });
    let mut rows = Vec::new();
    let mut max_cols = 0usize;
    for line in text.split('\n') {
        let mut cells: Vec<ScreenCell> = Vec::new();
        let mut dim = false;
        let mut italic = false;
        let mut inverse = false;
        let mut fg_default = true;
        let mut fg: Option<String> = None;

        let push_piece = |piece: &str,
                          cells: &mut Vec<ScreenCell>,
                          dim: bool,
                          italic: bool,
                          inverse: bool,
                          fg_default: bool,
                          fg: &Option<String>| {
            for ch in piece.chars() {
                if ch == '\r' {
                    continue;
                }
                cells.push(ScreenCell {
                    ch: ch.to_string(),
                    dim,
                    italic,
                    inverse,
                    fg_default,
                    fg: fg.clone(),
                });
            }
        };

        let mut offset = 0usize;
        if let Some(re) = escape_re.as_ref() {
            for caps in re.captures_iter(line) {
                let Some(whole) = caps.get(0) else {
                    continue;
                };
                push_piece(
                    &line[offset..whole.start()],
                    &mut cells,
                    dim,
                    italic,
                    inverse,
                    fg_default,
                    &fg,
                );
                offset = whole.end();
                if caps.get(2).map(|m| m.as_str()) != Some("m") {
                    continue;
                }
                let raw = caps.get(1).map_or("0", |m| m.as_str());
                let raw = if raw.is_empty() { "0" } else { raw };
                let codes: Vec<&str> = raw.split(';').collect();
                let mut idx = 0usize;
                while idx < codes.len() {
                    let code = codes[idx];
                    let head = code
                        .split(':')
                        .next()
                        .unwrap_or("0")
                        .parse::<u32>()
                        .unwrap_or(0);
                    if matches!(head, 38 | 48 | 58) {
                        let span = if code.contains(':') {
                            0
                        } else if codes.get(idx + 1).copied() == Some("5") {
                            2
                        } else if codes.get(idx + 1).copied() == Some("2") {
                            4
                        } else {
                            0
                        };
                        if head == 38 {
                            fg_default = false;
                            if code.contains(':') {
                                let parts: Vec<&str> =
                                    code.split(':').skip(1).filter(|s| !s.is_empty()).collect();
                                fg = Some(parts.join(";"));
                            } else {
                                let end = (idx + 1 + span).min(codes.len());
                                fg = Some(codes[idx + 1..end].join(";"));
                            }
                        }
                        idx += span;
                    } else if head == 0 {
                        dim = false;
                        italic = false;
                        inverse = false;
                        fg_default = true;
                        fg = None;
                    } else if head == 2 {
                        dim = true;
                    } else if head == 22 {
                        dim = false;
                    } else if head == 3 {
                        italic = true;
                    } else if head == 23 {
                        italic = false;
                    } else if head == 7 {
                        inverse = true;
                    } else if head == 27 {
                        inverse = false;
                    } else if head == 39 {
                        fg_default = true;
                        fg = None;
                    } else if matches!(head, 30..=37 | 90..=97) {
                        fg_default = false;
                        fg = Some(head.to_string());
                    }
                    idx += 1;
                }
            }
        }
        push_piece(
            &line[offset..],
            &mut cells,
            dim,
            italic,
            inverse,
            fg_default,
            &fg,
        );
        max_cols = max_cols.max(cells.len());
        let row_text: String = cells.iter().map(|c| c.ch.as_str()).collect();
        let trimmed = js_trim_end(&row_text).to_owned();
        rows.push(ScreenRow {
            text: trimmed,
            cells,
        });
    }
    ScreenSnapshot {
        cols: max_cols,
        rows,
    }
}
