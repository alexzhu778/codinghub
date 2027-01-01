//! `m1b`: 1:1 port of `scripts/input-row.mjs` — styled screen recognition
//! plus plain-text safe fallback (Stage 079 S2 · D4).
//!
//! Adapted from Ovis `shared/input-row.ts` (MIT, devswha): `screenFromAnsi`
//! full port; recognizers `claude`/`codex`/`pi` (stock + powerline)/`agy`,
//! `kimi` box rule, `opencode` left-bar rule, with `spans` threaded out for
//! draft-region extraction. Grapheme segmentation approximates Intl
//! graphemes with Unicode scalar cells (no grapheme crate in this workspace).
//!
//! JS exports mirrored:
//! - `INPUT_ROW_STATES` → [`INPUT_ROW_STATES`]
//! - `resolveAdapterSocketPath` → [`resolve_adapter_socket_path`]
//! - `readStyledScreen` → [`read_styled_screen`]
//! - `screenFromAnsi` → [`screen_from_ansi`]
//! - `claudeInputRow` → [`claude_input_row`]
//! - `codexInputRow` → [`codex_input_row`]
//! - `piInputRow` → [`pi_input_row`]
//! - `agyInputRow` → [`agy_input_row`]
//! - `kimiInputRow` → [`kimi_input_row`]
//! - `opencodeInputRow` → [`opencode_input_row`]
//! - `isPlainTailStopLine` → [`is_plain_tail_stop_line`]
//! - `recognizeInputRow` → [`recognize_input_row`]
//! - `matchesFoldMarkers` → [`matches_fold_markers`]

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1b";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/input-row.mjs";

/// Input-row states (JS `INPUT_ROW_STATES`, D4/Ovis same names).
pub const INPUT_ROW_STATES: &[&str] = &["ready", "covered", "draft", "gone", "unknown"];

/// Draft text cap (JS `DRAFT_MAX_CHARS`, same value as pty-lock).
pub const DRAFT_MAX_CHARS: usize = 16_384;

fn home_fallback() -> String {
    // JS `os.homedir()` semantics: `$HOME` first, then the real passwd home.
    // Never guess a home directory from the USER variable.
    if let Ok(h) = std::env::var("HOME") {
        let h = h.trim();
        if !h.is_empty() {
            return h.to_string();
        }
    }
    crate::hc::system_home_dir()
}

/// Ovis adapter socket path (JS `resolveAdapterSocketPath`): explicit >
/// `$OVIS_ADAPTER_SOCKET` > `~/.config/ovis/herdr-core.sock`. Never fails.
pub fn resolve_adapter_socket_path(explicit: Option<&str>) -> String {
    if let Some(e) = explicit
        && !e.is_empty()
    {
        return e.to_string();
    }
    if let Ok(v) = std::env::var("OVIS_ADAPTER_SOCKET")
        && !v.is_empty()
    {
        return v;
    }
    Path::new(&home_fallback())
        .join(".config")
        .join("ovis")
        .join("herdr-core.sock")
        .to_string_lossy()
        .into_owned()
}

/// Extracts `result.read.text` for `request_id` from a raw NDJSON buffer
/// (JS `readStyledScreen` response matching); test seam for socket fakes.
pub fn pane_read_text_from_raw(raw: &str, request_id: &str) -> Option<String> {
    for line in raw.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if msg.get("id").and_then(serde_json::Value::as_str) != Some(request_id) {
            continue;
        }
        return msg
            .pointer("/result/read/text")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
    }
    None
}

/// Styled screen read (JS `readStyledScreen`, synchronous core): one
/// `pane.read` request per connection (line JSON, no `jsonrpc` field);
/// any failure returns `None`. The `HC_BIN`-set isolation guard refuses to
/// dial the host socket unless an explicit socket path was given.
pub fn read_styled_screen(
    term: &str,
    socket_path: Option<&Path>,
    timeout_ms: u64,
) -> Option<String> {
    let explicit = socket_path
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let hc_bin_set = std::env::var("HC_BIN")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if explicit.is_empty() && hc_bin_set {
        return None;
    }
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let request_id = format!("ch-{}-{n}", crate::hc::now_ms());
    let request = serde_json::json!({
        "id": request_id,
        "method": "pane.read",
        "params": { "pane_id": term, "source": "visible", "format": "ansi" },
    });
    let timeout = Duration::from_millis(timeout_ms.max(1));
    let path = resolve_adapter_socket_path(if explicit.is_empty() {
        None
    } else {
        Some(&explicit)
    });
    let mut stream = UnixStream::connect(&path).ok()?;
    let deadline = Instant::now() + timeout;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    stream.write_all(format!("{request}\n").as_bytes()).ok()?;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 16_384];
    let raw: String = loop {
        if Instant::now() >= deadline {
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                let text = String::from_utf8_lossy(&buf).into_owned();
                if text.contains('\n') {
                    break text;
                }
                return None;
            }
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.contains(&b'\n') {
                    break String::from_utf8_lossy(&buf).into_owned();
                }
            }
            Err(_) => return None,
        }
    };
    pane_read_text_from_raw(&raw, &request_id)
}

