//! OpenCode v2 TUI skill autocomplete detection and attachment state machine (`server/opencode-skill-attach.ts`).

use crate::error::ReaderError;
use crate::js_blank::{is_js_whitespace, js_trim, js_trim_end};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::OnceLock;

/// The key that accepted the selected autocomplete row in OpenCode 2.0.32 recordings.
pub const OPENCODE_SKILL_ACCEPT_KEY: &str = "Tab";
/// Max wait in ms for the autocomplete row to appear.
pub const OPENCODE_SKILL_ROW_WAIT_MS: u64 = 2_000;
/// Max wait in ms for Tab acceptance to settle.
pub const OPENCODE_SKILL_ACCEPT_WAIT_MS: u64 = 1_000;
const ROW_POLL_MS: u64 = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cell {
    ch: char,
    bg: String,
    fg: String,
    bold: bool,
}

/// Computes terminal display column width matching `Bun.stringWidth` for box/CJK/emoji/combining characters.
#[must_use]
pub fn display_width(s: &str) -> usize {
    let mut width = 0usize;
    for ch in s.chars() {
        width += char_display_width(ch);
    }
    width
}

fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if cp == 0 || cp < 0x20 || (0x7f..0xa0).contains(&cp) {
        return 0;
    }
    // Zero-width / combining marks / variation selectors / ZWJ
    if matches!(
        cp,
        0x0300..=0x036f
            | 0x1ab0..=0x1aff
            | 0x1dc0..=0x1dff
            | 0x200b..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x206f
            | 0x20d0..=0x20ff
            | 0xfe00..=0xfe0f
            | 0xfe20..=0xfe2f
            | 0xfeff
            | 0xe0100..=0xe01ef
    ) {
        return 0;
    }
    // East Asian Wide / Fullwidth & common emoji blocks
    if matches!(
        cp,
        0x1100..=0x115f
            | 0x231a..=0x231b
            | 0x2329..=0x232a
            | 0x23e9..=0x23ec
            | 0x23f0
            | 0x23f3
            | 0x25fd..=0x25fe
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267f
            | 0x2693
            | 0x26a1
            | 0x26aa..=0x26ab
            | 0x26bd..=0x26be
            | 0x26c4..=0x26c5
            | 0x26ce
            | 0x26d4
            | 0x26ea
            | 0x26f2..=0x26f3
            | 0x26f5
            | 0x26fa
            | 0x26fd
            | 0x2705
            | 0x270a..=0x270b
            | 0x2728
            | 0x274c
            | 0x274e
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27b0
            | 0x27bf
            | 0x2b1b..=0x2b1c
            | 0x2b50
            | 0x2b55
            | 0x2e80..=0x303e
            | 0x3040..=0x33ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0xa4cf
            | 0xa960..=0xa97f
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe10..=0xfe19
            | 0xfe30..=0xfe6f
            | 0xff00..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f004
            | 0x1f0cf
            | 0x1f18e
            | 0x1f191..=0x1f19a
            | 0x1f200..=0x1f251
            | 0x1f300..=0x1f64f
            | 0x1f680..=0x1f6ff
            | 0x1f900..=0x1f9ff
            | 0x1fa70..=0x1faff
            | 0x20000..=0x3fffd
    ) {
        return 2;
    }
    1
}

