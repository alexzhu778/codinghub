use serde::{Deserialize, Serialize};

/// The longest an attach's first output is held when hc never marks its first paint's end (a core before 0.1.11).
pub const ATTACH_BATCH_MAX_MS: u64 = 150;
// Even 6x JSON escaping is only 240 KiB: below the 256 KiB watermark and 1 MiB legacy relay limit,
// and one ACK can arrive in 7.5 s at 32 KiB/s, before the shared pane's 10 s pause limit.
pub const ATTACH_FRAME_BYTES: usize = 40 * 1024;
/// Live output that follows a frame within this many ms goes on with it as one frame.
pub const ATTACH_STREAM_COALESCE_MS: u64 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BatchState {
    Holding,
    Streaming,
    Closed,
}

/// Holds a herdr-core attach's first output until hc's first paint ends, and passes it on as one
/// frame. Output past the paint goes on as it comes, a burst gathered for
/// `ATTACH_STREAM_COALESCE_MS` at a time. Long replays and bursts are split into bounded frames.
///
/// Timers are clock-injected: callers pass `now` (in ms) to `push` and advance virtual/real time
/// with `tick(now)`.
#[derive(Debug, Clone)]
pub struct AttachBatch {
    held: Vec<String>,
    bytes: usize,
    state: BatchState,
    deadline_at: Option<u64>,
    gathering_at: Option<u64>,
}

impl Default for AttachBatch {
    fn default() -> Self {
        Self::new()
    }
}

impl AttachBatch {
    pub fn new() -> Self {
        Self {
            held: Vec::new(),
            bytes: 0,
            state: BatchState::Holding,
            deadline_at: None,
            gathering_at: None,
        }
    }

    pub fn state(&self) -> BatchState {
        self.state
    }

    pub fn held_bytes(&self) -> usize {
        self.bytes
    }

    pub fn deadline_armed(&self) -> bool {
        self.deadline_at.is_some()
    }

    pub fn gathering_armed(&self) -> bool {
        self.gathering_at.is_some()
    }

    pub fn next_timer_at(&self) -> Option<u64> {
        match (self.deadline_at, self.gathering_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    pub fn push(&mut self, data: &str, now: u64) -> Vec<String> {
        let mut out = Vec::new();
        if self.state == BatchState::Closed {
            return out;
        }
        let size = data.len();
        if self.state == BatchState::Streaming && size <= ATTACH_FRAME_BYTES {
            if self.gathering_at.is_none() {
                self.gathering_at = Some(now + ATTACH_STREAM_COALESCE_MS);
                out.push(data.to_string());
                return out;
            }
            if self.bytes + size > ATTACH_FRAME_BYTES {
                if let Some(frame) = self.flush() {
                    out.push(frame);
                }
            }
            self.held.push(data.to_string());
            self.bytes += size;
            if self.bytes == ATTACH_FRAME_BYTES {
                if let Some(frame) = self.flush() {
                    out.push(frame);
                }
            }
            return out;
        }
        if self.state == BatchState::Streaming {
            if let Some(frame) = self.flush() {
                out.push(frame);
            }
        }
        if self.bytes + size <= ATTACH_FRAME_BYTES {
            self.held.push(data.to_string());
            self.bytes += size;
        } else {
            let raw = data.as_bytes();
            let mut start = 0usize;
            while raw.len() - start > ATTACH_FRAME_BYTES - self.bytes {
                let mut end = start + ATTACH_FRAME_BYTES - self.bytes;
                // The next frame must start at a UTF-8 character boundary.
                while (raw[end] & 0xc0) == 0x80 {
                    end -= 1;
                }
                if end > start {
                    self.held.push(data[start..end].to_string());
                }
                if let Some(frame) = self.flush() {
                    out.push(frame);
                }
                start = end;
            }
            if self.state != BatchState::Holding {
                if self.state == BatchState::Streaming {
                    out.push(data[start..].to_string());
                }
                return out;
            }
            self.held.push(data[start..].to_string());
            self.bytes += raw.len() - start;
        }
        if self.bytes == ATTACH_FRAME_BYTES {
            if let Some(frame) = self.flush() {
                out.push(frame);
            }
        }
        if self.state == BatchState::Holding && self.deadline_at.is_none() {
            self.deadline_at = Some(now + ATTACH_BATCH_MAX_MS);
        }
        out
    }

    /// Passes on what is held, and everything after it as it comes (hc's first paint ended, or the attach did).
    pub fn end(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.state == BatchState::Closed {
            return out;
        }
        self.state = BatchState::Streaming;
        self.deadline_at = None;
        if let Some(frame) = self.flush() {
            out.push(frame);
        }
        out
    }

    pub fn cancel(&mut self) {
        self.state = BatchState::Closed;
        self.deadline_at = None;
        self.gathering_at = None;
        self.held.clear();
        self.bytes = 0;
    }

    /// Advances injected time to `now`, firing any due timers in chronological order.
    pub fn tick(&mut self, now: u64) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            let next = match (self.deadline_at, self.gathering_at) {
                (Some(d), Some(g)) if d <= now || g <= now => {
                    if d <= g {
                        Some((d, true))
                    } else {
                        Some((g, false))
                    }
                }
                (Some(d), None) if d <= now => Some((d, true)),
                (None, Some(g)) if g <= now => Some((g, false)),
                _ => None,
            };
            match next {
                Some((_, true)) => {
                    self.deadline_at = None;
                    out.extend(self.end());
                }
                Some((fire_at, false)) => {
                    self.gathering_at = None;
                    if !self.held.is_empty() {
                        if let Some(frame) = self.flush() {
                            out.push(frame);
                        }
                        self.gathering_at = Some(fire_at + ATTACH_STREAM_COALESCE_MS);
                    }
                }
                None => break,
            }
        }
        out
    }

    pub fn flush(&mut self) -> Option<String> {
        if self.held.is_empty() {
            return None;
        }
        let data = self.held.concat();
        self.held.clear();
        self.bytes = 0;
        Some(data)
    }
}