// ---------------------------------------------------------------------------
// screenFromAnsi (Ovis port)
// ---------------------------------------------------------------------------

/// One drawn cell with SGR state (Ovis cell shape).
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    /// Drawn character (one Unicode scalar per cell).
    pub ch: char,
    /// Dim attribute.
    pub dim: bool,
    /// Italic attribute.
    pub italic: bool,
    /// Inverse attribute.
    pub inverse: bool,
    /// Foreground is the terminal default.
    pub fg_default: bool,
    /// Foreground color token when non-default (`38;5;N` folded form).
    pub fg: Option<String>,
}

/// One screen row: trimmed text plus untrimmed cells (Ovis shape).
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenRow {
    /// Row text with trailing blanks stripped.
    pub text: String,
    /// Cells including trailing blanks.
    pub cells: Vec<Cell>,
}

/// Parsed styled screen (Ovis `screenFromAnsi` output).
#[derive(Debug, Clone, PartialEq)]
pub struct Screen {
    /// Max cells per row.
    pub cols: usize,
    /// Rows.
    pub rows: Vec<ScreenRow>,
}

/// Draft-region span `{row, col}` (col in cells; D4 extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// Row index.
    pub row: usize,
    /// Content start column.
    pub col: usize,
}

fn take_chars(s: &str, start: usize) -> String {
    s.chars().skip(start).collect()
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

#[allow(clippy::too_many_arguments)]
fn push_cells(
    cells: &mut Vec<Cell>,
    piece: &[char],
    dim: bool,
    italic: bool,
    inverse: bool,
    fg_default: bool,
    fg: &Option<String>,
) {
    for &ch in piece {
        if ch == '\r' {
            continue;
        }
        cells.push(Cell {
            ch,
            dim,
            italic,
            inverse,
            fg_default,
            fg: fg.clone(),
        });
    }
}

/// Parses `pane.read` ANSI text into cells (JS `screenFromAnsi`): SGR state
/// machine (dim/italic/inverse/foreground incl. `38;5;N`, `38;2;r;g;b` and
/// colon `38:2::r:g:b`), other escapes dropped, trailing blanks stripped.
pub fn screen_from_ansi(text: &str) -> Screen {
    let mut rows: Vec<ScreenRow> = Vec::new();
    for line in text.split('\n') {
        let chars: Vec<char> = line.chars().collect();
        let mut cells: Vec<Cell> = Vec::new();
        let (mut dim, mut italic, mut inverse) = (false, false, false);
        let mut fg_default = true;
        let mut fg: Option<String> = None;
        macro_rules! draw {
            ($piece:expr) => {
                push_cells(&mut cells, $piece, dim, italic, inverse, fg_default, &fg)
            };
        }
        let mut i = 0usize;
        let mut seg_start = 0usize;
        while i < chars.len() {
            if chars[i] != '\u{1b}' {
                i += 1;
                continue;
            }
            // Try CSI: ESC [ params intermediates final
            if chars.get(i + 1) == Some(&'[') {
                let mut j = i + 2;
                let param_start = j;
                while j < chars.len() && ('\u{30}'..='\u{3f}').contains(&chars[j]) {
                    j += 1;
                }
                let params: String = chars[param_start..j].iter().collect();
                while j < chars.len() && (' '..='/').contains(&chars[j]) {
                    j += 1;
                }
                if j < chars.len() && ('@'..='~').contains(&chars[j]) {
                    let fin = chars[j];
                    draw!(&chars[seg_start..i]);
                    if fin == 'm' {
                        let codes: Vec<String> = if params.is_empty() {
                            vec!["0".to_string()]
                        } else {
                            params.split(';').map(str::to_string).collect()
                        };
                        let mut idx = 0usize;
                        while idx < codes.len() {
                            let code = &codes[idx];
                            let head_raw = code.split(':').next().unwrap_or("");
                            // JS `Number(code.split(':')[0] || 0)`: an empty
                            // SGR parameter (e.g. `ESC[;31m`) is `0` (reset).
                            let head: i64 = if head_raw.is_empty() {
                                0
                            } else {
                                head_raw.parse().unwrap_or(-1)
                            };
                            if head == 38 || head == 48 || head == 58 {
                                let mut span = 0usize;
                                if !code.contains(':') {
                                    if codes.get(idx + 1).map(String::as_str) == Some("5") {
                                        span = 2;
                                    } else if codes.get(idx + 1).map(String::as_str) == Some("2") {
                                        span = 4;
                                    }
                                }
                                if head == 38 {
                                    fg_default = false;
                                    fg = Some(if code.contains(':') {
                                        code.split(':')
                                            .skip(1)
                                            .filter(|p| !p.is_empty())
                                            .collect::<Vec<_>>()
                                            .join(";")
                                    } else {
                                        codes
                                            .iter()
                                            .skip(idx + 1)
                                            .take(span)
                                            .cloned()
                                            .collect::<Vec<_>>()
                                            .join(";")
                                    });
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
                            } else if (30..=37).contains(&head) || (90..=97).contains(&head) {
                                fg_default = false;
                                fg = Some(head.to_string());
                            }
                            idx += 1;
                        }
                    }
                    i = j + 1;
                    seg_start = i;
                    continue;
                }
                // Not a CSI: ESC is drawn text.
                i += 1;
                continue;
            }
            // OSC: ESC ] ... (BEL | ESC-backslash). Unterminated OSC (end of
            // line, or an ESC that does not start ST) stays literal text: the
            // ESC remains drawn and the rest of the line is never swallowed.
            if chars.get(i + 1) == Some(&']') {
                let mut j = i + 2;
                let mut end: Option<usize> = None;
                while j < chars.len() {
                    if chars[j] == '\u{7}' {
                        end = Some(j + 1);
                        break;
                    }
                    if chars[j] == '\u{1b}' {
                        if chars.get(j + 1) == Some(&'\\') {
                            end = Some(j + 2);
                        }
                        break;
                    }
                    j += 1;
                }
                if let Some(end) = end {
                    draw!(&chars[seg_start..i]);
                    i = end;
                    seg_start = i;
                } else {
                    i += 1;
                }
                continue;
            }
            // Single-char escape: ESC + [@-Z\-_]
            if let Some(&next) = chars.get(i + 1)
                && ('@'..='_').contains(&next)
            {
                draw!(&chars[seg_start..i]);
                i += 2;
                seg_start = i;
                continue;
            }
            i += 1;
        }
        draw!(&chars[seg_start..]);
        let text: String = cells
            .iter()
            .map(|c| c.ch)
            .collect::<String>()
            .trim_end()
            .to_string();
        rows.push(ScreenRow { text, cells });
    }
    let cols = rows.iter().map(|r| r.cells.len()).max().unwrap_or(0);
    Screen { cols, rows }
}

// ---------------------------------------------------------------------------
// Recognizers (Ovis ports + spans)
// ---------------------------------------------------------------------------

fn re(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).expect("static recognizer regex")
}

fn filled(screen: &Screen) -> Vec<usize> {
    screen
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| !row.text.trim().is_empty())
        .map(|(i, _)| i)
        .collect()
}

