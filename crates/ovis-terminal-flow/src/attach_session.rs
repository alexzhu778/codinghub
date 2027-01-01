use serde::{Deserialize, Serialize};

use crate::TERMINAL_HISTORY_LINES;

/// Asks the viewer's terminal for its colours, cursor colour and cell size; DA1 marks the end (as `hc attach` asks).
pub const ASK_DISPLAY: &str = "\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\\x1b[16t\x1b[c";
/// Focus reports pick hc's active viewer, so they stay on whatever the program asks (as `hc attach` keeps them).
pub const FOCUS_ON: &str = "\x1b[?1004h";
pub const FOCUS_OFF: &str = "\x1b[?1004l";
/// Erases the viewer's scrollback (ED 3) and screen ahead of the history hc replays first.
pub const CLEAR_HISTORY: &str = "\x1b[?1049l\x1b[3J\x1b[H\x1b[2J";
/// The scrollback alone, for a joiner whose bounded tail starts on the main screen.
pub const CLEAR_JOINER_HISTORY: &str = "\x1b[?1049l\x1b[3J";
/// What hc sends right after the screen in a first paint: the win32-input-mode state.
pub const PAINT_END: &str = "\x1b[?9001";

// Protocol frame constants from herdr-core/connection.ts
pub const FRAME_DATA: u8 = 0;
pub const FRAME_CREDIT: u8 = 1;
pub const FRAME_CLOSE: u8 = 2;
pub const FRAME_RESIZE: u8 = 3;
pub const FRAME_FOCUS: u8 = 4;
pub const FRAME_FACTS: u8 = 5;
pub const FRAME_AUTOMATIC_INPUT: u8 = 6;
pub const AUTOMATIC_INPUT_FEATURE: &str = "automatic_input";

const HEADER_BYTES: usize = 9;
const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub channel: u32,
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub fn encode_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u32;
    let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
    frame.extend_from_slice(&channel.to_le_bytes());
    frame.push(kind);
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

#[derive(Debug, Default)]
pub struct FrameReader {
    pending: Vec<u8>,
    failed: bool,
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Frame>, String> {
        if self.failed || chunk.is_empty() {
            return Ok(Vec::new());
        }
        self.pending.extend_from_slice(chunk);
        let mut frames = Vec::new();
        let mut offset = 0usize;
        while self.pending.len() - offset >= HEADER_BYTES {
            let len = u32::from_le_bytes([
                self.pending[offset + 5],
                self.pending[offset + 6],
                self.pending[offset + 7],
                self.pending[offset + 8],
            ]) as usize;
            if len > MAX_PAYLOAD_BYTES {
                self.failed = true;
                self.pending.clear();
                return Err(format!(
                    "a {len}-byte frame is over hc's {MAX_PAYLOAD_BYTES}-byte limit"
                ));
            }
            if self.pending.len() - offset < HEADER_BYTES + len {
                break;
            }
            let channel = u32::from_le_bytes([
                self.pending[offset],
                self.pending[offset + 1],
                self.pending[offset + 2],
                self.pending[offset + 3],
            ]);
            let kind = self.pending[offset + 4];
            let payload = self.pending[offset + HEADER_BYTES..offset + HEADER_BYTES + len].to_vec();
            frames.push(Frame {
                channel,
                kind,
                payload,
            });
            offset += HEADER_BYTES + len;
        }
        if offset > 0 {
            self.pending.drain(0..offset);
        }
        Ok(frames)
    }
}

/// Parses one unmodified cursor or Home/End key, in either cursor mode's form (`^\x1b[[O]([ABCDHF])$`).
pub fn parse_cursor_key(input: &str) -> Option<char> {
    let bytes = input.as_bytes();
    if bytes.len() == 3
        && bytes[0] == 0x1b
        && (bytes[1] == b'[' || bytes[1] == b'O')
        && matches!(bytes[2], b'A' | b'B' | b'C' | b'D' | b'H' | b'F')
    {
        Some(bytes[2] as char)
    } else {
        None
    }
}

