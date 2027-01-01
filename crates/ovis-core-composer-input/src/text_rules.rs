//! Shared text validation rules, secret prompt detection, and terminal insert checks.
//!
//! Ported from `shared/launch-rules.ts`, `shared/secret-prompt.ts`,
//! `shared/terminal-insert.ts`, and `shared/submit-outcome.ts`.

use std::sync::OnceLock;

use js_blank::{is_js_blank, js_trim_end, js_trim_start};
use ovis_dialogs_core::shared::display_width;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Refusal message over typed text in an agent's box other than Claude Code's (`AGENT_INPUT_DRAFT_MESSAGE`).
pub const AGENT_INPUT_DRAFT_MESSAGE: &str = "The agent's input box in the terminal holds typed text; send or clear it there, then send this message";

/// Refusal message over Claude Code's folded paste or image placeholder (`CLAUDE_FOLDED_DRAFT_MESSAGE`).
pub const CLAUDE_FOLDED_DRAFT_MESSAGE: &str = "Claude Code's input box holds a paste or an image it folded, whose lines are not shown here; send or clear it in the terminal, then send this message";

/// Refusal message when no agent is in front of the pane (`NO_AGENT_MESSAGE`).
pub const NO_AGENT_MESSAGE: &str = "No agent is in front of this pane now; nothing was typed";

/// Refusal message when fallback paste finished but Enter was withheld (`FALLBACK_ENTER_WITHHELD_MESSAGE`).
pub const FALLBACK_ENTER_WITHHELD_MESSAGE: &str = "The message was pasted, but the terminal menu could not be ruled out before Enter. Check the terminal before sending again.";

/// Refusal message when an agent-only message was pasted but Enter was withheld (`PASTED_NOT_SENT_MESSAGE`).
pub const PASTED_NOT_SENT_MESSAGE: &str =
    "The message is in the terminal's input line, not sent; clear it or press Enter there";

/// Refusal message when an unrecognised agent is waiting on its own picker (`AGENT_PICKER_MESSAGE`).
pub const AGENT_PICKER_MESSAGE: &str =
    "The agent is waiting for an answer to its own menu; answer the card above, then send";

/// UTF-16 code units cap for terminal `insert` frames (`INSERT_MAX_UNITS`).
pub const INSERT_MAX_UNITS: usize = 32_768;

/// UTF-8 byte cap for terminal `insert` frames (`INSERT_MAX_BYTES`).
pub const INSERT_MAX_BYTES: usize = 131_072;

/// Strips trailing `\n` and `\r` characters in one O(n) pass from the end (`withoutTrailingBreaks`).
#[must_use]
pub fn without_trailing_breaks(text: &str) -> &str {
    let bytes = text.as_bytes();
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r') {
        end -= 1;
    }
    &text[..end]
}

/// Returns the UTF-16 code unit count of `text` (matching JS `string.length`).
#[must_use]
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Returns `true` if `text` contains a terminal control character other than TAB, LF, or CR
/// (`[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f]`).
#[must_use]
pub fn has_message_control_chars(text: &str) -> bool {
    text.chars().any(|ch| {
        let code = ch as u32;
        (code <= 0x08)
            || code == 0x0b
            || code == 0x0c
            || (0x0e..=0x1f).contains(&code)
            || (0x7f..=0x9f).contains(&code)
    })
}

/// Normalizes `\r\n` and lone `\r` to `\n`.
#[must_use]
pub fn normalize_line_breaks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Versioned secret prompt matching set (`PromptSet`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptSet {
    V1,
    V2,
    V3,
}

fn secret_prompt_v3_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let branches = [
            r"\[sudo(?:: authenticate)?\] [^:：]+",
            r"[^\s@]+@\S+['’]s password",
            r"password(?: for (?:['’][^'’\r\n]+['’]|[^:]+))?",
            r"enter passphrase(?: for [^\r\n]+)?",
            r"bad passphrase, try again for [^\r\n]+",
            r"enter (?:old |new |same )?passphrase(?: again)?(?: \(empty for no passphrase\))?",
            r"enter pin(?: for [^:]+)?",
            r"(?:repeat|verify|confirm) password",
            r"(?:current|new|retype new) password",
            r"enter password(?: for [^:]+)?",
            r"passphrase",
            r"(?:verifying - )?enter (?:pem )?pass phrase(?: for [^:]+)?",
        ];
        let pattern = format!(
            r"(?i)^(?:(?:doas )?\([^\s()]+@[^\s()]+\) )?(?:{})[:：]$",
            branches.join("|")
        );
        Regex::new(&pattern).ok()
    })
    .as_ref()
}