fn blank(cell: &Cell) -> bool {
    cell.ch.is_whitespace()
}

fn cells_from(row: &ScreenRow, index: usize) -> Vec<Cell> {
    if index >= row.cells.len() {
        Vec::new()
    } else {
        row.cells[index..].to_vec()
    }
}

fn blank_or(cells: &[Cell], test: impl Fn(&Cell) -> bool) -> bool {
    cells.iter().all(|c| blank(c) || test(c))
}

fn push_span(spans: &mut Vec<Span>, row: usize, col: usize) {
    spans.push(Span { row, col });
}

/// Claude recognizer (JS `claudeInputRow`): between the last two rule lines;
/// grey-only box content is the empty box, pasted placeholders are drafts.
pub fn claude_input_row(
    screen: &Screen,
    _typed: &mut Vec<Cell>,
    spans: &mut Vec<Span>,
) -> &'static str {
    let rule = |text: &str| {
        let t = text.trim();
        re(r"^[─━]{8,}$").is_match(t) || re(r"^─{2,}\s.*─$").is_match(t)
    };
    let mut end: i64 = screen.rows.len() as i64 - 1;
    while end >= 0 && !rule(&screen.rows[end as usize].text) {
        end -= 1;
    }
    if end < 0 {
        return "gone";
    }
    let mut start = end - 1;
    while start >= 0 && !rule(&screen.rows[start as usize].text) {
        start -= 1;
    }
    if start < 0 {
        return "gone";
    }
    let (start, end) = (start as usize, end as usize);
    let box_rows: Vec<usize> = (start + 1..end).collect();
    let Some(&first_idx) = box_rows.first() else {
        return "gone";
    };
    let first_text = &screen.rows[first_idx].text;
    if !first_text.starts_with('❯') {
        if first_text.starts_with('!') {
            push_span(spans, start + 1, 1);
            return "draft";
        }
        return "gone";
    }
    let after_prompt = take_chars(first_text, 1);
    let pill_len = re(r"^[ \u{a0}]?\[⧉ [^\]\n]+\] ?")
        .find(&after_prompt)
        .map(|m| char_len(m.as_str()))
        .unwrap_or(0);
    let mut words = take_chars(&after_prompt, pill_len);
    for &idx in box_rows.iter().skip(1) {
        words.push('\n');
        words.push_str(&screen.rows[idx].text);
    }
    if words.trim().is_empty() {
        return "ready";
    }
    if re(r"\[(?:Pasted text #\d+|Pasted Content |paste #\d+|Image #\d+|\.\.\.Truncated text #\d+)").is_match(&words) {
        push_span(spans, start + 1, 1 + pill_len);
        for idx in (start + 2)..end {
            push_span(spans, idx, 0);
        }
        return "draft";
    }
    let colorless = screen
        .rows
        .iter()
        .all(|row| row.cells.iter().all(|c| c.fg_default && !c.dim));
    if box_rows.len() == 1 && colorless && re(r#"^Try "[^"]+"$"#).is_match(words.trim()) {
        return "ready";
    }
    let skip = 1 + pill_len;
    let mut cursor = false;
    let mut grey = false;
    let mut first_seen = false;
    for (pos, &row_idx) in box_rows.iter().enumerate() {
        let row = &screen.rows[row_idx];
        for cell in cells_from(row, if pos == 0 { skip } else { 0 }) {
            if blank(&cell) {
                continue;
            }
            if cell.dim {
                grey = true;
            } else if !first_seen && cell.inverse {
                cursor = true;
            } else {
                push_span(spans, start + 1, skip);
                for i in (start + 2)..end {
                    push_span(spans, i, 0);
                }
                return "draft";
            }
            first_seen = true;
        }
    }
    if cursor && !grey {
        push_span(spans, start + 1, skip);
        for i in (start + 2)..end {
            push_span(spans, i, 0);
        }
        return "draft";
    }
    "ready"
}

