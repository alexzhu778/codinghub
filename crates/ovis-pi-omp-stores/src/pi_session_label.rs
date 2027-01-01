//! Streaming projection of Pi JSONL transcripts for session header and label extraction.
//!
//! 1:1 port of `ovis/server/pi-session-label.ts`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::common::{js_trim, js_trim_start};

/// Extracted Pi session header fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PiLabelHeader {
    pub id: String,
    pub cwd: String,
    pub timestamp: serde_json::Value,
    pub version: serde_json::Value,
}

/// Extracted Pi session label projection.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiLabel {
    pub header: Option<PiLabelHeader>,
    pub title: Option<String>,
    pub first_message: Option<String>,
}

#[derive(Debug, Clone)]
struct BoundedText {
    value: String,
    value_utf16_len: usize,
    leading: String,
    leading_utf16_len: usize,
    overflowed: bool,
    beyond: bool,
    max: usize,
    trim_leading: bool,
}

impl BoundedText {
    fn new(max: usize, trim_leading: bool) -> Self {
        Self {
            value: String::new(),
            value_utf16_len: 0,
            leading: String::new(),
            leading_utf16_len: 0,
            overflowed: false,
            beyond: false,
            max,
            trim_leading,
        }
    }

    fn add(&mut self, mut text: &str) {
        if self.max == 0 || text.is_empty() {
            return;
        }
        if self.trim_leading && self.value.is_empty() {
            let trimmed = js_trim_start(text);
            let ws_prefix = &text[..text.len() - trimmed.len()];
            if self.leading_utf16_len < self.max && !ws_prefix.is_empty() {
                let take_units = self.max - self.leading_utf16_len;
                let (slice, units) = take_utf16_prefix(ws_prefix, take_units);
                self.leading.push_str(slice);
                self.leading_utf16_len += units;
            }
            text = trimmed;
        }
        if text.is_empty() {
            return;
        }
        let remaining = self.max.saturating_sub(self.value_utf16_len);
        let (prefix, prefix_units) = take_utf16_prefix(text, remaining);
        let rest = &text[prefix.len()..];
        if !rest.is_empty() {
            self.overflowed = true;
            if !js_trim(rest).is_empty() {
                self.beyond = true;
            }
        }
        if !prefix.is_empty() {
            self.value.push_str(prefix);
            self.value_utf16_len += prefix_units;
        }
    }

    fn retained(&self) -> String {
        let ends_with_ws = self
            .value
            .chars()
            .next_back()
            .is_some_and(js_blank::is_js_whitespace);
        if self.beyond && ends_with_ws {
            let mut out = self.value.clone();
            out.push('…');
            out
        } else {
            self.value.clone()
        }
    }
}

fn take_utf16_prefix(s: &str, max_units: usize) -> (&str, usize) {
    if max_units == 0 {
        return ("", 0);
    }
    let mut units = 0usize;
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let ch_units = ch.len_utf16();
        if units + ch_units > max_units {
            break;
        }
        units += ch_units;
        end = idx + ch.len_utf8();
    }
    (&s[..end], units)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Root,
    Message,
    Content,
    Block,
    Ignore,
}