/// The key a `CURSOR_KEY` names, as hc's `terminal.keys` names it.
pub fn cursor_key_name(key: char) -> Option<&'static str> {
    match key {
        'A' => Some("up"),
        'B' => Some("down"),
        'C' => Some("right"),
        'D' => Some("left"),
        'H' => Some("home"),
        'F' => Some("end"),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Display {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell: Option<[u32; 2]>,
}

/// Where terminal output stands: between sequences, or inside an escape, a CSI, or an OSC/DCS/APC/PM/SOS string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceState {
    Ground,
    Escape,
    Csi,
    String,
    StringEscape,
}

/// Where `text` leaves output that stood at `state`: CAN and SUB cancel a sequence, BEL or ST ends a string.
pub fn sequence_after(mut state: SequenceState, text: &str) -> SequenceState {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut at = 0usize;
    while at < len {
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
                at += 1;
            }
            SequenceState::Csi => {
                if code == 0x1b {
                    state = SequenceState::Escape;
                } else if (0x40..=0x7e).contains(&code) {
                    state = SequenceState::Ground;
                }
                at += 1;
            }
            SequenceState::String => {
                if code == 0x07 {
                    state = SequenceState::Ground;
                } else if code == 0x1b {
                    state = SequenceState::StringEscape;
                }
                at += 1;
            }
            SequenceState::StringEscape => {
                if code == 0x5c {
                    state = SequenceState::Ground;
                    at += 1;
                } else {
                    state = SequenceState::Escape;
                    // re-process this byte in Escape state
                }
            }
        }
    }
    state
}

fn parse_rgb(body: &str) -> Option<String> {
    let rest = body.strip_prefix("rgb:").or_else(|| {
        if body
            .as_bytes()
            .get(..4)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"rgb:"))
        {
            Some(&body[4..])
        } else {
            None
        }
    })?;
    let mut parts = rest.split('/');
    let r = parts.next()?;
    let g = parts.next()?;
    let b = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let mut out = String::with_capacity(7);
    out.push('#');
    for part in [r, g, b] {
        if part.is_empty() || !part.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let first = part.as_bytes()[0].to_ascii_lowercase() as char;
        let second = if part.len() >= 2 {
            part.as_bytes()[1].to_ascii_lowercase() as char
        } else {
            first
        };
        out.push(first);
        out.push(second);
    }
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeRepliesResult {
    pub rest: String,
    pub focus: Vec<bool>,
}