fn cells(line: &str) -> Vec<Cell> {
    static SGR_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static OTHER_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let sgr_re = SGR_RE
        .get_or_init(|| Regex::new(r"^\x1b\[([0-9;:]*)m").ok())
        .as_ref();
    let other_re = OTHER_RE
        .get_or_init(|| Regex::new(r"^\x1b(?:\[[0-9;:?]*[A-Za-z]|\][^\x07]*\x07|.)").ok())
        .as_ref();

    let mut out = Vec::new();
    let mut bg = "default".to_string();
    let mut fg = "default".to_string();
    let mut bold = false;
    let bytes = line.as_bytes();
    let mut at = 0usize;

    while at < bytes.len() {
        if bytes[at] == 0x1b {
            let slice = &line[at..];
            if let Some(caps) = sgr_re.and_then(|re| re.captures(slice)) {
                let raw = caps.get(1).map_or("", |m| m.as_str());
                let codes: Vec<i32> = if raw.is_empty() {
                    vec![0]
                } else {
                    raw.split([';', ':'])
                        .map(|p| p.parse::<i32>().unwrap_or(-1))
                        .collect()
                };
                let mut i = 0usize;
                while i < codes.len() {
                    let code = codes[i];
                    if code == 0 {
                        bg = "default".to_string();
                        fg = "default".to_string();
                        bold = false;
                    } else if code == 1 {
                        bold = true;
                    } else if code == 22 {
                        bold = false;
                    } else if code == 49 {
                        bg = "default".to_string();
                    } else if code == 39 {
                        fg = "default".to_string();
                    } else if (30..=37).contains(&code) || (90..=97).contains(&code) {
                        fg = code.to_string();
                    } else if (40..=47).contains(&code) || (100..=107).contains(&code) {
                        bg = code.to_string();
                    } else if (code == 38 || code == 48) && codes.get(i + 1) == Some(&2) {
                        let color = codes
                            .get(i + 2..codes.len().min(i + 5))
                            .unwrap_or(&[])
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(",");
                        if code == 48 {
                            bg = color;
                        } else {
                            fg = color;
                        }
                        i += 4;
                    } else if (code == 38 || code == 48) && codes.get(i + 1) == Some(&5) {
                        let c2 = codes
                            .get(i + 2)
                            .map_or_else(|| "undefined".to_string(), ToString::to_string);
                        let color = format!("5:{c2}");
                        if code == 48 {
                            bg = color;
                        } else {
                            fg = color;
                        }
                        i += 2;
                    }
                    i += 1;
                }
                at += caps.get(0).map_or(1, |m| m.len());
                continue;
            }
            if let Some(m) = other_re.and_then(|re| re.find(slice)) {
                at += m.len();
            } else {
                at += 1;
            }
            continue;
        }
        if let Some(ch) = line[at..].chars().next() {
            out.push(Cell {
                ch,
                bg: bg.clone(),
                fg: fg.clone(),
                bold,
            });
            at += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn text_of(line: &[Cell]) -> String {
    let raw: String = line.iter().map(|c| c.ch).collect();
    js_trim_end(&raw).to_string()
}

fn box_row_match(line: &str) -> Option<(&str, &str)> {
    let indent_len = line.bytes().take_while(|&b| b == b' ').count();
    let indent = &line[..indent_len];
    let rest = line[indent_len..].strip_prefix("┃ ")?;
    let inner = rest.strip_suffix(" ┃")?;
    Some((indent, inner))
}

fn is_filled_with_indent(line: &str, indent: &str) -> bool {
    let Some(rest) = line.strip_prefix(indent).and_then(|s| s.strip_prefix('┃')) else {
        return false;
    };
    let spaces = rest.bytes().take_while(|&b| b == b' ').count();
    if spaces == 0 {
        return false;
    }
    rest[spaces..]
        .chars()
        .next()
        .is_some_and(|ch| !is_js_whitespace(ch))
}

fn matches_input_end(line: &str, indent: &str, id: &str) -> bool {
    let Some(rest) = line.strip_prefix(indent).and_then(|s| s.strip_prefix('┃')) else {
        return false;
    };
    let spaces = rest.bytes().take_while(|&b| b == b' ').count();
    if spaces == 0 {
        return false;
    }
    let body = &rest[spaces..];
    let needle = format!("@{id}");
    if body == needle {
        return true;
    }
    body.strip_suffix(&needle)
        .is_some_and(|prefix| prefix.ends_with(' '))
}

fn is_bottom_edge(line: &str, indent: &str) -> bool {
    let Some(rest) = line.strip_prefix(indent).and_then(|s| s.strip_prefix('╹')) else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c == '▀')
}

fn strip_leading_bar(line: &str) -> &str {
    let after_spaces = line.trim_start_matches(' ');
    if let Some(rest) = after_spaces.strip_prefix('┃') {
        rest.trim_start_matches(' ')
    } else {
        line
    }
}

fn remove_js_ws(s: &str) -> String {
    s.chars().filter(|&c| !is_js_whitespace(c)).collect()
}

fn extract_at_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let (byte_idx, ch) = chars[i];
        let at_boundary = i == 0 || is_js_whitespace(chars[i - 1].1);
        if at_boundary && ch == '@' {
            let start = byte_idx + 1;
            let mut j = i + 1;
            while j < chars.len() && !is_js_whitespace(chars[j].1) {
                j += 1;
            }
            let end = if j < chars.len() {
                chars[j].0
            } else {
                text.len()
            };
            if end > start {
                tokens.push(text[start..end].to_string());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    tokens
}

struct AutocompleteBox {
    rows: Vec<Vec<Cell>>,
    panel: String,
    agent: String,
    input_fg: String,
    input_prefix: String,
    input_tokens: Vec<String>,
}

fn autocomplete(screen: &str, id: &str) -> Option<AutocompleteBox> {
    let all: Vec<Vec<Cell>> = screen
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .map(cells)
        .collect();
    let lines: Vec<String> = all.iter().map(|r| text_of(r)).collect();

    let first = lines
        .iter()
        .position(|line| box_row_match(line).is_some())?;
    let (indent, _) = box_row_match(&lines[first])?;
    let indent = indent.to_string();
    let width = display_width(&lines[first]);

    let mut at = first + 1;
    while at < lines.len()
        && box_row_match(&lines[at]).is_some_and(|(ind, _)| ind == indent)
        && display_width(&lines[at]) == width
    {
        at += 1;
    }
    if at < lines.len() && box_row_match(&lines[at]).is_some() {
        return None;
    }
    let rows = all[first..at].to_vec();
    let bare = format!("{indent}┃");
    if lines.get(at).map(String::as_str) != Some(bare.as_str()) {
        return None;
    }
    at += 1;
    let input = at;
    let suffix = format!("@{id}");
    while at < lines.len()
        && is_filled_with_indent(&lines[at], &indent)
        && !lines[at].ends_with(&suffix)
    {
        at += 1;
    }
    if at >= lines.len() || !matches_input_end(&lines[at], &indent, id) || at - input > 8 {
        return None;
    }
    let panel = all[at]
        .get(indent.len() + 1)
        .map_or_else(|| "default".to_string(), |c| c.bg.clone());
    let input_fg = all[at]
        .iter()
        .rfind(|c| !is_js_whitespace(c.ch))
        .map(|c| c.fg.clone())?;
    let input_text = lines[input..=at]
        .iter()
        .map(|l| strip_leading_bar(l))
        .collect::<Vec<_>>()
        .join(" ");
    let last_at = input_text.rfind(&suffix).unwrap_or(0);
    let input_prefix = remove_js_ws(&input_text[..last_at]);
    let input_tokens = extract_at_tokens(&input_text);
    at += 1;

    let bottom = lines.get(at + 2).map_or("", String::as_str);
    if lines.get(at).map(String::as_str) != Some(bare.as_str())
        || !lines
            .get(at + 1)
            .is_some_and(|l| is_filled_with_indent(l, &indent))
        || !is_bottom_edge(bottom, &indent)
        || display_width(bottom) != width
    {
        return None;
    }
    let agent = lines.get(at + 1).cloned().unwrap_or_default();
    Some(AutocompleteBox {
        rows,
        panel,
        agent,
        input_fg,
        input_prefix,
        input_tokens,
    })
}

/// Checks whether `@id`'s skill row is the uniquely selected row in OpenCode's autocomplete (`skillRowSelected`).
#[must_use]
pub fn skill_row_selected(screen: &str, id: &str) -> bool {
    let Some(box_info) = autocomplete(screen, id) else {
        return false;
    };
    let escaped = regex::escape(id);
    let Ok(skill_row_re) = Regex::new(&format!(r"^@{escaped}(?: .*\S)?\s{{2,}}skill$")) else {
        return false;
    };
    let first_text = text_of(&box_info.rows[0]);
    let Some(indent) = first_text.chars().position(|c| c == '┃') else {
        return false;
    };
    let target = box_info.rows.iter().position(|row| {
        let txt = text_of(row);
        box_row_match(&txt).is_some_and(|(_, inner)| skill_row_re.is_match(inner))
    });
    let Some(target_idx) = target else {
        return false;
    };
    if box_info.rows.len() == 1 {
        return true;
    }
    let selected: Vec<usize> = box_info
        .rows
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| {
            let bg = row
                .get(indent + 2)
                .map_or(box_info.panel.as_str(), |c| c.bg.as_str());
            (bg != box_info.panel).then_some(idx)
        })
        .collect();
    selected.len() == 1 && selected[0] == target_idx
}

fn agent_name(line: &str) -> Option<String> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| Regex::new(r"^ *┃ +(.+?)\s+·(?:\s|$)").ok())
        .as_ref()?;
    let raw = re.captures(line)?.get(1)?.as_str();
    let trimmed = js_trim(raw);
    let mut out = String::with_capacity(trimmed.len());
    let mut in_ws = false;
    for ch in trimmed.chars() {
        if is_js_whitespace(ch) {
            in_ws = true;
        } else {
            if in_ws {
                out.push(' ');
                in_ws = false;
            }
            out.push(ch);
        }
    }
    Some(out)
}