impl Mode {
    fn allows_key(self, key: &str) -> bool {
        match self {
            Mode::Root => matches!(
                key,
                "type" | "version" | "id" | "cwd" | "timestamp" | "name" | "message"
            ),
            Mode::Message => matches!(key, "role" | "content"),
            Mode::Block => matches!(key, "type" | "text"),
            Mode::Content | Mode::Ignore => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameState {
    First,
    Key,
    Colon,
    Value,
    Comma,
}

#[derive(Debug, Clone)]
enum ProjectedValue {
    Json(serde_json::Value),
    Object(HashMap<String, ProjectedValue>),
    Text(BoundedText),
}

impl ProjectedValue {
    fn as_str(&self) -> Option<&str> {
        match self {
            ProjectedValue::Json(serde_json::Value::String(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    fn to_json_value(&self) -> serde_json::Value {
        match self {
            ProjectedValue::Json(v) => v.clone(),
            ProjectedValue::Text(t) => serde_json::Value::String(t.retained()),
            ProjectedValue::Object(map) => {
                let mut out = serde_json::Map::new();
                for (k, v) in map {
                    out.insert(k.clone(), v.to_json_value());
                }
                serde_json::Value::Object(out)
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Frame {
    array: bool,
    mode: Mode,
    state: FrameState,
    key: String,
    result: HashMap<String, ProjectedValue>,
    text: BoundedText,
    blocks: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenState {
    None,
    String,
    Primitive,
}

#[derive(Debug, Clone)]
struct Projection {
    frames: Vec<Frame>,
    token: TokenState,
    string: BoundedText,
    key: bool,
    escape: bool,
    unicode: Option<String>,
    pending_high_surrogate: Option<u16>,
    primitive: String,
    invalid: bool,
    ended: bool,
    result: Option<ProjectedValue>,
}

impl Projection {
    fn new() -> Self {
        Self {
            frames: Vec::new(),
            token: TokenState::None,
            string: BoundedText::new(0, false),
            key: false,
            escape: false,
            unicode: None,
            pending_high_surrogate: None,
            primitive: String::new(),
            invalid: false,
            ended: false,
            result: None,
        }
    }

    fn flush_pending_surrogate(&mut self) {
        if self.pending_high_surrogate.take().is_some() {
            // Unpaired UTF-16 surrogate in JSON escape: represent as replacement char
            // (matches UTF-8 encoding of lone surrogate).
            self.string.add("\u{FFFD}");
        }
    }

    fn accept(&mut self, value: ProjectedValue) {
        let Some(parent) = self.frames.last_mut() else {
            self.result = Some(value);
            self.ended = true;
            return;
        };
        if parent.array {
            if parent.mode == Mode::Content
                && let ProjectedValue::Object(block) = value
            {
                let is_text = block.get("type").and_then(|v| v.as_str()) == Some("text");
                if is_text && let Some(ProjectedValue::Text(text)) = block.get("text") {
                    if parent.blocks > 0 {
                        parent.text.add(" ");
                    }
                    parent.blocks += 1;
                    parent.text.add(&text.leading);
                    parent.text.add(&text.retained());
                }
            }
        } else if parent.mode.allows_key(&parent.key) {
            let k = parent.key.clone();
            parent.result.insert(k, value);
        }
        parent.state = FrameState::Comma;
    }

    fn begin(&mut self, array: bool) {
        let mode = match self.frames.last() {
            None if !array => Mode::Root,
            Some(parent) if parent.mode == Mode::Root && parent.key == "message" && !array => {
                Mode::Message
            }
            Some(parent) if parent.mode == Mode::Message && parent.key == "content" && array => {
                Mode::Content
            }
            Some(parent) if parent.mode == Mode::Content && !array => Mode::Block,
            _ => Mode::Ignore,
        };
        if self.frames.len() >= 64 {
            self.invalid = true;
            return;
        }
        self.frames.push(Frame {
            array,
            mode,
            state: FrameState::First,
            key: String::new(),
            result: HashMap::new(),
            text: BoundedText::new(2001, true),
            blocks: 0,
        });
    }

    fn end(&mut self, ch: char) {
        let Some(frame) = self.frames.pop() else {
            self.invalid = true;
            return;
        };
        if (ch == ']') != frame.array {
            self.invalid = true;
            return;
        }
        let val = if frame.mode == Mode::Content {
            ProjectedValue::Json(serde_json::Value::String(frame.text.retained()))
        } else {
            ProjectedValue::Object(frame.result)
        };
        self.accept(val);
    }

    fn feed(&mut self, text: &str) {
        let bytes = text.as_bytes();
        let mut at = 0usize;
        while at < bytes.len() && !self.invalid {
            let rest = &text[at..];
            let Some(ch) = rest.chars().next() else {
                break;
            };
            let ch_len = ch.len_utf8();

            if self.token == TokenState::String {
                if let Some(ref mut hex) = self.unicode {
                    if !ch.is_ascii_hexdigit() {
                        self.invalid = true;
                        at += ch_len;
                        continue;
                    }
                    hex.push(ch);
                    if hex.len() == 4 {
                        let code = u16::from_str_radix(hex, 16).unwrap_or(0xFFFD);
                        self.unicode = None;
                        if let Some(high) = self.pending_high_surrogate.take() {
                            if (0xDC00..=0xDFFF).contains(&code) {
                                let cp = 0x10000
                                    + (((high as u32 - 0xD800) << 10) | (code as u32 - 0xDC00));
                                if let Some(c) = char::from_u32(cp) {
                                    let mut buf = [0u8; 4];
                                    self.string.add(c.encode_utf8(&mut buf));
                                }
                            } else {
                                self.string.add("\u{FFFD}");
                                if (0xD800..=0xDBFF).contains(&code) {
                                    self.pending_high_surrogate = Some(code);
                                } else if let Some(c) = char::from_u32(code as u32) {
                                    let mut buf = [0u8; 4];
                                    self.string.add(c.encode_utf8(&mut buf));
                                } else {
                                    self.string.add("\u{FFFD}");
                                }
                            }
                        } else if (0xD800..=0xDBFF).contains(&code) {
                            self.pending_high_surrogate = Some(code);
                        } else if let Some(c) = char::from_u32(code as u32) {
                            let mut buf = [0u8; 4];
                            self.string.add(c.encode_utf8(&mut buf));
                        } else {
                            self.string.add("\u{FFFD}");
                        }
                    }
                    at += ch_len;
                    continue;
                }
                if self.escape {
                    self.escape = false;
                    if ch == 'u' {
                        self.unicode = Some(String::with_capacity(4));
                    } else {
                        self.flush_pending_surrogate();
                        let mapped = match ch {
                            '"' => Some("\""),
                            '\\' => Some("\\"),
                            '/' => Some("/"),
                            'b' => Some("\u{0008}"),
                            'f' => Some("\u{000C}"),
                            'n' => Some("\n"),
                            'r' => Some("\r"),
                            't' => Some("\t"),
                            _ => None,
                        };
                        if let Some(s) = mapped {
                            self.string.add(s);
                        } else {
                            self.invalid = true;
                        }
                    }
                    at += ch_len;
                    continue;
                }
                if ch == '\\' {
                    self.escape = true;
                    at += ch_len;
                    continue;
                }
                self.flush_pending_surrogate();
                if ch == '"' {
                    self.token = TokenState::None;
                    if self.key {
                        if let Some(frame) = self.frames.last_mut() {
                            frame.key = self.string.value.clone();
                            frame.state = FrameState::Colon;
                        }
                    } else {
                        let is_overflowed_identity = self.frames.last().is_some_and(|frame| {
                            frame.mode == Mode::Root
                                && (frame.key == "cwd" || frame.key == "id")
                                && self.string.overflowed
                        });
                        let is_block_text = self
                            .frames
                            .last()
                            .is_some_and(|frame| frame.mode == Mode::Block && frame.key == "text");
                        if is_overflowed_identity {
                            self.accept(ProjectedValue::Json(serde_json::Value::Null));
                        } else if is_block_text {
                            let captured =
                                std::mem::replace(&mut self.string, BoundedText::new(0, false));
                            self.accept(ProjectedValue::Text(captured));
                        } else {
                            let s = self.string.retained();
                            self.accept(ProjectedValue::Json(serde_json::Value::String(s)));
                        }
                    }
                    at += ch_len;
                    continue;
                }
                if (ch as u32) < 32 {
                    self.invalid = true;
                    at += ch_len;
                    continue;
                }
                // Fast scan until quote, backslash, or control char < 0x20.
                let mut end = at;
                while end < bytes.len() {
                    let b = bytes[end];
                    if b == b'"' || b == b'\\' || b < 32 {
                        break;
                    }
                    end += 1;
                }
                self.string.add(&text[at..end]);
                at = end;
                continue;
            }

            if self.token == TokenState::Primitive {
                if !js_blank::is_js_whitespace(ch) && ch != ',' && ch != '}' && ch != ']' {
                    if self.primitive.len() >= 128 {
                        self.invalid = true;
                    } else {
                        self.primitive.push(ch);
                    }
                    at += ch_len;
                    continue;
                }
                self.finish_primitive();
                if self.invalid {
                    at += ch_len;
                    continue;
                }
            }

            if js_blank::is_js_whitespace(ch) {
                if !matches!(ch, ' ' | '\t' | '\r' | '\n') {
                    self.invalid = true;
                }
                at += ch_len;
                continue;
            }
            if self.ended {
                self.invalid = true;
                at += ch_len;
                continue;
            }

            if let Some(frame) = self.frames.last_mut() {
                if frame.state == FrameState::Colon {
                    if ch != ':' {
                        self.invalid = true;
                    } else {
                        frame.state = FrameState::Value;
                    }
                    at += ch_len;
                    continue;
                }
                if frame.state == FrameState::Comma {
                    let closing = if frame.array { ']' } else { '}' };
                    if ch == closing {
                        self.end(ch);
                    } else if ch != ',' {
                        self.invalid = true;
                    } else {
                        frame.state = if frame.array {
                            FrameState::Value
                        } else {
                            FrameState::Key
                        };
                    }
                    at += ch_len;
                    continue;
                }
                if frame.state == FrameState::First {
                    let closing = if frame.array { ']' } else { '}' };
                    if ch == closing {
                        self.end(ch);
                        at += ch_len;
                        continue;
                    }
                }
            }

            self.key = self.frames.last().is_some_and(|frame| {
                !frame.array && matches!(frame.state, FrameState::Key | FrameState::First)
            });
            if self.key && ch != '"' {
                self.invalid = true;
                at += ch_len;
                continue;
            }

            if ch == '"' {
                self.token = TokenState::String;
                let (keep, max, trim_leading) = match self.frames.last() {
                    None => (true, 1usize, false),
                    Some(frame) => {
                        let keep = self.key || frame.mode.allows_key(&frame.key);
                        let max = if self.key {
                            64
                        } else if frame.mode == Mode::Root && frame.key == "name" {
                            201
                        } else if frame.mode == Mode::Block || frame.mode == Mode::Message {
                            2001
                        } else {
                            16384
                        };
                        let trim_leading = !self.key
                            && (frame.key == "name"
                                || frame.key == "content"
                                || (frame.mode == Mode::Block && frame.key == "text"));
                        (keep, max, trim_leading)
                    }
                };
                self.string = BoundedText::new(if keep { max } else { 0 }, trim_leading);
                self.pending_high_surrogate = None;
            } else if ch == '{' || ch == '[' {
                self.begin(ch == '[');
            } else if matches!(ch, '0'..='9' | 't' | 'f' | 'n' | '-') {
                self.token = TokenState::Primitive;
                self.primitive.clear();
                self.primitive.push(ch);
            } else {
                self.invalid = true;
            }
            at += ch_len;
        }
    }

    fn finish_primitive(&mut self) {
        if !is_valid_json_primitive(&self.primitive) {
            self.invalid = true;
        } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(&self.primitive) {
            self.accept(ProjectedValue::Json(v));
        } else {
            self.invalid = true;
        }
        self.token = TokenState::None;
    }

    fn complete(&mut self) -> Option<HashMap<String, ProjectedValue>> {
        if self.token == TokenState::Primitive {
            self.finish_primitive();
        }
        if self.token != TokenState::None || self.invalid || !self.ended || !self.frames.is_empty()
        {
            return None;
        }
        match self.result.take() {
            Some(ProjectedValue::Object(map)) => Some(map),
            Some(ProjectedValue::Json(serde_json::Value::Null)) | None => None,
            Some(ProjectedValue::Json(serde_json::Value::Bool(false))) => None,
            Some(ProjectedValue::Json(serde_json::Value::Number(n))) if n.as_f64() == Some(0.0) => {
                None
            }
            Some(ProjectedValue::Json(serde_json::Value::String(s))) if s.is_empty() => None,
            Some(_) => Some(HashMap::new()),
        }
    }
}

fn is_valid_json_primitive(s: &str) -> bool {
    if matches!(s, "true" | "false" | "null") {
        return true;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    match bytes.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            i += 1;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return false;
        }
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return false;
        }
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    i == bytes.len()
}

fn usable(value: Option<&ProjectedValue>) -> Option<String> {
    let s = value?.as_str()?;
    let trimmed = js_trim(s);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn apply(mut label: PiLabel, value: Option<HashMap<String, ProjectedValue>>) -> PiLabel {
    let Some(map) = value else {
        return label;
    };
    if label.header.is_none() {
        let typ = map.get("type").and_then(|v| v.as_str());
        if typ != Some("session") {
            label.header = Some(PiLabelHeader {
                id: String::new(),
                cwd: String::new(),
                timestamp: serde_json::Value::Null,
                version: serde_json::Value::Null,
            });
            return label;
        }
        let id = map
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !js_trim(s).is_empty())
            .unwrap_or("")
            .to_string();
        let cwd = map
            .get("cwd")
            .and_then(|v| v.as_str())
            .filter(|s| !js_trim(s).is_empty())
            .unwrap_or("")
            .to_string();
        let timestamp = map
            .get("timestamp")
            .map(ProjectedValue::to_json_value)
            .unwrap_or(serde_json::Value::Null);
        let version = map
            .get("version")
            .map(ProjectedValue::to_json_value)
            .unwrap_or(serde_json::Value::Null);
        label.header = Some(PiLabelHeader {
            id,
            cwd,
            timestamp,
            version,
        });
        return label;
    }

    let typ = map.get("type").and_then(|v| v.as_str());
    if typ == Some("session_info") {
        label.title = usable(map.get("name"));
        return label;
    }
    if label.first_message.is_none()
        && typ == Some("message")
        && let Some(ProjectedValue::Object(msg)) = map.get("message")
        && msg.get("role").and_then(|v| v.as_str()) == Some("user")
    {
        label.first_message = usable(msg.get("content"));
    }
    label
}

/// Incremental streaming UTF-8 + JSONL projection parser for Pi session labels.
#[derive(Debug, Clone)]
pub struct PiLabelParser {
    label: PiLabel,
    projection: Projection,
    utf8_pending: Vec<u8>,
    malformed_utf8: bool,
}

impl Default for PiLabelParser {
    fn default() -> Self {
        Self::new()
    }
}

impl PiLabelParser {
    pub fn new() -> Self {
        Self {
            label: PiLabel::default(),
            projection: Projection::new(),
            utf8_pending: Vec::new(),
            malformed_utf8: false,
        }
    }

    /// Feed raw bytes from a Pi JSONL transcript. Newline (`0x0A`) separates records.
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut start = 0usize;
        while start < bytes.len() {
            let newline = bytes[start..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|p| start + p);
            let end = newline.unwrap_or(bytes.len());
            let chunk = &bytes[start..end];
            if !self.malformed_utf8 {
                self.decode_and_feed(chunk, newline.is_none());
            }
            let Some(nl) = newline else {
                break;
            };
            let record = if self.malformed_utf8 {
                None
            } else {
                self.projection.complete()
            };
            let prev = std::mem::take(&mut self.label);
            self.label = apply(prev, record);
            self.projection = Projection::new();
            self.utf8_pending.clear();
            self.malformed_utf8 = false;
            start = nl + 1;
        }
    }

    fn decode_and_feed(&mut self, chunk: &[u8], stream: bool) {
        if self.utf8_pending.is_empty() {
            match std::str::from_utf8(chunk) {
                Ok(valid) => {
                    self.projection.feed(valid);
                    return;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0
                        && let Ok(valid) = std::str::from_utf8(&chunk[..valid_up_to])
                    {
                        self.projection.feed(valid);
                    }
                    if err.error_len().is_some() || !stream {
                        self.malformed_utf8 = true;
                        return;
                    }
                    self.utf8_pending.extend_from_slice(&chunk[valid_up_to..]);
                    return;
                }
            }
        }

        let mut combined = Vec::with_capacity(self.utf8_pending.len() + chunk.len());
        combined.extend_from_slice(&self.utf8_pending);
        combined.extend_from_slice(chunk);
        self.utf8_pending.clear();
        match std::str::from_utf8(&combined) {
            Ok(valid) => self.projection.feed(valid),
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0
                    && let Ok(valid) = std::str::from_utf8(&combined[..valid_up_to])
                {
                    self.projection.feed(valid);
                }
                if err.error_len().is_some() || !stream {
                    self.malformed_utf8 = true;
                    return;
                }
                self.utf8_pending
                    .extend_from_slice(&combined[valid_up_to..]);
            }
        }
    }

    /// Return only the header parsed so far (title and first_message stay `None`).
    pub fn partial(&self) -> PiLabel {
        PiLabel {
            header: self.label.header.clone(),
            title: None,
            first_message: None,
        }
    }

    /// Finalize once at EOF: accepts a complete trailing record without a newline,
    /// but discards cut UTF-8 sequences.
    pub fn finish(&mut self) -> PiLabel {
        if self.malformed_utf8 || !self.utf8_pending.is_empty() {
            return self.label.clone();
        }
        let record = self.projection.complete();
        let prev = std::mem::take(&mut self.label);
        self.label = apply(prev, record);
        self.label.clone()
    }
}
