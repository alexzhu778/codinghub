use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

// A fresh subscription id keeps delayed callbacks from acknowledging a later attach.
pub const OUTPUT_HIGH_BYTES: u64 = 256 * 1024;
pub const OUTPUT_LOW_BYTES: u64 = 64 * 1024;
pub const OUTPUT_HARD_BYTES: u64 = 1024 * 1024;
pub const OUTPUT_STALL_MS: u64 = 2000;
const ALT_SCREEN_MODE: &str = "1049";
/// The slowest link a joiner's replay is given time for: 32 KiB/s, about 256 kbit/s.
pub const OUTPUT_JOIN_BYTES_PER_SECOND: u64 = 32 * 1024;
pub const OUTPUT_JOIN_MAX_MS: u64 = 15_000;
/// The longest one client may hold the shared pty paused, however it acknowledges.
pub const OUTPUT_PAUSE_MAX_MS: u64 = 10_000;
/// The same bound for a client that is the pane's only viewer.
pub const OUTPUT_PAUSE_ALONE_MAX_MS: u64 = 60_000;

/// What a frame carrying `text` costs on the wire: JSON escapes every control byte, so an ESC
/// becomes six. Flow credit still counts payload bytes; this only sizes time budgets.
/// Equals `Buffer.byteLength(JSON.stringify(text))`.
pub fn wire_bytes(text: &str) -> usize {
    let mut bytes = 2; // opening and closing quotes
    for ch in text.chars() {
        let code = ch as u32;
        if code < 0x80 {
            if code >= 0x20 {
                bytes += if code == 0x22 || code == 0x5c { 2 } else { 1 };
            } else if matches!(code, 0x08 | 0x09 | 0x0a | 0x0c | 0x0d) {
                bytes += 2;
            } else {
                bytes += 6; // \u00XX
            }
        } else if code < 0x800 {
            bytes += 2;
        } else if code < 0x10000 {
            bytes += 3;
        } else {
            bytes += 4;
        }
    }
    bytes
}

/// UTF-16 variant of `wire_bytes` supporting lone surrogates, matching JS `wireBytes`.
pub fn wire_bytes_utf16(units: &[u16]) -> usize {
    let mut bytes = 2;
    let len = units.len();
    let mut i = 0;
    while i < len {
        let code = units[i];
        if code < 0x80 {
            if code >= 0x20 {
                bytes += if code == 0x22 || code == 0x5c { 2 } else { 1 };
            } else if matches!(code, 0x08 | 0x09 | 0x0a | 0x0c | 0x0d) {
                bytes += 2;
            } else {
                bytes += 6;
            }
        } else if code < 0x800 {
            bytes += 2;
        } else if (0xd800..=0xdbff).contains(&code) {
            if i + 1 < len {
                let next = units[i + 1];
                if (0xdc00..=0xdfff).contains(&next) {
                    bytes += 4;
                    i += 2;
                    continue;
                }
            }
            bytes += 6; // lone high surrogate -> \udXXX
        } else if (0xdc00..=0xdfff).contains(&code) {
            bytes += 6; // lone low surrogate -> \udXXX
        } else {
            bytes += 3;
        }
        i += 1;
    }
    bytes
}

