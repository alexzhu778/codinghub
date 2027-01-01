//! Pure-Rust port of Ovis `CoreAttachSession` terminal stream filters
//! (`ref/ovis-src-0.5.16/server/herdr-core/attach-session.ts`):
//!
//! - `Utf8StreamDecoder`: stateful UTF-8 decoder that carries trailing incomplete 1..3-byte
//!   sequences across `FRAME_DATA` chunk boundaries (prevents `U+FFFD` corruption on `─` / CJK).
//! - `CLEAR_HISTORY` / `CLEAR_JOINER_HISTORY` / `FOCUS_ON` / `FOCUS_OFF` / `ASK_DISPLAY`.
//! - `SequenceState` / `sequence_after`: tracks ESC/CSI/OSC string boundaries so injected
//!   display queries never land mid-escape-sequence.
//! - `take_replies`: strips browser terminal replies (OSC 10/11/12 colors, CSI 6t cell size,
//!   DA1, and `\x1b[I`/`\x1b[O` focus events) before writing to the PTY, returning focus events
//!   and updating `TerminalDisplay` for `FRAME_FOCUS` / `FRAME_FACTS`.
//! - `CursorModeTracker`: tracks DECCKM (`CSI ? 1 h/l`, `ESC c`, `CSI ! p`) and normalizes
//!   lone cursor / Home / End keys to match the running program's current cursor mode.

use serde_json::{json, Value};

/// Asks the viewer's terminal for its colours, cursor colour and cell size; DA1 marks the end.
pub const ASK_DISPLAY: &str = "\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\\x1b[16t\x1b[c";
/// Focus reports pick `herdr-core`'s active viewer, so they stay enabled regardless of program toggles.
pub const FOCUS_ON: &str = "\x1b[?1004h";
pub const FOCUS_OFF: &str = "\x1b[?1004l";
/// Erases viewer scrollback (ED 3) and screen ahead of `herdr-core`'s initial history replay.
pub const CLEAR_HISTORY: &str = "\x1b[?1049l\x1b[3J\x1b[H\x1b[2J";
/// Erases scrollback alone ahead of a late joiner's bounded main-screen replay.
pub const CLEAR_JOINER_HISTORY: &str = "\x1b[?1049l\x1b[3J";

/// Stateful streaming UTF-8 decoder equivalent to JS `new TextDecoder().decode(chunk, { stream: true })`.
#[derive(Debug, Default)]
pub struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    /// Decodes `chunk` while preserving any trailing incomplete multi-byte UTF-8 sequence
    /// (up to 3 bytes) for the next call.
    pub fn push(&mut self, chunk: &[u8]) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        let mut combined;
        let slice: &[u8] = if self.pending.is_empty() {
            chunk
        } else {
            combined = std::mem::take(&mut self.pending);
            combined.extend_from_slice(chunk);
            &combined
        };

        let mut out = String::with_capacity(slice.len());
        let mut offset = 0usize;
        while offset < slice.len() {
            match std::str::from_utf8(&slice[offset..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        // SAFETY: `valid_up_to()` guarantees valid UTF-8 prefix.
                        let prefix =
                            unsafe { std::str::from_utf8_unchecked(&slice[offset..offset + valid_len]) };
                        out.push_str(prefix);
                        offset += valid_len;
                    }
                    match err.error_len() {
                        None => {
                            // Incomplete multi-byte sequence at end of chunk: hold for next chunk!
                            self.pending.extend_from_slice(&slice[offset..]);
                            break;
                        }
                        Some(bad_len) => {
                            out.push('\u{FFFD}');
                            offset += bad_len;
                        }
                    }
                }
            }
        }
        out
    }

    /// Flushes any remaining incomplete bytes on EOF as replacement characters.
    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let leftover = std::mem::take(&mut self.pending);
        String::from_utf8_lossy(&leftover).into_owned()
    }
}

/// Where terminal output stands: between sequences, or inside an escape, CSI, or string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SequenceState {
    #[default]
    Ground,
    Escape,
    Csi,
    String,
    StringEscape,
}