/// Codex recognizer (JS `codexInputRow`): last `› `/`» ` row, non-inverse,
/// no picker hints below, `? for shortcuts` proving the empty composer.
pub fn codex_input_row(
    screen: &Screen,
    typed: &mut Vec<Cell>,
    spans: &mut Vec<Span>,
) -> &'static str {
    let rows = filled(screen);
    let hint = re(
        r"\besc (back|cancel|close|exit|dismiss)\b|\bq close\b|\benter (select|submit|save|continue|open|resume)\b",
    );
    let candidates: Vec<usize> = rows
        .iter()
        .copied()
        .filter(|&index| {
            let text = &screen.rows[index].text;
            re(r"^[›»](?: |$)").is_match(text) && !re(r"^[›»] \d+\.").is_match(text)
        })
        .collect();
    let Some(at) = candidates.last().copied() else {
        return "gone";
    };
    let row = &screen.rows[at];
    if row.cells.first().is_some_and(|c| c.inverse) {
        return "gone";
    }
    let below: Vec<String> = rows
        .iter()
        .copied()
        .filter(|&i| i > at)
        .map(|i| screen.rows[i].text.clone())
        .collect();
    if below
        .iter()
        .any(|t| hint.is_match(t) || t.trim() == "↑" || t.trim() == "↓")
    {
        return "gone";
    }
    if !blank_or(&cells_from(row, 2), |c| c.dim) {
        if !below.is_empty() && !below.iter().take(4).any(|t| t.contains("? for")) {
            typed.extend(cells_from(row, 2));
        }
        push_span(spans, at, 2);
        let mut index = at + 1;
        while index < screen.rows.len() && re(r"^ {2}\S").is_match(&screen.rows[index].text) {
            push_span(spans, index, 2);
            index += 1;
        }
        return "draft";
    }
    if below.iter().take(4).any(|t| t.contains("? for")) {
        "ready"
    } else {
        "covered"
    }
}

fn pi_stock_input_row(
    screen: &Screen,
    typed: &mut Vec<Cell>,
    spans: &mut Vec<Span>,
) -> &'static str {
    let rows = filled(screen);
    let text = |i: usize| screen.rows[i].text.clone();
    let rules: Vec<usize> = rows
        .iter()
        .copied()
        .filter(|&i| re(r"^─{10,}$").is_match(&text(i)))
        .collect();
    let Some(&lower) = rules.last() else {
        return "gone";
    };
    let footer: Vec<usize> = rows.iter().copied().filter(|&i| i > lower).collect();
    if footer.is_empty() || footer.len() > 4 {
        return "gone";
    }
    if footer.iter().any(|&i| re(r"^\s*→ ").is_match(&text(i))) {
        if let Some(upper_now) = rules.iter().copied().rfind(|&i| i < lower) {
            for index in (upper_now + 1)..lower {
                let col = re(r"^\s*> ")
                    .find(&text(index))
                    .map(|m| char_len(m.as_str()))
                    .unwrap_or(0);
                push_span(spans, index, col);
            }
        }
        return "draft";
    }
    if footer.len() > 3 {
        return "gone";
    }
    let Some(upper) = rules.iter().copied().rfind(|&i| i < lower) else {
        return "gone";
    };
    let inner: Vec<String> = ((upper + 1)..lower).map(&text).collect();
    if inner.len() == 1 && inner[0].trim().is_empty() {
        return "ready";
    }
    let cursor = |index: usize| -> bool {
        let t = text(index);
        let Some(m) = re(r"^\s*→ ").find(&t) else {
            return false;
        };
        let prefix = &t[..m.end()];
        let Some(pos) = prefix.chars().position(|c| c == '→') else {
            return false;
        };
        screen.rows[index]
            .cells
            .get(pos)
            .is_some_and(|c| !c.fg_default)
    };
    let dialog = ((upper + 1)..lower).any(cursor)
        && inner.iter().any(|row| re(r"^\s*>(?: |$)").is_match(row));
    if !inner.is_empty()
        && inner.len() <= 6
        && !dialog
        && inner.iter().any(|row| !row.trim().is_empty())
        && !inner.iter().any(|row| row.trim() == ">")
    {
        let col0 = re(r"^\s*> ")
            .find(&inner[0])
            .map(|m| char_len(m.as_str()))
            .unwrap_or(0);
        push_span(spans, upper + 1, col0);
        for index in (upper + 2)..lower {
            push_span(spans, index, 0);
        }
        for index in (upper + 1)..lower {
            typed.extend(screen.rows[index].cells.iter().cloned());
        }
        return "draft";
    }
    "gone"
}