pub fn crossing_ms(wire: u64) -> u64 {
    ((wire as u128 * 1000).div_ceil(OUTPUT_JOIN_BYTES_PER_SECOND as u128)) as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputVerdict {
    Flow,
    Pause,
    Stop,
}

#[derive(Debug, Clone, Copy)]
struct InFlight {
    end: u64,
    wire: u64,
}

#[derive(Debug, Clone)]
pub struct OutputWindow {
    id: String,
    sent: u64,
    acknowledged: u64,
    blocked: bool,
    stalled_since: Option<u64>,
    pausing_since: Option<u64>,
    join_until: Option<u64>,
    in_flight: Vec<InFlight>,
    head: usize,
}

impl OutputWindow {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            sent: 0,
            acknowledged: 0,
            blocked: false,
            stalled_since: None,
            pausing_since: None,
            join_until: None,
            in_flight: Vec::new(),
            head: 0,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn sent(&self) -> u64 {
        self.sent
    }

    pub fn acknowledged(&self) -> u64 {
        self.acknowledged
    }

    pub fn blocked(&self) -> bool {
        self.blocked
    }

    pub fn join_until(&self) -> Option<u64> {
        self.join_until
    }

    pub fn pending(&self) -> u64 {
        self.sent - self.acknowledged
    }

    pub fn write(&mut self, bytes: u64, wire: u64) -> u64 {
        self.sent += bytes;
        if wire > 0 {
            self.in_flight.push(InFlight {
                end: self.sent,
                wire,
            });
        }
        if self.pending() >= OUTPUT_HIGH_BYTES {
            self.blocked = true;
        }
        self.sent
    }

    pub fn join(&mut self, replay: &str, ahead: u64, now: u64, large: u64) {
        let budget = OUTPUT_JOIN_MAX_MS
            .min(OUTPUT_STALL_MS + crossing_ms(ahead + wire_bytes(replay) as u64));
        self.join_until = Some(now + budget + crossing_ms(large));
    }

    pub fn acknowledge(&mut self, id: &str, offset: u64) -> bool {
        if id != self.id || offset > self.sent {
            return false;
        }
        if offset > self.acknowledged {
            self.acknowledged = offset;
            self.stalled_since = None;
            self.join_until = None;
            while self.head < self.in_flight.len() && self.in_flight[self.head].end <= offset {
                self.head += 1;
            }
            if self.head > 64 && self.head * 2 > self.in_flight.len() {
                self.in_flight.drain(0..self.head);
                self.head = 0;
            }
        }
        if self.pending() <= OUTPUT_LOW_BYTES {
            self.blocked = false;
        }
        true
    }

    /// JavaScript-compatible acknowledge validating safe non-negative integers (rejects NaN,
    /// Infinity, negatives, fractions, and values > 2^53 - 1).
    pub fn acknowledge_f64(&mut self, id: &str, offset: f64) -> bool {
        const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
        if !offset.is_finite()
            || offset.fract() != 0.0
            || !(0.0..=MAX_SAFE_INTEGER).contains(&offset)
        {
            return false;
        }
        self.acknowledge(id, offset as u64)
    }

    pub fn check(&mut self, buffered: u64, now: u64, large: u64, alone: bool) -> OutputVerdict {
        let pause_max = if alone {
            OUTPUT_PAUSE_ALONE_MAX_MS
        } else {
            OUTPUT_PAUSE_MAX_MS
        };
        if buffered >= OUTPUT_HARD_BYTES {
            return OutputVerdict::Stop;
        }
        if !self.blocked && (buffered < OUTPUT_HIGH_BYTES || self.pending() <= OUTPUT_LOW_BYTES) {
            self.stalled_since = None;
            self.pausing_since = None;
            return OutputVerdict::Flow;
        }
        let stalled_since = *self.stalled_since.get_or_insert(now);
        if let Some(until) = self.join_until {
            if now < until {
                return OutputVerdict::Flow;
            }
            self.join_until = None;
        }
        let pausing_since = *self.pausing_since.get_or_insert(now);
        if large > 0 {
            self.stalled_since = None;
            return if (now as i128) - (pausing_since as i128) >= pause_max as i128 {
                OutputVerdict::Stop
            } else {
                OutputVerdict::Pause
            };
        }
        let oldest_ms = self.in_flight.get(self.head).map_or(0, |f| {
            (OUTPUT_JOIN_MAX_MS - OUTPUT_STALL_MS).min(crossing_ms(f.wire))
        });
        let deadline = OUTPUT_STALL_MS + oldest_ms;
        if (!alone && (now as i128) - (stalled_since as i128) >= deadline as i128)
            || (now as i128) - (pausing_since as i128) >= pause_max as i128
        {
            OutputVerdict::Stop
        } else {
            OutputVerdict::Pause
        }
    }
}

/// Matches `/^\x1b(\[[\x30-\x3f]*[\x20-\x2f]*)?$/` on raw bytes.
fn is_incomplete_csi(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes[0] != 0x1b {
        return false;
    }
    if bytes.len() == 1 {
        return true;
    }
    if bytes[1] != b'[' {
        return false;
    }
    let mut i = 2;
    while i < bytes.len() && (0x30..=0x3f).contains(&bytes[i]) {
        i += 1;
    }
    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
        i += 1;
    }
    i == bytes.len()
}

#[derive(Debug, Clone)]
pub struct ReplayBuffer {
    bytes: Vec<u8>,
    start: usize,
    end: usize,
    modes: IndexMap<String, char>,
    modify_other_keys: u64,
    truncated: bool,
    limit: usize,
}