/// Advances `state` across `text` (ported from `attach-session.ts::sequenceAfter`).
pub fn sequence_after(mut state: SequenceState, text: &str) -> SequenceState {
    let bytes = text.as_bytes();
    let mut at = 0usize;
    while at < bytes.len() {
        if state == SequenceState::Ground {
            match bytes[at..].iter().position(|&b| b == 0x1b) {
                None => return SequenceState::Ground,
                Some(rel) => {
                    state = SequenceState::Escape;
                    at += rel + 1;
                    continue;
                }
            }
        }
        let code = bytes[at];
        if code == 0x18 || code == 0x1a {
            state = SequenceState::Ground;
            at += 1;
            continue;
        }
        match state {
            SequenceState::Ground => {}
            SequenceState::Escape => {
                if code == 0x5b {
                    state = SequenceState::Csi;
                } else if matches!(code, 0x5d | 0x50 | 0x5f | 0x5e | 0x58) {
                    state = SequenceState::String;
                } else if code != 0x1b && !(0x20..=0x2f).contains(&code) {
                    state = SequenceState::Ground;
                }
            }
            SequenceState::Csi => {
                if code == 0x1b {
                    state = SequenceState::Escape;
                } else if (0x40..=0x7e).contains(&code) {
                    state = SequenceState::Ground;
                }
            }
            SequenceState::String => {
                if code == 0x07 {
                    state = SequenceState::Ground;
                } else if code == 0x1b {
                    state = SequenceState::StringEscape;
                }
            }
            SequenceState::StringEscape => {
                if code == 0x5c {
                    state = SequenceState::Ground;
                } else {
                    state = SequenceState::Escape;
                    continue; // re-process `code` in Escape state
                }
            }
        }
        at += 1;
    }
    state
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalDisplay {
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub cursor: Option<String>,
    pub cell: Option<[u32; 2]>,
}

impl TerminalDisplay {
    pub fn to_facts_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        if let Some(ref fg) = self.fg {
            obj.insert("fg".to_string(), json!(fg));
        }
        if let Some(ref bg) = self.bg {
            obj.insert("bg".to_string(), json!(bg));
        }
        if let Some(ref cursor) = self.cursor {
            obj.insert("cursor".to_string(), json!(cursor));
        }
        if let Some(cell) = self.cell {
            obj.insert("cell".to_string(), json!(cell));
        }
        Value::Object(obj)
    }
}

fn parse_rgb_color(body: &str) -> Option<String> {
    let rest = body
        .strip_prefix("rgb:")
        .or_else(|| body.strip_prefix("RGB:"))?;
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut hex = String::from("#");
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let first = part.as_bytes()[0] as char;
        let second = part.as_bytes().get(1).copied().map(char::from).unwrap_or(first);
        hex.push(first.to_ascii_lowercase());
        hex.push(second.to_ascii_lowercase());
    }
    Some(hex)
}