fn pi_powerline_input_row(
    screen: &Screen,
    typed: &mut Vec<Cell>,
    spans: &mut Vec<Span>,
) -> &'static str {
    let pl_rule = |t: &str| re(r"^ [↑↓─]─{9,}$").is_match(t);
    let rows = filled(screen);
    let text = |i: usize| screen.rows[i].text.clone();
    let Some(&last) = rows.last() else {
        return "gone";
    };
    let lower_opt = if re(r"^ ↳ ").is_match(&text(last)) {
        rows.get(rows.len().saturating_sub(2)).copied()
    } else {
        Some(last)
    };
    let Some(lower) = lower_opt else {
        return "gone";
    };
    if !pl_rule(&text(lower)) {
        return "gone";
    }
    let Some(upper) = rows
        .iter()
        .copied()
        .rfind(|&i| i < lower && pl_rule(&text(i)))
    else {
        return "gone";
    };
    if lower - upper < 2 {
        return "gone";
    }
    let inner: Vec<usize> = ((upper + 1)..lower).collect();
    if !re(r"^ [>$](?: |$)").is_match(&text(inner[0]))
        || inner[1..]
            .iter()
            .any(|&i| !(re(r"^ {3}").is_match(&text(i)) || text(i).is_empty()))
    {
        return "gone";
    }
    if inner.len() == 1 && text(inner[0]).trim().chars().count() == 1 {
        return "ready";
    }
    for &index in &inner {
        push_span(spans, index, 3);
        for cell in cells_from(&screen.rows[index], 3) {
            typed.push(if cell.inverse {
                Cell {
                    inverse: false,
                    ..cell
                }
            } else {
                cell
            });
        }
    }
    "draft"
}

/// Pi recognizer (JS `piInputRow`): stock footers first, powerline fallback.
pub fn pi_input_row(screen: &Screen, typed: &mut Vec<Cell>, spans: &mut Vec<Span>) -> &'static str {
    let stock = pi_stock_input_row(screen, typed, spans);
    if stock == "gone" {
        pi_powerline_input_row(screen, typed, spans)
    } else {
        stock
    }
}

fn agy_box_is_placeholder(screen: &Screen, box_rows: &[usize]) -> bool {
    let first_text = &screen.rows[box_rows[0]].text;
    let prompt_col = first_text
        .chars()
        .position(|c| c == '>')
        .map(|p| p + 1)
        .unwrap_or(0);
    let mut cells = cells_from(&screen.rows[box_rows[0]], prompt_col);
    for &idx in box_rows.iter().skip(1) {
        cells.extend(screen.rows[idx].cells.iter().cloned());
    }
    let visible: Vec<Cell> = cells
        .into_iter()
        .filter(|c| !c.ch.is_whitespace())
        .collect();
    if visible.is_empty() {
        return false;
    }
    let typed_like = visible
        .iter()
        .any(|c| c.fg_default && !c.dim && !c.italic && !c.inverse);
    if !typed_like {
        return true;
    }
    let colorless = screen
        .rows
        .iter()
        .all(|row| row.cells.iter().all(|c| c.fg_default && !c.dim));
    if !colorless {
        return false;
    }
    let mut content = take_chars(first_text, prompt_col);
    for &idx in box_rows.iter().skip(1) {
        content.push('\n');
        content.push_str(&screen.rows[idx].text);
    }
    matches_plain_placeholder(&content)
}

/// Agy recognizer (JS `agyInputRow`): bottom rule pair with `>` box line;
/// dark placeholder boxes are `ready`, never drafts.
pub fn agy_input_row(
    screen: &Screen,
    _typed: &mut Vec<Cell>,
    spans: &mut Vec<Span>,
) -> &'static str {
    let rows = filled(screen);
    let text = |i: usize| screen.rows[i].text.clone();
    let rules: Vec<usize> = rows
        .iter()
        .copied()
        .filter(|&i| re(r"^─{10,}$").is_match(&text(i)))
        .collect();
    let mut position = rules.len();
    while position >= 2 {
        position -= 1;
        let upper = rules[position - 1];
        let lower = rules[position];
        let box_rows: Vec<usize> = rows
            .iter()
            .copied()
            .filter(|&i| i > upper && i < lower)
            .collect();
        if box_rows.is_empty()
            || !text(box_rows[0]).starts_with('>')
            || !box_rows[1..].iter().all(|&i| text(i).starts_with("  "))
        {
            continue;
        }
        if text(box_rows[0]).trim() != ">" || box_rows.len() > 1 {
            if agy_box_is_placeholder(screen, &box_rows) {
                return "ready";
            }
            let col = text(box_rows[0])
                .chars()
                .position(|c| c == '>')
                .map(|p| p + 1)
                .unwrap_or(0);
            push_span(spans, box_rows[0], col);
            for &idx in box_rows.iter().skip(1) {
                push_span(spans, idx, 0);
            }
            return "draft";
        }
        let after: Vec<usize> = rows.iter().copied().filter(|&i| i > lower).collect();
        return if after.len() == 1 && text(after[0]).contains("? for shortcuts") {
            "ready"
        } else {
            "covered"
        };
    }
    "gone"
}