#[derive(Debug, Clone)]
struct PromptState {
    agent: Option<String>,
    attached: bool,
    space: bool,
    token: Option<String>,
    prefix: Option<String>,
}

fn find_last_at_token(line: &str) -> Option<(usize, &str)> {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut last: Option<(usize, &str)> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let (byte_idx, ch) = chars[i];
        let at_start = i == 0 || is_js_whitespace(chars[i - 1].1);
        if at_start && ch == '@' {
            let mut j = i + 1;
            while j < chars.len() && !is_js_whitespace(chars[j].1) {
                j += 1;
            }
            let end = if j < chars.len() {
                chars[j].0
            } else {
                line.len()
            };
            if end > byte_idx + 1 {
                last = Some((byte_idx, &line[byte_idx..end]));
            }
            i = j;
        } else {
            i += 1;
        }
    }
    last
}

fn prompt_state(screen: &str, id: &str, input_fg: Option<&str>) -> Option<PromptState> {
    let all: Vec<Vec<Cell>> = screen
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .map(cells)
        .collect();
    let lines: Vec<String> = all.iter().map(|r| text_of(r)).collect();

    static BOTTOM_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FILLED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static ROW_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static TAIL_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let bottom_re = BOTTOM_RE
        .get_or_init(|| Regex::new(r"^ *╹▀+$").ok())
        .as_ref()?;
    let filled_re = FILLED_RE
        .get_or_init(|| Regex::new(r"^ *┃ +\S").ok())
        .as_ref()?;
    let row_re = ROW_RE.get_or_init(|| Regex::new(r"^ *┃ ").ok()).as_ref()?;
    let tail_re = TAIL_RE
        .get_or_init(|| Regex::new(r"^ *┃ +(\S+)").ok())
        .as_ref()?;

    let bottom = lines.iter().rposition(|l| bottom_re.is_match(l))?;
    if bottom < 3 || !filled_re.is_match(&lines[bottom - 1]) {
        return None;
    }
    let agent = agent_name(&lines[bottom - 1]);
    let indent = lines[bottom].chars().position(|c| c == '╹')?;
    let bare = format!("{}┃", " ".repeat(indent));
    if lines[bottom - 2] != bare {
        return None;
    }
    let top = lines[..=bottom - 3].iter().rposition(|l| l == &bare)?;

    for index in (top + 1..=bottom - 3).rev() {
        if !row_re.is_match(&lines[index]) {
            continue;
        }
        let Some((token_byte_start, token)) = find_last_at_token(&lines[index]) else {
            continue;
        };
        let prefix = &lines[index][..token_byte_start];
        let start = prefix.chars().count();
        let width = token.chars().count();
        let row_cells = &all[index];
        let token_cells = row_cells
            .get(start..row_cells.len().min(start + width))
            .unwrap_or(&[]);
        let next = row_cells.get(start + width);
        let padding_fg = row_cells.get(indent + 1).map(|c| c.fg.as_str());
        let normal_fg = input_fg.or_else(|| {
            next.and_then(|c| {
                (c.ch == ' ' && Some(c.fg.as_str()) != padding_fg).then_some(c.fg.as_str())
            })
        });
        let row_ends = next.is_none_or(|c| c.ch == ' ' && Some(c.fg.as_str()) == padding_fg);
        let tail = if row_ends && index + 1 < bottom - 2 {
            tail_re
                .captures(&lines[index + 1])
                .and_then(|c| c.get(1))
                .map(|m| m.as_str())
        } else {
            None
        };
        let expected_token = format!("@{id}");
        let all_bold = !token_cells.is_empty() && token_cells.iter().all(|c| c.bold);
        let all_colored = normal_fg.is_some_and(|nfg| {
            !token_cells.is_empty()
                && token_cells
                    .iter()
                    .all(|c| c.fg != "default" && c.fg == token_cells[0].fg && c.fg != nfg)
        });
        let attached = tail.is_none()
            && token == expected_token
            && token_cells.len() == width
            && (all_bold || all_colored);
        let space = next.is_some_and(|c| {
            c.ch == ' '
                && normal_fg.is_some_and(|nfg| c.fg == nfg)
                && Some(c.fg.as_str()) != padding_fg
        });

        let mut prefix_lines: Vec<&str> = lines[top + 1..index]
            .iter()
            .map(|l| strip_leading_bar(l))
            .collect();
        prefix_lines.push(strip_leading_bar(prefix));
        let joined_prefix = remove_js_ws(&prefix_lines.join(" "));
        let full_token = format!("{token}{}", tail.unwrap_or(""));
        return Some(PromptState {
            agent,
            attached,
            space,
            token: Some(full_token[1..].to_string()),
            prefix: Some(joined_prefix),
        });
    }

    Some(PromptState {
        agent,
        attached: false,
        space: false,
        token: None,
        prefix: None,
    })
}