/// Strips OSC 10/11/12 color replies, CSI 6t cell size replies, DA1 replies, and
/// `\x1b[I`/`\x1b[O` focus reports from browser input (`attach-session.ts::takeReplies`).
pub fn take_replies(input: &str, display: &mut TerminalDisplay) -> (String, Vec<bool>) {
    let bytes = input.as_bytes();
    let Some(first_esc) = bytes.iter().position(|&b| b == 0x1b) else {
        return (input.to_string(), Vec::new());
    };
    let mut focus = Vec::new();
    let mut rest = String::with_capacity(input.len());
    let mut plain_from = 0usize;
    let mut at = first_esc;

    while at < bytes.len() {
        let mut matched_len = 0usize;
        if at + 1 < bytes.len() && bytes[at] == 0x1b {
            match bytes[at + 1] {
                b']' => {
                    // OSC 10/11/12 ; <body without BEL/ESC> (BEL | ESC \)
                    if at + 5 <= bytes.len()
                        && bytes[at + 2] == b'1'
                        && matches!(bytes[at + 3], b'0' | b'1' | b'2')
                        && bytes[at + 4] == b';'
                    {
                        let code_ch = bytes[at + 3];
                        let body_start = at + 5;
                        let mut i = body_start;
                        while i < bytes.len() && bytes[i] != 0x07 && bytes[i] != 0x1b {
                            i += 1;
                        }
                        let term_len = if i < bytes.len() && bytes[i] == 0x07 {
                            1
                        } else if i + 1 < bytes.len() && bytes[i] == 0x1b && bytes[i + 1] == b'\\' {
                            2
                        } else {
                            0
                        };
                        if term_len > 0 {
                            let body = &input[body_start..i];
                            let color = parse_rgb_color(body);
                            match code_ch {
                                b'0' => display.fg = color,
                                b'1' => display.bg = color,
                                _ => display.cursor = color,
                            }
                            matched_len = (i + term_len) - at;
                        }
                    }
                }
                b'[' if at + 2 < bytes.len() => {
                    match bytes[at + 2] {
                        b'I' | b'O' => {
                            focus.push(bytes[at + 2] == b'I');
                            matched_len = 3;
                        }
                        b'6' if at + 4 < bytes.len() && bytes[at + 3] == b';' => {
                            // CSI 6 ; <h> ; <w> t
                            let mut i = at + 4;
                            let h_start = i;
                            while i < bytes.len() && bytes[i].is_ascii_digit() {
                                i += 1;
                            }
                            if i > h_start && i < bytes.len() && bytes[i] == b';' {
                                let h_str = &input[h_start..i];
                                i += 1;
                                let w_start = i;
                                while i < bytes.len() && bytes[i].is_ascii_digit() {
                                    i += 1;
                                }
                                if i > w_start && i < bytes.len() && bytes[i] == b't' {
                                    let w_str = &input[w_start..i];
                                    if let (Ok(h), Ok(w)) = (h_str.parse::<u32>(), w_str.parse::<u32>()) {
                                        display.cell = Some([w, h]);
                                        matched_len = (i + 1) - at;
                                    }
                                }
                            }
                        }
                        b'?' => {
                            // DA1: CSI ? [0-9;]* c
                            let mut i = at + 3;
                            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b';') {
                                i += 1;
                            }
                            if i < bytes.len() && bytes[i] == b'c' {
                                matched_len = (i + 1) - at;
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        if matched_len > 0 {
            if at > plain_from {
                rest.push_str(&input[plain_from..at]);
            }
            at += matched_len;
            plain_from = at;
        } else {
            at += 1;
        }
        if let Some(rel) = bytes[at..].iter().position(|&b| b == 0x1b) {
            at += rel;
        } else {
            break;
        }
    }

    if plain_from < input.len() {
        rest.push_str(&input[plain_from..]);
    }
    (rest, focus)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ModeParse {
    #[default]
    Ground,
    Escape,
    Csi,
    Private,
    Bang,
}

fn has_param_one(params: &str) -> bool {
    params.split(';').any(|part| {
        let top = part.split(':').next().unwrap_or("");
        !top.is_empty() && top.bytes().all(|b| b.is_ascii_digit()) && top.parse::<u32>() == Ok(1)
    })
}

/// Tracks DECCKM (`CSI ? 1 h/l`, `ESC c`, `CSI ! p`) across PTY output chunks and rewrites
/// lone cursor/Home/End keys to match the program's active cursor mode (`attach-session.ts:282-330`).
#[derive(Debug, Default)]
pub struct CursorModeTracker {
    application_cursor: bool,
    parse: ModeParse,
    params: String,
}

impl CursorModeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn is_application_cursor(&self) -> bool {
        self.application_cursor
    }

    pub fn track_output(&mut self, text: &str) {
        let bytes = text.as_bytes();
        let mut at = if self.parse == ModeParse::Ground {
            match bytes.iter().position(|&b| b == 0x1b) {
                Some(i) => i,
                None => return,
            }
        } else {
            0
        };

        while at < bytes.len() {
            let b = bytes[at];
            if b == 0x1b {
                self.parse = ModeParse::Escape;
            } else {
                match self.parse {
                    ModeParse::Ground => {}
                    ModeParse::Escape => {
                        if b == b'c' {
                            self.application_cursor = false;
                        }
                        self.parse = if b == b'[' {
                            ModeParse::Csi
                        } else {
                            ModeParse::Ground
                        };
                    }
                    ModeParse::Csi => {
                        self.params.clear();
                        self.parse = match b {
                            b'?' => ModeParse::Private,
                            b'!' => ModeParse::Bang,
                            _ => ModeParse::Ground,
                        };
                    }
                    ModeParse::Bang => {
                        if b == b'p' {
                            self.application_cursor = false;
                        }
                        self.parse = ModeParse::Ground;
                    }
                    ModeParse::Private => {
                        if b.is_ascii_digit() || b == b';' || b == b':' {
                            if self.params.len() < 256 {
                                self.params.push(b as char);
                            }
                            at += 1;
                            continue;
                        }
                        if (b == b'h' || b == b'l') && has_param_one(&self.params) {
                            self.application_cursor = b == b'h';
                        }
                        self.parse = ModeParse::Ground;
                    }
                }
            }
            if self.parse == ModeParse::Ground {
                match bytes[at + 1..].iter().position(|&x| x == 0x1b) {
                    Some(rel) => at = at + 1 + rel,
                    None => break,
                }
            } else {
                at += 1;
            }
        }
    }

    /// Rewrites a lone unmodified cursor or Home/End key (`ESC [ A..F` or `ESC O A..F`) to the
    /// program's current DECCKM mode. Non-cursor or automatic sequences pass through unchanged.
    pub fn rewrite_cursor_key<'a>(&self, data: &'a str, automatic: bool) -> std::borrow::Cow<'a, str> {
        if automatic {
            return std::borrow::Cow::Borrowed(data);
        }
        let b = data.as_bytes();
        if b.len() == 3
            && b[0] == 0x1b
            && (b[1] == b'[' || b[1] == b'O')
            && matches!(b[2], b'A' | b'B' | b'C' | b'D' | b'H' | b'F')
        {
            let prefix = if self.application_cursor { "\x1bO" } else { "\x1b[" };
            return std::borrow::Cow::Owned(format!("{prefix}{}", b[2] as char));
        }
        std::borrow::Cow::Borrowed(data)
    }
}

/// Validates whether a client-tagged `automatic` payload looks like an escape-sequence reply
/// with no line break (`attach-session.ts:273`).
pub fn is_valid_automatic_reply(data: &str) -> bool {
    let b = data.as_bytes();
    !b.is_empty() && b[0] == 0x1b && !b.iter().any(|&c| c == b'\r' || c == b'\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_stream_decoder_preserves_split_box_drawing_and_cjk() {
        let original = "───中文测试───";
        let raw = original.as_bytes();
        // Split at EVERY possible 1-byte and 2-byte cut boundary and assert ZERO U+FFFD!
        for cut in 1..raw.len() {
            let mut dec = Utf8StreamDecoder::new();
            let p1 = dec.push(&raw[..cut]);
            let p2 = dec.push(&raw[cut..]);
            let p3 = dec.finish();
            let joined = format!("{p1}{p2}{p3}");
            assert_eq!(joined, original, "corrupted at byte cut {cut}");
            assert!(!joined.contains('\u{FFFD}'));
        }
    }

    #[test]
    fn take_replies_strips_osc_cell_da1_and_focus_without_leaking_into_pty() {
        let mut display = TerminalDisplay::default();
        let payload = concat!(
            "\x1b]10;rgb:ffff/ffff/ffff\x1b\\",
            "\x1b]11;rgb:1111/2222/3333\x07",
            "\x1b[6;18;9t",
            "\x1b[?62;22c",
            "\x1b[I",
            "hello",
            "\x1b[O"
        );
        let (rest, focus) = take_replies(payload, &mut display);
        assert_eq!(rest, "hello");
        assert_eq!(focus, vec![true, false]);
        assert_eq!(display.fg.as_deref(), Some("#ffffff"));
        assert_eq!(display.bg.as_deref(), Some("#112233"));
        assert_eq!(display.cell, Some([9, 18]));
    }

    #[test]
    fn cursor_mode_tracker_tracks_decckm_across_chunks_and_rewrites_keys() {
        let mut tracker = CursorModeTracker::new();
        assert!(!tracker.is_application_cursor());
        assert_eq!(tracker.rewrite_cursor_key("\x1bOA", false), "\x1b[A");

        // Split `\x1b[?1h` across chunks
        tracker.track_output("abc\x1b[?");
        tracker.track_output("1hxyz");
        assert!(tracker.is_application_cursor());
        assert_eq!(tracker.rewrite_cursor_key("\x1b[A", false), "\x1bOA");
        assert_eq!(tracker.rewrite_cursor_key("\x1b[A", true), "\x1b[A");

        // Reset via DECSTR (`\x1b[!p`)
        tracker.track_output("\x1b[!p");
        assert!(!tracker.is_application_cursor());
        assert_eq!(tracker.rewrite_cursor_key("\x1bOA", false), "\x1b[A");
    }

    #[test]
    fn sequence_after_tracks_escape_and_osc_boundaries() {
        let s1 = sequence_after(SequenceState::Ground, "hello\x1b]10;");
        assert_eq!(s1, SequenceState::String);
        let s2 = sequence_after(s1, "?\x1b\\done");
        assert_eq!(s2, SequenceState::Ground);
    }
}