const BOX_MAX_ROWS: usize = 8;

fn box_row(
    screen: &Screen,
    mark: &regex::Regex,
    above: &regex::Regex,
    below: &regex::Regex,
    typed: &mut Vec<Cell>,
    spans: &mut Vec<Span>,
) -> &'static str {
    let rows = filled(screen);
    let text = |i: usize| screen.rows[i].text.clone();
    let mut position = rows.len();
    while position >= 2 {
        position -= 1;
        let index = rows[position];
        let row_text = text(index);
        let Some(found) = mark.find(&row_text) else {
            continue;
        };
        if !above.is_match(&text(rows[position - 1])) {
            continue;
        }
        let window: Vec<usize> = rows
            .iter()
            .copied()
            .skip(position + 1)
            .take(BOX_MAX_ROWS)
            .collect();
        let Some(end_rel) = window.iter().position(|&i| below.is_match(&text(i))) else {
            return "gone";
        };
        let found_chars = char_len(found.as_str());
        let mut cells = cells_from(&screen.rows[index], found_chars);
        for &i in window.iter().take(end_rel) {
            cells.extend(screen.rows[i].cells.iter().cloned());
        }
        let cells: Vec<Cell> = cells.into_iter().filter(|c| c.ch != '│').collect();
        if cells.iter().all(blank) {
            return "ready";
        }
        typed.extend(cells);
        push_span(spans, index, found_chars);
        for &i in window.iter().take(end_rel) {
            push_span(spans, i, if text(i).starts_with("│ ") { 2 } else { 0 });
        }
        return "draft";
    }
    "gone"
}

/// Kimi recognizer (JS `kimiInputRow`): rounded box with `│ > ` prompt.
pub fn kimi_input_row(
    screen: &Screen,
    typed: &mut Vec<Cell>,
    spans: &mut Vec<Span>,
) -> &'static str {
    box_row(
        screen,
        &re(r"^\s*│ > ?"),
        &re(r"^\s*╭─+╮$"),
        &re(r"^\s*╰─+╯$"),
        typed,
        spans,
    )
}

/// OpenCode recognizer (JS `opencodeInputRow`): last `┃` row; blank/dim
/// content is `ready` (rotating placeholders never count as drafts).
pub fn opencode_input_row(
    screen: &Screen,
    typed: &mut Vec<Cell>,
    spans: &mut Vec<Span>,
) -> &'static str {
    let rows = filled(screen);
    let mut position = rows.len();
    while position > 0 {
        position -= 1;
        let index = rows[position];
        let row = &screen.rows[index];
        if !re(r"^┃(?: |$)").is_match(&row.text) {
            continue;
        }
        let content = cells_from(row, 2);
        if content.iter().all(|c| blank(c) || c.dim) {
            return "ready";
        }
        typed.extend(content);
        push_span(spans, index, 2);
        return "draft";
    }
    "gone"
}

#[derive(Clone)]
enum RecognizerKind {
    Claude,
    Codex,
    Pi,
    Agy,
    Kimi,
    Opencode,
    Config(regex::Regex),
}

fn config_recognizer(engine: &str) -> Option<regex::Regex> {
    let glyphs = crate::input::lib::engine_glyphs(engine);
    if glyphs.is_empty() {
        return None;
    }
    let marks: Vec<String> = glyphs
        .iter()
        .map(|g| {
            let mut out = String::new();
            for ch in g.chars() {
                if matches!(
                    ch,
                    '.' | '*'
                        | '+'
                        | '?'
                        | '^'
                        | '$'
                        | '{'
                        | '}'
                        | '('
                        | ')'
                        | '|'
                        | '['
                        | ']'
                        | '\\'
                ) {
                    out.push('\\');
                }
                out.push(ch);
            }
            out
        })
        .collect();
    regex::Regex::new(&format!(r"^\s*(?:{})(?: |$)", marks.join("|"))).ok()
}

fn config_input_row(
    screen: &Screen,
    typed: &mut Vec<Cell>,
    spans: &mut Vec<Span>,
    mark_re: &regex::Regex,
) -> &'static str {
    let rows = filled(screen);
    let mut position = rows.len();
    while position > 0 {
        position -= 1;
        let index = rows[position];
        let Some(found) = mark_re.find(&screen.rows[index].text) else {
            continue;
        };
        let col = char_len(found.as_str());
        let content = cells_from(&screen.rows[index], col);
        if content.iter().all(|c| blank(c) || c.dim) {
            return "ready";
        }
        typed.extend(content);
        push_span(spans, index, col);
        return "draft";
    }
    "gone"
}

fn resolve_recognizer(engine: &str) -> Option<RecognizerKind> {
    match engine {
        "claude" => Some(RecognizerKind::Claude),
        "codex" => Some(RecognizerKind::Codex),
        "pi" => Some(RecognizerKind::Pi),
        "agy" => Some(RecognizerKind::Agy),
        "kimi" => Some(RecognizerKind::Kimi),
        "opencode" => Some(RecognizerKind::Opencode),
        other => config_recognizer(other).map(RecognizerKind::Config),
    }
}