/// Ported from `hc attach`'s `take_replies`.
pub fn take_replies(input: &str, display: &mut Display) -> TakeRepliesResult {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let Some(mut at) = bytes.iter().position(|&b| b == 0x1b) else {
        return TakeRepliesResult {
            rest: input.to_string(),
            focus: Vec::new(),
        };
    };
    let mut focus = Vec::new();
    let mut parts: Option<Vec<&str>> = None;
    let mut plain_from = 0usize;

    while at < len {
        let mut matched_len = 0usize;
        if at + 1 < len {
            let next_code = bytes[at + 1];
            if next_code == 0x5d {
                // ']' -> OSC_REPLY: /\x1b\](1[012]);([^\x07\x1b]*)(?:\x07|\x1b\\)/y
                if at + 4 < len
                    && bytes[at + 2] == b'1'
                    && matches!(bytes[at + 3], b'0' | b'1' | b'2')
                    && bytes[at + 4] == b';'
                {
                    let which = bytes[at + 3];
                    let body_start = at + 5;
                    let mut j = body_start;
                    while j < len && bytes[j] != 0x07 && bytes[j] != 0x1b {
                        j += 1;
                    }
                    let end = if j < len && bytes[j] == 0x07 {
                        Some(j + 1)
                    } else if j + 1 < len && bytes[j] == 0x1b && bytes[j + 1] == b'\\' {
                        Some(j + 2)
                    } else {
                        None
                    };
                    if let Some(end_idx) = end {
                        let color = parse_rgb(&input[body_start..j]);
                        match which {
                            b'0' => display.fg = color,
                            b'1' => display.bg = color,
                            _ => display.cursor = color,
                        }
                        matched_len = end_idx - at;
                    }
                }
            } else if next_code == 0x5b && at + 2 < len {
                // '['
                let third = bytes[at + 2];
                if third == 0x49 || third == 0x4f {
                    // 'I' or 'O'
                    focus.push(third == 0x49);
                    matched_len = 3;
                } else if third == 0x36 {
                    // '6' -> CELL_REPLY: /\x1b\[6;(\d+);(\d+)t/y
                    if at + 3 < len && bytes[at + 3] == b';' {
                        let d1_start = at + 4;
                        let mut j = d1_start;
                        while j < len && bytes[j].is_ascii_digit() {
                            j += 1;
                        }
                        if j > d1_start && j < len && bytes[j] == b';' {
                            let d1_end = j;
                            j += 1;
                            let d2_start = j;
                            while j < len && bytes[j].is_ascii_digit() {
                                j += 1;
                            }
                            if j > d2_start && j < len && bytes[j] == b't' {
                                if let (Ok(h), Ok(w)) = (
                                    input[d1_start..d1_end].parse::<u32>(),
                                    input[d2_start..j].parse::<u32>(),
                                ) {
                                    display.cell = Some([w, h]);
                                    matched_len = j + 1 - at;
                                }
                            }
                        }
                    }
                } else if third == 0x3f {
                    // '?' -> DA1_REPLY: /\x1b\[\?[\d;]*c/y
                    let mut j = at + 3;
                    while j < len && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                        j += 1;
                    }
                    if j < len && bytes[j] == b'c' {
                        matched_len = j + 1 - at;
                    }
                }
            }
        }

        if matched_len > 0 {
            let list = parts.get_or_insert_with(Vec::new);
            if at > plain_from {
                list.push(&input[plain_from..at]);
            }
            at += matched_len;
            plain_from = at;
            match bytes[at..].iter().position(|&b| b == 0x1b) {
                Some(rel) => at += rel,
                None => break,
            }
        } else {
            match bytes[at + 1..].iter().position(|&b| b == 0x1b) {
                Some(rel) => at = at + 1 + rel,
                None => break,
            }
        }
    }

    let Some(mut list) = parts else {
        return TakeRepliesResult {
            rest: input.to_string(),
            focus,
        };
    };
    if plain_from < len {
        list.push(&input[plain_from..]);
    }
    TakeRepliesResult {
        rest: list.concat(),
        focus,
    }
}

#[derive(Debug, Default, Clone)]
struct StreamingUtf8Decoder {
    pending: Vec<u8>,
}