impl ReplayBuffer {
    pub fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            start: 0,
            end: 0,
            modes: IndexMap::new(),
            modify_other_keys: 0,
            truncated: false,
            limit,
        }
    }

    pub fn append(&mut self, data: &str) {
        let size = data.len();
        if self.end + size > self.bytes.len() {
            self.move_buf(2 * (self.end - self.start + size));
        }
        self.bytes[self.end..self.end + size].copy_from_slice(data.as_bytes());
        self.end += size;

        let mut start = self.start.max(self.end.saturating_sub(self.limit));
        while start < self.end && (self.bytes[start] & 0xc0) == 0x80 {
            start += 1;
        }
        if start > self.start {
            if let Some(rel_esc) = self.bytes[self.start..start]
                .iter()
                .rposition(|&b| b == 0x1b)
            {
                let abs_esc = self.start + rel_esc;
                if is_incomplete_csi(&self.bytes[abs_esc..start]) {
                    start = abs_esc;
                }
            }
        }
        if start == self.start {
            return;
        }
        self.truncated = true;
        let cut = std::str::from_utf8(&self.bytes[self.start..start]).unwrap_or("");
        Self::scan_private_modes(&mut self.modes, cut);
        Self::scan_modify_other_keys(&mut self.modify_other_keys, cut);
        self.start = start;

        let kept = self.limit.max(self.end - self.start);
        if self.bytes.len() > 4 * kept {
            self.move_buf(2 * kept);
        }
    }

    fn scan_private_modes(modes: &mut IndexMap<String, char>, cut: &str) {
        let bytes = cut.as_bytes();
        let len = bytes.len();
        let mut i = 0;
        while i + 3 < len {
            if bytes[i] == 0x1b && bytes[i + 1] == b'[' && bytes[i + 2] == b'?' {
                let param_start = i + 3;
                let mut j = param_start;
                while j < len && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                    j += 1;
                }
                if j > param_start && j < len && (bytes[j] == b'h' || bytes[j] == b'l') {
                    let state = bytes[j] as char;
                    let params = &cut[param_start..j];
                    for mode in params.split(';').filter(|m| !m.is_empty()) {
                        if mode == "2026" {
                            if state == 'h' {
                                modes.shift_remove(mode);
                                modes.insert(mode.to_string(), 'l');
                            }
                            continue;
                        }
                        modes.shift_remove(mode);
                        modes.insert(mode.to_string(), state);
                    }
                    i = j + 1;
                } else {
                    i = j;
                }
            } else {
                i += 1;
            }
        }
    }

    fn scan_modify_other_keys(modify_other_keys: &mut u64, cut: &str) {
        // /\x1b\[>(4(?:;(\d*))?)?([mn])/g
        let bytes = cut.as_bytes();
        let len = bytes.len();
        let mut i = 0;
        while i + 3 < len {
            if bytes[i] == 0x1b && bytes[i + 1] == b'[' && bytes[i + 2] == b'>' {
                let mut j = i + 3;
                let mut has_resource = false;
                let mut level_range: Option<(usize, usize)> = None;
                if j < len && bytes[j] == b'4' {
                    has_resource = true;
                    j += 1;
                    if j < len && bytes[j] == b';' {
                        j += 1;
                        let lvl_start = j;
                        while j < len && bytes[j].is_ascii_digit() {
                            j += 1;
                        }
                        level_range = Some((lvl_start, j));
                    }
                }
                if j < len && (bytes[j] == b'm' || bytes[j] == b'n') {
                    let final_byte = bytes[j];
                    *modify_other_keys = if has_resource && final_byte == b'm' {
                        match level_range {
                            Some((s, e)) if s < e => cut[s..e].parse::<u64>().unwrap_or(0),
                            _ => 0,
                        }
                    } else {
                        0
                    };
                    i = j + 1;
                } else {
                    i = j;
                }
            } else {
                i += 1;
            }
        }
    }

    fn move_buf(&mut self, capacity: usize) {
        let live = self.end - self.start;
        let mut next = vec![0u8; capacity];
        next[..live].copy_from_slice(&self.bytes[self.start..self.end]);
        self.end = live;
        self.start = 0;
        self.bytes = next;
    }

    pub fn text(&self) -> String {
        if self.start == self.end {
            return String::new();
        }
        let mut out = String::new();
        for (mode, state) in &self.modes {
            out.push_str("\x1b[?");
            out.push_str(mode);
            out.push(*state);
        }
        if self.modify_other_keys > 0 {
            out.push_str("\x1b[>4;");
            out.push_str(&self.modify_other_keys.to_string());
            out.push('m');
        }
        out.push_str(self.recent());
        out
    }

    pub fn alternate_screen(&self) -> bool {
        self.modes.get(ALT_SCREEN_MODE) == Some(&'h')
    }

    pub fn recent(&self) -> &str {
        std::str::from_utf8(&self.bytes[self.start..self.end]).unwrap_or("")
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Backing buffer allocation length in bytes (for memory-bound verification).
    pub fn buffer_len(&self) -> usize {
        self.bytes.len()
    }
}