fn run_recognizer(
    kind: &RecognizerKind,
    screen: &Screen,
    typed: &mut Vec<Cell>,
    spans: &mut Vec<Span>,
) -> &'static str {
    match kind {
        RecognizerKind::Claude => claude_input_row(screen, typed, spans),
        RecognizerKind::Codex => codex_input_row(screen, typed, spans),
        RecognizerKind::Pi => pi_input_row(screen, typed, spans),
        RecognizerKind::Agy => agy_input_row(screen, typed, spans),
        RecognizerKind::Kimi => kimi_input_row(screen, typed, spans),
        RecognizerKind::Opencode => opencode_input_row(screen, typed, spans),
        RecognizerKind::Config(mark_re) => config_input_row(screen, typed, spans, mark_re),
    }
}

fn normalize_engine(engine: &str) -> String {
    let key = engine.trim().to_lowercase();
    match key.as_str() {
        "claude-code" => "claude".to_string(),
        "kimi-code" => "kimi".to_string(),
        "antigravity" => "agy".to_string(),
        "omp" => "pi".to_string(),
        other => other.to_string(),
    }
}

fn has_typed_evidence(engine: &str, typed_cells: &[Cell]) -> bool {
    if !matches!(engine, "codex" | "pi" | "kimi") {
        return false;
    }
    typed_cells.iter().any(|cell| {
        !cell.ch.is_whitespace()
            && !cell.ch.is_control()
            && !cell.dim
            && !cell.italic
            && !cell.inverse
            && cell.fg_default
    })
}

fn spans_to_text(screen: &Screen, spans: &[Span]) -> String {
    if spans.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = Vec::new();
    for span in spans {
        let Some(row) = screen.rows.get(span.row) else {
            continue;
        };
        let line = take_chars(&row.text, span.col);
        lines.push(line.replace('│', "").trim().to_string());
    }
    lines
        .join("\n")
        .trim()
        .chars()
        .take(DRAFT_MAX_CHARS)
        .collect()
}

// ---------------------------------------------------------------------------
// Plain-text fallback (pty-lock extract family)
// ---------------------------------------------------------------------------

fn plain_prompt_re(engine: &str) -> Option<regex::Regex> {
    let p = match engine {
        "pi" | "agy" => r"^\s*>\s*(.*)$",
        "kimi" => r"^\s*│\s*>\s*(.*?)\s*│?\s*$",
        "codex" => r"^\s*›\s*(.*)$",
        "claude" => r"^\s*❯\s*(.*)$",
        "opencode" => r"^\s*┃\s?(.*?)\s*$",
        _ => return None,
    };
    regex::Regex::new(p).ok()
}

fn plain_placeholder_res() -> Vec<regex::Regex> {
    [
        r"^ask codex to do anything$",
        r"^type your message$",
        r"^send a message$",
        r"^enter a prompt$",
        r"^ask anything$",
        r"^ask anything[,…].*$",
        r"^auto mode: plan$",
        r"^auto mode:[^\n]*\(shift\+tab to cycle\)$",
        r"^已终止$",
    ]
    .iter()
    .map(|p| re(p))
    .collect()
}

fn matches_plain_placeholder(text: &str) -> bool {
    let norm = text
        .replace('\r', "")
        .split('\n')
        .map(|line| line.trim().to_lowercase())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    if norm.is_empty() {
        return false;
    }
    plain_placeholder_res().iter().any(|re| re.is_match(&norm))
}

const PLAIN_SYSTEM_PREFIXES: &[&str] = &["[from:", "# 🔄", "[会话新生]", "[强制重生]"];
const PLAIN_SCAN_WINDOW: usize = 24;

/// Plain tail-stop oracle (JS `isPlainTailStopLine`, I-337 linear rule split).
pub fn is_plain_tail_stop_line(line: &str) -> bool {
    let text_re = re(
        r"(?i)↳|never ask|esc to cancel|\? for shortcuts|ctrl\+|context:|auto ·|worked for|^\s*[╰╯]",
    );
    if text_re.is_match(line) {
        return true;
    }
    let all_rule = !line.is_empty()
        && line
            .chars()
            .all(|c| matches!(c, '─' | '━' | '═') || c.is_whitespace());
    all_rule && line.chars().any(|c| matches!(c, '─' | '━' | '═'))
}

/// `recognize_input_row` outcome (JS `{ state, draftText, typed, mode }`).
#[derive(Debug, Clone, PartialEq)]
pub struct InputRowResult {
    /// `ready|covered|draft|gone|unknown`.
    pub state: String,
    /// Extracted draft text (draft state only).
    pub draft_text: String,
    /// Positive typed evidence (styled reporting engines only).
    pub typed: bool,
    /// `styled` or `plain`.
    pub mode: String,
}