fn secret_prompt_v2_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let branches = [
            r"\[sudo\] password for [^:]+",
            r"[^\s@]+@\S+['’]s password",
            r"password(?: for (?:['’][^'’\r\n]+['’]|[^:]+))?",
            r"enter passphrase(?: for [^\r\n]+)?",
            r"bad passphrase, try again for [^\r\n]+",
            r"enter (?:old |new |same )?passphrase(?: again)?(?: \(empty for no passphrase\))?",
            r"enter pin(?: for [^:]+)?",
            r"(?:repeat|verify|confirm) password",
        ];
        let pattern = format!(r"(?i)^(?:{}):$", branches.join("|"));
        Regex::new(&pattern).ok()
    })
    .as_ref()
}

fn secret_prompt_v1_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:\[sudo\] password for [^:]+|[^\s@]+@[^\s:]+['’]s password|password(?: for [^:]+)?|enter passphrase(?: for key ['’][^\r\n]+['’])?|enter pin(?: for [^:]+)?|(?:repeat|verify|confirm) password):$",
        )
        .ok()
    })
    .as_ref()
}

fn is_ascii_word_dash_dot(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.' || byte == b'-'
}

/// Checks `ASKS_CHOICE` (`/\?|[([]\s*y\s*\/\s*n|[^a-z0-9/]y\s*\/\s*n(?![a-z0-9_.-]|\/[a-z0-9_.-]{2})/i`)
/// without lookahead.
fn asks_choice(candidate: &str, set: PromptSet) -> bool {
    if candidate.contains('?') {
        return true;
    }
    let lower = candidate.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] != b'y' {
            continue;
        }
        // Check `y\s*\/\s*n`
        let mut j = i + 1;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != b'/' {
            continue;
        }
        j += 1;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != b'n' {
            continue;
        }
        let after_n = j + 1;
        match set {
            PromptSet::V1 => return true,
            PromptSet::V2 | PromptSet::V3 => {
                // Check `[([]\s*y\s*\/\s*n`
                let mut k = i;
                while k > 0 && bytes[k - 1].is_ascii_whitespace() {
                    k -= 1;
                }
                if k > 0 && (bytes[k - 1] == b'(' || bytes[k - 1] == b'[') {
                    return true;
                }
                // Check `[^a-z0-9/]y\s*\/\s*n` + negative lookahead
                if i > 0 {
                    let prev = bytes[i - 1];
                    if !prev.is_ascii_lowercase() && !prev.is_ascii_digit() && prev != b'/' {
                        if set == PromptSet::V2 {
                            if after_n == bytes.len()
                                || bytes[after_n].is_ascii_whitespace()
                                || bytes[after_n] == b':'
                            {
                                return true;
                            }
                        } else {
                            // V3: `(?![a-z0-9_.-]|\/[a-z0-9_.-]{2})`
                            let blocked = if after_n < bytes.len() {
                                let b = bytes[after_n];
                                if is_ascii_word_dash_dot(b) {
                                    true
                                } else {
                                    b == b'/'
                                        && after_n + 2 < bytes.len()
                                        && is_ascii_word_dash_dot(bytes[after_n + 1])
                                        && is_ascii_word_dash_dot(bytes[after_n + 2])
                                }
                            } else {
                                false
                            };
                            if !blocked {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

/// Detects a masked password/passphrase prompt at the bottom of `screen` (`secretPrompt`).
///
/// Pass `columns = None` for unbounded width (`Infinity` in TS).
#[must_use]
pub fn secret_prompt(screen: &str, columns: Option<usize>, set: PromptSet) -> Option<String> {
    let asks = match set {
        PromptSet::V3 => secret_prompt_v3_re()?,
        PromptSet::V2 => secret_prompt_v2_re()?,
        PromptSet::V1 => secret_prompt_v1_re()?,
    };
    let mut lines: Vec<&str> = screen
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    while let Some(last) = lines.last() {
        if is_js_blank(last) {
            lines.pop();
        } else {
            break;
        }
    }
    let mut line = lines.pop().map(js_trim_end).unwrap_or_default().to_owned();
    loop {
        let candidate = js_trim_start(&line);
        if candidate.is_empty() || utf16_len(candidate) > 120 || asks_choice(candidate, set) {
            return None;
        }
        if asks.is_match(candidate) {
            return Some(candidate.to_owned());
        }
        let cols = columns?;
        let prev = lines.pop().map(js_trim_end)?;
        if prev.is_empty() {
            return None;
        }
        let width = display_width(prev);
        if width + 1 < cols || width > cols {
            return None;
        }
        let pad = cols.saturating_sub(width);
        let mut joined = String::with_capacity(prev.len() + pad + line.len());
        joined.push_str(prev);
        for _ in 0..pad {
            joined.push(' ');
        }
        joined.push_str(&line);
        line = joined;
    }
}

/// Returns `true` if `screen` ends in a masked prompt at unbounded width or at the row-wrap width
/// of the line above the last (`maskedPromptAtAnyWidth`).
#[must_use]
pub fn masked_prompt_at_any_width(screen: &str) -> bool {
    let mut rows: Vec<&str> = screen
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    while let Some(last) = rows.last() {
        if is_js_blank(last) {
            rows.pop();
        } else {
            break;
        }
    }
    let above = if rows.len() >= 2 {
        display_width(js_trim_end(rows[rows.len() - 2]))
    } else {
        0
    };
    if secret_prompt(screen, None, PromptSet::V3).is_some() {
        return true;
    }
    if above > 0 {
        if secret_prompt(screen, Some(above), PromptSet::V3).is_some() {
            return true;
        }
        if secret_prompt(screen, Some(above + 1), PromptSet::V3).is_some() {
            return true;
        }
    }
    false
}

/// Validates a secret value against an optional prompt (`validSecret`).
#[must_use]
pub fn valid_secret(value: &str, prompt: Option<&str>) -> bool {
    static TAKES_NONE: OnceLock<Option<Regex>> = OnceLock::new();
    let takes_none = |p: &str| {
        TAKES_NONE
            .get_or_init(|| {
                Regex::new(r"(?i)\(empty for no passphrase\):$|^enter same passphrase again:$").ok()
            })
            .as_ref()
            .is_some_and(|re| re.is_match(p))
    };
    let non_empty_ok = !value.is_empty() || prompt.is_some_and(takes_none);
    let len_ok = utf16_len(value) <= 4096;
    let no_controls = !value.chars().any(|ch| {
        let code = ch as u32;
        code <= 0x1f || (0x7f..=0x9f).contains(&code)
    });
    non_empty_ok && len_ok && no_controls
}

/// Refusal reason returned by [`insert_text_problem`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsertRefusal {
    pub code: String,
    pub message: String,
}

/// Validates the `text` payload of an `insert` frame (`insertTextProblem`).
#[must_use]
pub fn insert_text_problem(text: &str) -> Option<InsertRefusal> {
    if text.is_empty() {
        return Some(InsertRefusal {
            code: "invalid_insert_text".to_owned(),
            message: "nothing to insert".to_owned(),
        });
    }
    if text.contains('\r') || text.contains('\n') {
        return Some(InsertRefusal {
            code: "unsafe_multiline".to_owned(),
            message: "Insert types one line: the pane's program is not known to take several as one paste, and a shell would run each; nothing was typed".to_owned(),
        });
    }
    if text.chars().any(|ch| {
        let code = ch as u32;
        code <= 0x09
            || code == 0x0b
            || code == 0x0c
            || (0x0e..=0x1f).contains(&code)
            || (0x7f..=0x9f).contains(&code)
    }) {
        return Some(InsertRefusal {
            code: "invalid_insert_text".to_owned(),
            message: "the text holds a control character".to_owned(),
        });
    }
    if utf16_len(text) > INSERT_MAX_UNITS || text.len() > INSERT_MAX_BYTES {
        return Some(InsertRefusal {
            code: "insert_too_long".to_owned(),
            message: format!(
                "the text is longer than {INSERT_MAX_UNITS} characters or {INSERT_MAX_BYTES} bytes"
            ),
        });
    }
    None
}