/// Checks whether `@id` was accepted into the prompt with a closed autocomplete and same agent (`skillAccepted`).
#[must_use]
pub fn skill_accepted(screen: &str, id: &str, agent: &str, input_fg: Option<&str>) -> bool {
    if autocomplete(screen, id).is_some() {
        return false;
    }
    let Some(state) = prompt_state(screen, id, input_fg) else {
        return false;
    };
    let before = agent_name(agent);
    state.attached && (state.agent.is_none() || before.is_none() || state.agent == before)
}

/// Extracts unique known `@skill` tokens in order of first appearance (`skillTokens`).
#[must_use]
pub fn skill_tokens(text: &str, skills: &[&str]) -> Vec<String> {
    let known: HashSet<&str> = skills.iter().copied().collect();
    let mut found = Vec::new();
    for id in extract_at_tokens(text) {
        if known.contains(id.as_str()) && !found.contains(&id) {
            found.push(id);
        }
    }
    found
}

/// One piece emitted to the terminal prompt during [`type_with_skills`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PromptPiece {
    Typed { typed: String },
    Pasted { pasted: String },
}

/// Outcome returned by [`type_with_skills`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeWithSkillsResult {
    pub attached: Vec<String>,
    pub missed: Vec<String>,
    pub prompt: Vec<PromptPiece>,
}