impl StreamingUtf8Decoder {
    fn decode(&mut self, input: &[u8], stream: bool) -> String {
        let owned;
        let slice: &[u8] = if self.pending.is_empty() {
            input
        } else {
            let mut buf = std::mem::take(&mut self.pending);
            buf.extend_from_slice(input);
            owned = buf;
            &owned
        };
        let mut out = String::new();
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
                        if let Ok(valid) = std::str::from_utf8(&slice[offset..offset + valid_len]) {
                            out.push_str(valid);
                        }
                    }
                    offset += valid_len;
                    match err.error_len() {
                        Some(bad_len) => {
                            out.push('\u{FFFD}');
                            offset += bad_len;
                        }
                        None => {
                            if stream {
                                self.pending.extend_from_slice(&slice[offset..]);
                            } else {
                                out.push('\u{FFFD}');
                            }
                            break;
                        }
                    }
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeParse {
    Ground,
    Escape,
    Csi,
    Private,
    Bang,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DataSource {
    DisplayQuery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttachAction {
    Open {
        terminal: String,
        cols: u16,
        rows: u16,
        history: usize,
    },
    Data {
        data: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<DataSource>,
    },
    PaintEnd,
    Exit {
        code: Option<i32>,
    },
    ChannelWrite {
        data: String,
    },
    ChannelWriteAutomatic {
        data: String,
    },
    ChannelResize {
        cols: u16,
        rows: u16,
    },
    ChannelFocus {
        focused: bool,
    },
    ChannelFacts {
        display: Display,
    },
    ChannelCredit {
        bytes: usize,
    },
    ChannelClose,
}

#[derive(Debug, Clone)]
struct QueuedInput {
    data: String,
    automatic: bool,
}

/// Pure state-machine port of `CoreAttachSession` from `server/herdr-core/attach-session.ts`.
/// Emits `AttachAction`s instead of performing direct I/O.
#[derive(Debug, Clone)]
pub struct CoreAttachSession {
    initial_cols: u16,
    initial_rows: u16,
    cols: u16,
    rows: u16,
    channel_open: bool,
    closed: bool,
    ended: bool,
    paused: bool,
    owed: usize,
    typed: Vec<QueuedInput>,
    display: Display,
    sent_display: String,
    application_cursor: bool,
    mode_parse: ModeParse,
    mode_params: String,
    sequence: SequenceState,
    ask_waiting: Option<bool>,
    decoder: StreamingUtf8Decoder,
    first: bool,
    paint_tail: Option<String>,
}

impl CoreAttachSession {
    pub fn replay_prefix(&self) -> &'static str {
        CLEAR_JOINER_HISTORY
    }

    pub fn new(terminal: impl Into<String>, cols: u16, rows: u16) -> (Self, Vec<AttachAction>) {
        let session = Self {
            initial_cols: cols,
            initial_rows: rows,
            cols,
            rows,
            channel_open: false,
            closed: false,
            ended: false,
            paused: false,
            owed: 0,
            typed: Vec::new(),
            display: Display::default(),
            sent_display: "{}".to_string(),
            application_cursor: false,
            mode_parse: ModeParse::Ground,
            mode_params: String::new(),
            sequence: SequenceState::Ground,
            ask_waiting: None,
            decoder: StreamingUtf8Decoder::default(),
            first: true,
            paint_tail: Some(String::new()),
        };
        let actions = vec![AttachAction::Open {
            terminal: terminal.into(),
            cols,
            rows,
            history: TERMINAL_HISTORY_LINES,
        }];
        (session, actions)
    }

    pub fn on_channel_opened(&mut self) -> Vec<AttachAction> {
        let mut actions = Vec::new();
        if self.closed {
            actions.push(AttachAction::ChannelClose);
            return actions;
        }
        self.channel_open = true;
        if self.cols != self.initial_cols || self.rows != self.initial_rows {
            actions.push(AttachAction::ChannelResize {
                cols: self.cols,
                rows: self.rows,
            });
        }
        let queued = std::mem::take(&mut self.typed);
        for item in queued {
            self.send(item.data, item.automatic, &mut actions);
        }
        self.settle(&mut actions);
        self.report(&mut actions);
        self.ask(true, &mut actions);
        actions
    }

    pub fn on_open_failed(&mut self) -> Vec<AttachAction> {
        let mut actions = Vec::new();
        self.end(None, &mut actions);
        actions
    }

    pub fn on_channel_data(&mut self, payload: &[u8]) -> Vec<AttachAction> {
        let mut actions = Vec::new();
        self.owed += payload.len();
        self.settle(&mut actions);
        let mut text = self.decoder.decode(payload, true);
        self.track_cursor_mode(&text);
        self.sequence = sequence_after(self.sequence, &text);
        let painted = match &mut self.paint_tail {
            Some(tail) => {
                let mut combined = String::with_capacity(tail.len() + text.len());
                combined.push_str(tail);
                combined.push_str(&text);
                let hit = contains_paint_ended(&combined);
                if hit {
                    self.paint_tail = None;
                } else {
                    *tail = tail_chars(&combined, PAINT_END.len());
                }
                hit
            }
            None => false,
        };
        if !text.is_empty() && self.first {
            self.first = false;
            text = format!("{CLEAR_HISTORY}{text}");
        }
        if !text.is_empty() {
            let out_text = if text.contains(FOCUS_OFF) {
                text.replace(FOCUS_OFF, &format!("{FOCUS_OFF}{FOCUS_ON}"))
            } else {
                text
            };
            actions.push(AttachAction::Data {
                data: out_text,
                source: None,
            });
        }
        if painted {
            actions.push(AttachAction::PaintEnd);
        }
        if let Some(focus_on) = self.ask_waiting {
            if self.sequence == SequenceState::Ground {
                self.ask_waiting = None;
                self.ask(focus_on, &mut actions);
            }
        }
        actions
    }

    pub fn on_channel_close(&mut self, exit_code: Option<i32>) -> Vec<AttachAction> {
        let mut actions = Vec::new();
        self.end(exit_code, &mut actions);
        actions
    }

    pub fn on_channel_close_settled(&mut self) -> Vec<AttachAction> {
        let mut actions = Vec::new();
        self.end(None, &mut actions);
        actions
    }

    pub fn write(&mut self, data: &str, mut automatic: bool) -> (bool, Vec<AttachAction>) {
        let mut actions = Vec::new();
        if self.closed {
            return (false, actions);
        }
        automatic = automatic && is_automatic_reply_shape(data);
        let TakeRepliesResult { rest, focus } = take_replies(data, &mut self.display);
        self.report(&mut actions);
        for focused in focus {
            if self.channel_open {
                actions.push(AttachAction::ChannelFocus { focused });
            }
            if focused {
                self.ask(false, &mut actions);
            }
        }
        if rest.is_empty() {
            return (true, actions);
        }
        let typed = if !automatic {
            if let Some(key) = parse_cursor_key(&rest) {
                format!(
                    "{}{key}",
                    if self.application_cursor {
                        "\x1bO"
                    } else {
                        "\x1b["
                    }
                )
            } else {
                rest
            }
        } else {
            rest
        };
        if self.channel_open {
            self.send(typed, automatic, &mut actions);
        } else {
            self.typed.push(QueuedInput {
                data: typed,
                automatic,
            });
        }
        (true, actions)
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Vec<AttachAction> {
        self.cols = cols;
        self.rows = rows;
        if self.channel_open {
            vec![AttachAction::ChannelResize { cols, rows }]
        } else {
            Vec::new()
        }
    }

    pub fn winch(&mut self) {}

    pub fn mode_current(&self) -> bool {
        !self.paused
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) -> Vec<AttachAction> {
        self.paused = false;
        let mut actions = Vec::new();
        self.settle(&mut actions);
        actions
    }

    pub fn kill(&mut self) -> Vec<AttachAction> {
        if self.closed {
            return Vec::new();
        }
        self.closed = true;
        if self.channel_open {
            vec![AttachAction::ChannelClose]
        } else {
            Vec::new()
        }
    }

    pub fn leave(&mut self) -> Vec<AttachAction> {
        self.kill()
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn is_ended(&self) -> bool {
        self.ended
    }

    pub fn display(&self) -> &Display {
        &self.display
    }

    fn ask(&mut self, focus_on: bool, actions: &mut Vec<AttachAction>) {
        if self.sequence != SequenceState::Ground {
            self.ask_waiting = Some(self.ask_waiting.unwrap_or(false) || focus_on);
        } else {
            let data = if focus_on {
                format!("{FOCUS_ON}{ASK_DISPLAY}")
            } else {
                ASK_DISPLAY.to_string()
            };
            actions.push(AttachAction::Data {
                data,
                source: Some(DataSource::DisplayQuery),
            });
        }
    }

    fn end(&mut self, code: Option<i32>, actions: &mut Vec<AttachAction>) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.closed = true;
        let tail = self.decoder.decode(&[], false);
        if !tail.is_empty() {
            actions.push(AttachAction::Data {
                data: tail,
                source: None,
            });
        }
        actions.push(AttachAction::Exit { code });
    }

    fn send(&self, data: String, automatic: bool, actions: &mut Vec<AttachAction>) {
        if automatic {
            actions.push(AttachAction::ChannelWriteAutomatic { data });
        } else {
            actions.push(AttachAction::ChannelWrite { data });
        }
    }

    fn report(&mut self, actions: &mut Vec<AttachAction>) {
        if !self.channel_open {
            return;
        }
        let json = serde_json::to_string(&self.display).unwrap_or_else(|_| "{}".to_string());
        if json == self.sent_display {
            return;
        }
        self.sent_display = json;
        actions.push(AttachAction::ChannelFacts {
            display: self.display.clone(),
        });
    }

    fn settle(&mut self, actions: &mut Vec<AttachAction>) {
        if self.paused || !self.channel_open || self.owed == 0 {
            return;
        }
        let bytes = self.owed;
        self.owed = 0;
        actions.push(AttachAction::ChannelCredit { bytes });
    }

    fn track_cursor_mode(&mut self, text: &str) {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut at = if self.mode_parse == ModeParse::Ground {
            match bytes.iter().position(|&b| b == 0x1b) {
                Some(p) => p,
                None => return,
            }
        } else {
            0
        };
        while at < len {
            let b = bytes[at];
            if b == 0x1b {
                self.mode_parse = ModeParse::Escape;
            } else {
                match self.mode_parse {
                    ModeParse::Ground => {}
                    ModeParse::Escape => {
                        if b == b'c' {
                            self.application_cursor = false;
                        }
                        self.mode_parse = if b == b'[' {
                            ModeParse::Csi
                        } else {
                            ModeParse::Ground
                        };
                    }
                    ModeParse::Csi => {
                        self.mode_params.clear();
                        self.mode_parse = if b == b'?' {
                            ModeParse::Private
                        } else if b == b'!' {
                            ModeParse::Bang
                        } else {
                            ModeParse::Ground
                        };
                    }
                    ModeParse::Bang => {
                        if b == b'p' {
                            self.application_cursor = false;
                        }
                        self.mode_parse = ModeParse::Ground;
                    }
                    ModeParse::Private => {
                        if b.is_ascii_digit() || b == b';' || b == b':' {
                            if self.mode_params.len() < 256 {
                                self.mode_params.push(b as char);
                            }
                        } else {
                            if (b == b'h' || b == b'l') && has_param_one(&self.mode_params) {
                                self.application_cursor = b == b'h';
                            }
                            self.mode_parse = ModeParse::Ground;
                        }
                    }
                }
            }
            if self.mode_parse == ModeParse::Ground {
                match bytes[at + 1..].iter().position(|&c| c == 0x1b) {
                    Some(rel) => at = at + 1 + rel,
                    None => break,
                }
            } else {
                at += 1;
            }
        }
    }
}

fn is_automatic_reply_shape(data: &str) -> bool {
    let bytes = data.as_bytes();
    !bytes.is_empty() && bytes[0] == 0x1b && !bytes.iter().any(|&b| b == b'\r' || b == b'\n')
}

fn contains_paint_ended(s: &str) -> bool {
    let needle = PAINT_END.as_bytes();
    let bytes = s.as_bytes();
    if bytes.len() <= needle.len() {
        return false;
    }
    let mut i = 0;
    while i + needle.len() < bytes.len() {
        if &bytes[i..i + needle.len()] == needle
            && (bytes[i + needle.len()] == b'h' || bytes[i + needle.len()] == b'l')
        {
            return true;
        }
        i += 1;
    }
    false
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    s.chars().skip(count - max_chars).collect()
}

/// True when a CSI private parameter list contains a top-level numeric parameter equal to 1 (e.g. "1", "01", "25;1").
fn has_param_one(params: &str) -> bool {
    for part in params.split(';') {
        if part.is_empty() {
            continue;
        }
        let mut digits_only = true;
        let mut val: u32 = 0;
        for b in part.bytes() {
            if !b.is_ascii_digit() {
                digits_only = false;
                break;
            }
            val = val * 10 + (b - b'0') as u32;
            if val > 1 {
                digits_only = false;
                break;
            }
        }
        if digits_only && val == 1 {
            return true;
        }
    }
    false
}