fn recognize_plain_row(engine: &str, plain: &str) -> InputRowResult {
    let ready = || InputRowResult {
        state: "ready".into(),
        draft_text: String::new(),
        typed: false,
        mode: "plain".into(),
    };
    let gone = || InputRowResult {
        state: "gone".into(),
        draft_text: String::new(),
        typed: false,
        mode: "plain".into(),
    };
    let Some(prompt_re) = plain_prompt_re(engine) else {
        return gone();
    };
    let lines: Vec<String> = plain.split('\n').map(str::to_string).collect();
    let mut window: Vec<usize> = Vec::new();
    let mut i = lines.len();
    while i > 0 && window.len() < PLAIN_SCAN_WINDOW {
        i -= 1;
        if !lines[i].trim().is_empty() {
            window.push(i);
        }
    }
    let status_re = re(r"^[┃│▎▌❯›]?\s*(?:Build|Plan)(?:\s+auto)?\s+·\s");
    let mut prompt_idx: i64 = -1;
    let mut first_line = String::new();
    for &idx in &window {
        let Some(caps) = prompt_re.captures(&lines[idx]) else {
            continue;
        };
        let content = caps
            .get(1)
            .map(|g| g.as_str().trim().to_string())
            .unwrap_or_default();
        if content.is_empty() || re(r"^[─━═│╭╮\s]+$").is_match(&content) {
            return ready();
        }
        if engine == "opencode" && status_re.is_match(&content) {
            continue;
        }
        prompt_idx = idx as i64;
        first_line = content;
        break;
    }
    if prompt_idx < 0 {
        return gone();
    }
    if re(r#"^Try "[^"]+"$"#).is_match(&first_line) || re(r"^\d+\.\s").is_match(&first_line) {
        return ready();
    }
    if matches_plain_placeholder(&first_line) {
        return ready();
    }
    if PLAIN_SYSTEM_PREFIXES
        .iter()
        .any(|p| first_line.starts_with(p))
    {
        return ready();
    }
    if first_line.replace(['█', '▌'], "").trim().is_empty() {
        return ready();
    }
    let mut parts: Vec<String> = vec![first_line];
    let mut j = prompt_idx as usize + 1;
    while j < lines.len() {
        let raw = &lines[j];
        let t = raw.trim_start();
        let t = t.strip_prefix('│').unwrap_or(t);
        let t2 = t.trim_end();
        let bare = t2.strip_suffix('│').unwrap_or(t2).trim().to_string();
        if is_plain_tail_stop_line(&bare) {
            break;
        }
        if engine == "opencode" && status_re.is_match(&bare) {
            break;
        }
        if re(r"^ {2}\S.*\s·\s").is_match(raw) {
            break;
        }
        parts.push(bare);
        if parts.join("\n").chars().count() >= DRAFT_MAX_CHARS {
            break;
        }
        j += 1;
    }
    let draft: String = parts
        .join("\n")
        .trim()
        .chars()
        .take(DRAFT_MAX_CHARS)
        .collect();
    if draft.is_empty() || matches_plain_placeholder(&draft) {
        return ready();
    }
    if PLAIN_SYSTEM_PREFIXES.iter().any(|p| draft.starts_with(p)) {
        return ready();
    }
    InputRowResult {
        state: "draft".into(),
        draft_text: draft,
        typed: false,
        mode: "plain".into(),
    }
}

/// D4 entry (JS `recognizeInputRow`): non-empty ANSI ⇒ styled recognizers;
/// otherwise the plain safe fallback. Blank styled screens and unknown
/// engines (without configured glyphs) are `unknown`; plain misses are `gone`.
pub fn recognize_input_row(
    engine: &str,
    ansi_text: Option<&str>,
    plain_text: &str,
) -> InputRowResult {
    let e = normalize_engine(engine);
    let ansi = ansi_text.filter(|t| !t.is_empty());
    if let Some(ansi) = ansi {
        let screen = screen_from_ansi(ansi);
        if screen.rows.iter().all(|r| r.text.trim().is_empty()) {
            return InputRowResult {
                state: "unknown".into(),
                draft_text: String::new(),
                typed: false,
                mode: "styled".into(),
            };
        }
        let Some(kind) = resolve_recognizer(&e) else {
            return InputRowResult {
                state: "unknown".into(),
                draft_text: String::new(),
                typed: false,
                mode: "styled".into(),
            };
        };
        let mut typed: Vec<Cell> = Vec::new();
        let mut spans: Vec<Span> = Vec::new();
        let state = run_recognizer(&kind, &screen, &mut typed, &mut spans);
        let typed_flag = state == "draft" && has_typed_evidence(&e, &typed);
        return InputRowResult {
            state: state.to_string(),
            draft_text: if state == "draft" {
                spans_to_text(&screen, &spans)
            } else {
                String::new()
            },
            typed: typed_flag,
            mode: "styled".into(),
        };
    }
    recognize_plain_row(&e, plain_text)
}

/// Fold-marker oracle (JS `matchesFoldMarkers`): draft contains any
/// configured `mail.foldMarkers` prefix ⇒ unrecoverable fold (hold).
pub fn matches_fold_markers(fold_markers: &[String], draft_text: &str) -> bool {
    let markers: Vec<&String> = fold_markers.iter().filter(|m| !m.is_empty()).collect();
    if draft_text.is_empty() || markers.is_empty() {
        return false;
    }
    markers.iter().any(|m| draft_text.contains(m.as_str()))
}