/// Injectable terminal I/O boundary for [`type_with_skills`].
pub trait SkillAttachIo {
    /// Sends text to the pane (`paneSendText`).
    ///
    /// # Errors
    /// Returns an error if sending fails or is cancelled.
    fn send_text(
        &mut self,
        text: &str,
        allowed: &mut dyn FnMut() -> bool,
    ) -> Result<(), ReaderError>;
    /// Sends key names to the pane (`paneSendKeys`).
    ///
    /// # Errors
    /// Returns an error if sending fails or is cancelled.
    fn send_keys(
        &mut self,
        keys: &[&str],
        allowed: &mut dyn FnMut() -> bool,
    ) -> Result<(), ReaderError>;
    /// Reads the current ANSI visible screen.
    ///
    /// # Errors
    /// Returns an error if reading fails.
    fn screen(&mut self) -> Result<String, ReaderError>;
    /// Waits `ms` milliseconds.
    fn wait(&mut self, ms: u64);
    /// Returns current monotonic timestamp in milliseconds.
    fn now(&self) -> u64;
}

fn bracketed_paste(text: &str) -> String {
    format!("\x1b[200~{text}\x1b[201~")
}

fn find_token_in_rest(rest: &str, id: &str) -> Option<(usize, usize, usize)> {
    // Matches `(^|\s)@<id>(?=\s|$)` returning (match_start, prefix_ws_len, match_end)
    let target = format!("@{id}");
    let chars: Vec<(usize, char)> = rest.char_indices().collect();
    for (idx, &(byte_pos, ch)) in chars.iter().enumerate() {
        let (match_start, ws_len) = if idx == 0 && ch == '@' {
            (0, 0)
        } else if is_js_whitespace(ch) && idx + 1 < chars.len() && chars[idx + 1].1 == '@' {
            (byte_pos, ch.len_utf8())
        } else {
            continue;
        };
        let at_pos = match_start + ws_len;
        if rest[at_pos..].starts_with(&target) {
            let after_pos = at_pos + target.len();
            let boundary_ok = after_pos == rest.len()
                || rest[after_pos..]
                    .chars()
                    .next()
                    .is_some_and(is_js_whitespace);
            if boundary_ok {
                return Some((match_start, ws_len, after_pos));
            }
        }
    }
    None
}

fn ends_with_at_mention(rest: &str) -> bool {
    let Some(last_at) = rest.rfind('@') else {
        return false;
    };
    let after = &rest[last_at + 1..];
    if after.is_empty() || after.chars().any(is_js_whitespace) {
        return false;
    }
    last_at == 0
        || rest[..last_at]
            .chars()
            .next_back()
            .is_some_and(is_js_whitespace)
}

/// Types `text` with each known `@id` skill routed through OpenCode's autocomplete (`typeWithSkills`).
///
/// # Errors
/// Returns [`ReaderError::Cancelled`] when `allowed()` becomes `false`, or
/// [`ReaderError::SubmitChanged`] if OpenCode attaches a different skill or switches agents on Tab.
pub fn type_with_skills<IO, FA, FR, FB>(
    text: &str,
    skills: &[&str],
    mut allowed: FA,
    io: &mut IO,
    mut revalidate: FR,
    mut before_key: FB,
) -> Result<TypeWithSkillsResult, ReaderError>
where
    IO: SkillAttachIo,
    FA: FnMut() -> bool,
    FR: FnMut() -> Result<(), ReaderError>,
    FB: FnMut(&str) -> Result<(), ReaderError>,
{
    let mut attached = Vec::new();
    let mut missed = Vec::new();
    let mut prompt = Vec::new();

    let tokens = skill_tokens(text, skills);
    let mut rest = text.to_string();
    let mut after_accept = false;

    for id in tokens {
        let Some((match_start, ws_len, match_end)) = find_token_in_rest(&rest, &id) else {
            continue;
        };
        let mut before = rest[..match_start + ws_len].to_string();
        if after_accept && let Some(stripped) = before.strip_prefix(' ') {
            before = stripped.to_string();
        }
        if !before.is_empty() {
            revalidate()?;
            if !allowed() {
                return Err(ReaderError::Cancelled(
                    "The message's sender may no longer type into this pane".to_string(),
                ));
            }
            io.send_text(&bracketed_paste(&before), &mut allowed)?;
            prompt.push(PromptPiece::Pasted { pasted: before });
        }
        rest = rest[match_end..].to_string();

        revalidate()?;
        if !allowed() {
            return Err(ReaderError::Cancelled(
                "The message's sender may no longer type into this pane".to_string(),
            ));
        }
        let typed_id = format!("@{id}");
        io.send_text(&typed_id, &mut allowed)?;

        let mut seen = false;
        let row_deadline = io.now().saturating_add(OPENCODE_SKILL_ROW_WAIT_MS);
        loop {
            let screen = io.screen()?;
            if skill_row_selected(&screen, &id) {
                seen = true;
                break;
            }
            if io.now() >= row_deadline {
                break;
            }
            io.wait(ROW_POLL_MS);
        }

        let mut accepted = false;
        let mut inserted_space = false;
        if seen {
            revalidate()?;
            if !allowed() {
                return Err(ReaderError::Cancelled(
                    "The message's sender may no longer type into this pane".to_string(),
                ));
            }
            let before_screen = io.screen()?;
            if let Some(box_info) = autocomplete(&before_screen, &id)
                && skill_row_selected(&before_screen, &id)
            {
                before_key(&before_screen)?;
                io.send_keys(&[OPENCODE_SKILL_ACCEPT_KEY], &mut allowed)?;
                let accept_deadline = io.now().saturating_add(OPENCODE_SKILL_ACCEPT_WAIT_MS);
                let from = agent_name(&box_info.agent);
                let mut last_agent: Option<String> = None;
                let mut switched: Option<String> = None;
                loop {
                    let screen = io.screen()?;
                    let late = io.now() >= accept_deadline;
                    let state = prompt_state(&screen, &id, Some(&box_info.input_fg));
                    if let Some(st) = state.as_ref()
                        && let Some(tok) = st.token.as_deref()
                        && tok != id
                        && (st.prefix.as_deref() == Some(box_info.input_prefix.as_str())
                            || !box_info.input_tokens.iter().any(|t| t == tok))
                    {
                        return Err(ReaderError::SubmitChanged(
                            "OpenCode attached another skill. Your chat text stayed here. Check the terminal before sending again.".to_string(),
                        ));
                    }
                    if let Some(st) = state.as_ref()
                        && st.token.as_deref() == Some(id.as_str())
                        && autocomplete(&screen, &id).is_none()
                    {
                        inserted_space = inserted_space || st.space || st.attached;
                    }
                    if let Some(from_agent) = from.as_deref()
                        && let Some(st_agent) = state.as_ref().and_then(|s| s.agent.as_deref())
                        && st_agent != from_agent
                        && (last_agent.as_deref() == Some(st_agent) || late)
                    {
                        let from_q = serde_json::to_string(from_agent).unwrap_or_default();
                        let to_q = serde_json::to_string(st_agent).unwrap_or_default();
                        return Err(ReaderError::SubmitChanged(format!(
                            "Tab switched OpenCode's agent from {from_q} to {to_q}. Nothing more was typed."
                        )));
                    }
                    if let Some(from_agent) = from.as_deref()
                        && let Some(st_agent) = state.as_ref().and_then(|s| s.agent.as_deref())
                    {
                        switched = if st_agent == from_agent {
                            None
                        } else {
                            Some(st_agent.to_string())
                        };
                    }
                    if let Some(sw) = switched.as_deref()
                        && late
                    {
                        let from_q = serde_json::to_string(from.as_deref().unwrap_or(""))
                            .unwrap_or_default();
                        let to_q = serde_json::to_string(sw).unwrap_or_default();
                        return Err(ReaderError::SubmitChanged(format!(
                            "Tab switched OpenCode's agent from {from_q} to {to_q}. Nothing more was typed."
                        )));
                    }
                    accepted = switched.is_none()
                        && (from.is_none()
                            || state.as_ref().and_then(|s| s.agent.as_ref()).is_some()
                            || late)
                        && skill_accepted(&screen, &id, &box_info.agent, Some(&box_info.input_fg));
                    inserted_space = inserted_space || accepted;
                    if accepted || late {
                        break;
                    }
                    last_agent = state.and_then(|s| s.agent);
                    io.wait(ROW_POLL_MS);
                }
            }
        }

        if accepted {
            attached.push(id.clone());
        } else {
            missed.push(id.clone());
        }
        after_accept = inserted_space;
        prompt.push(PromptPiece::Typed {
            typed: if inserted_space {
                format!("@{id} ")
            } else {
                format!("@{id}")
            },
        });
        if !inserted_space && !rest.chars().next().is_some_and(is_js_whitespace) {
            revalidate()?;
            if !allowed() {
                return Err(ReaderError::Cancelled(
                    "The message's sender may no longer type into this pane".to_string(),
                ));
            }
            io.send_text(" ", &mut allowed)?;
            prompt.push(PromptPiece::Typed {
                typed: " ".to_string(),
            });
        }
    }

    if after_accept && let Some(stripped) = rest.strip_prefix(' ') {
        rest = stripped.to_string();
    }
    if ends_with_at_mention(&rest) {
        rest.push(' ');
    }
    if !rest.is_empty() {
        revalidate()?;
        if !allowed() {
            return Err(ReaderError::Cancelled(
                "The message's sender may no longer type into this pane".to_string(),
            ));
        }
        io.send_text(&bracketed_paste(&rest), &mut allowed)?;
        prompt.push(PromptPiece::Pasted { pasted: rest });
    }

    Ok(TypeWithSkillsResult {
        attached,
        missed,
        prompt,
    })
}
