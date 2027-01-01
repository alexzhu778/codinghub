//! Terminal output window, replay buffer, startup probe filter, reverse-video
//! normalizer, takeover-tail guard, and herdr-core attach batching.
//!
//! All core algorithms live in `ovis-terminal-flow`; this module re-exports
//! them and provides the thin `ZstdCompressor` + `BatchTimerAction` adapters
//! needed by `ovis-core-terminals`.

pub use ovis_terminal_flow::attach_batch::{
    ATTACH_BATCH_MAX_MS, ATTACH_FRAME_BYTES, ATTACH_STREAM_COALESCE_MS,
};
pub use ovis_terminal_flow::attach_output::{
    AttachOutputTail, AttachReverseVideo, AttachStartupProbes, StartupTakeResult,
    is_takeover_exit,
};
pub use ovis_terminal_flow::output_window::{
    OUTPUT_JOIN_MAX_MS, OUTPUT_PAUSE_ALONE_MAX_MS, OUTPUT_PAUSE_MAX_MS, OUTPUT_STALL_MS,
    OutputVerdict, ReplayBuffer, wire_bytes,
};

pub const OUTPUT_HIGH_BYTES: usize = ovis_terminal_flow::output_window::OUTPUT_HIGH_BYTES as usize;
pub const OUTPUT_LOW_BYTES: usize = ovis_terminal_flow::output_window::OUTPUT_LOW_BYTES as usize;
pub const OUTPUT_HARD_BYTES: usize = ovis_terminal_flow::output_window::OUTPUT_HARD_BYTES as usize;
pub const OUTPUT_JOIN_BYTES_PER_SECOND: usize =
    ovis_terminal_flow::output_window::OUTPUT_JOIN_BYTES_PER_SECOND as usize;

pub const MAX_REPLAY_BYTES: usize = 128 * 1024;
pub const TERMINAL_ZSTD: &str = "zstd";
pub const TERMINAL_ZSTD_MIN_BYTES: usize = 256;

/// herdr 0.9's terminal teardown immediately before its own stderr diagnostic.
pub const TAKEOVER_TEARDOWN: &str = "\x1b[?1049l\x1b[?25h\x1b[0 q";
/// Full takeover diagnostic line including teardown prefix.
pub const TAKEOVER_DIAGNOSTIC: &str =
    "\x1b[?1049l\x1b[?25h\x1b[0 qherdr: server shut down: terminal attach taken over";

/// herdr 0.9.4+ `terminal attach` startup queries and bridge replies.
pub const STARTUP_PROBES: [(&str, &str); 2] =
    [("\x1b[?1016$p", "\x1b[?1016;4$y"), ("\x1b[c", "\x1b[?1;2c")];

/// Returns `true` when `compress` offers `"zstd"`.
#[must_use]
pub fn offers_zstd(compress: Option<&str>) -> bool {
    matches!(compress, Some(TERMINAL_ZSTD))
}

/// Validates a bounded UUIDv4 lowercase `receipt_resume_id` matching `RECEIPT_RESUME_ID`.
#[must_use]
pub fn is_valid_receipt_resume_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        match idx {
            8 | 13 | 18 | 23 => {
                if b != b'-' {
                    return false;
                }
            }
            14 => {
                if b != b'4' {
                    return false;
                }
            }
            19 => {
                if !matches!(b, b'8' | b'9' | b'a' | b'b') {
                    return false;
                }
            }
            _ => {
                if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
                    return false;
                }
            }
        }
    }
    true
}

/// Computes how many milliseconds `wire` bytes take at `OUTPUT_JOIN_BYTES_PER_SECOND`.
#[must_use]
pub fn crossing_ms(wire: usize) -> u64 {
    ovis_terminal_flow::output_window::crossing_ms(wire as u64)
}

/// Trait for stream compression attached to an [`OutputWindow`].
pub trait ZstdCompressor: Send + Sync {
    /// Compresses `data` into a base64-encoded zstd frame, or returns `None` if unavailable/closed.
    fn compress_base64(&mut self, data: &str) -> Option<String>;
    /// Releases compressor resources.
    fn close(&mut self);
}

/// Per-client, per-pane flow-control window delegating flow control to
/// [`ovis_terminal_flow::output_window::OutputWindow`] while carrying the optional `zstd` stream.
pub struct OutputWindow {
    inner: ovis_terminal_flow::output_window::OutputWindow,
    pub id: String,
    pub zstd: Option<Box<dyn ZstdCompressor>>,
    pub sent: usize,
    pub acknowledged: usize,
    pub blocked: bool,
    pub join_until: Option<u64>,
}

impl std::fmt::Debug for OutputWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputWindow")
            .field("id", &self.id)
            .field("has_zstd", &self.zstd.is_some())
            .field("sent", &self.sent)
            .field("acknowledged", &self.acknowledged)
            .field("blocked", &self.blocked)
            .field("join_until", &self.join_until)
            .finish()
    }
}

impl OutputWindow {
    #[must_use]
    pub fn new(id: impl Into<String>, zstd: Option<Box<dyn ZstdCompressor>>) -> Self {
        let id = id.into();
        let inner = ovis_terminal_flow::output_window::OutputWindow::new(id.clone());
        Self {
            inner,
            id,
            zstd,
            sent: 0,
            acknowledged: 0,
            blocked: false,
            join_until: None,
        }
    }

    fn sync_fields(&mut self) {
        self.sent = self.inner.sent() as usize;
        self.acknowledged = self.inner.acknowledged() as usize;
        self.blocked = self.inner.blocked();
        self.join_until = self.inner.join_until();
    }

    #[must_use]
    pub const fn pending(&self) -> usize {
        self.sent.saturating_sub(self.acknowledged)
    }

    pub fn write(&mut self, bytes: usize, wire: usize) -> usize {
        let out = self.inner.write(bytes as u64, wire as u64) as usize;
        self.sync_fields();
        out
    }

    pub fn join(&mut self, replay: &str, ahead: usize, now: u64, large: usize) {
        self.inner.join(replay, ahead as u64, now, large as u64);
        self.sync_fields();
    }

    pub fn acknowledge(&mut self, id: &str, offset: i64) -> bool {
        if offset < 0 {
            return false;
        }
        let ok = self.inner.acknowledge(id, offset as u64);
        self.sync_fields();
        ok
    }

    pub fn check(&mut self, buffered: usize, now: u64, large: usize, alone: bool) -> OutputVerdict {
        let verdict = self.inner.check(buffered as u64, now, large as u64, alone);
        self.sync_fields();
        verdict
    }

    pub fn close_compressor(&mut self) {
        if let Some(mut comp) = self.zstd.take() {
            comp.close();
        }
    }
}

/// Timer event requested by [`AttachBatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchTimerAction {
    ScheduleDeadline(u64),
    CancelDeadline,
    ScheduleGather(u64),
    CancelGather,
}

/// Adapter over [`ovis_terminal_flow::attach_batch::AttachBatch`] that translates
/// its timer state into [`BatchTimerAction`] events for `ovis-core-terminals`.
#[derive(Debug, Clone)]
pub struct AttachBatch {
    inner: ovis_terminal_flow::attach_batch::AttachBatch,
    virtual_now: u64,
}

impl Default for AttachBatch {
    fn default() -> Self {
        Self::new()
    }
}

impl AttachBatch {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: ovis_terminal_flow::attach_batch::AttachBatch::new(),
            virtual_now: 0,
        }
    }

    fn diff_timers(&self, before: (bool, bool)) -> Vec<BatchTimerAction> {
        let after = (self.inner.deadline_armed(), self.inner.gathering_armed());
        let mut timers = Vec::new();
        match (before.0, after.0) {
            (false, true) => timers.push(BatchTimerAction::ScheduleDeadline(ATTACH_BATCH_MAX_MS)),
            (true, false) => timers.push(BatchTimerAction::CancelDeadline),
            _ => {}
        }
        match (before.1, after.1) {
            (false, true) => {
                timers.push(BatchTimerAction::ScheduleGather(ATTACH_STREAM_COALESCE_MS))
            }
            (true, false) => timers.push(BatchTimerAction::CancelGather),
            _ => {}
        }
        timers
    }

    pub fn push(&mut self, data: &str) -> (Vec<String>, Vec<BatchTimerAction>) {
        let before = (self.inner.deadline_armed(), self.inner.gathering_armed());
        let out = self.inner.push(data, self.virtual_now);
        let timers = self.diff_timers(before);
        (out, timers)
    }

    pub fn end(&mut self) -> (Vec<String>, Vec<BatchTimerAction>) {
        let before = (self.inner.deadline_armed(), self.inner.gathering_armed());
        let out = self.inner.end();
        let timers = self.diff_timers(before);
        (out, timers)
    }

    pub fn on_gather_timer(&mut self) -> (Vec<String>, Vec<BatchTimerAction>) {
        let mut timers = Vec::new();
        if !self.inner.gathering_armed() {
            return (Vec::new(), timers);
        }
        self.virtual_now = self.virtual_now.saturating_add(ATTACH_STREAM_COALESCE_MS);
        let out = self.inner.tick(self.virtual_now);
        if self.inner.gathering_armed() {
            timers.push(BatchTimerAction::ScheduleGather(ATTACH_STREAM_COALESCE_MS));
        }
        (out, timers)
    }

    pub fn flush(&mut self) -> Option<String> {
        self.inner.flush()
    }

    pub fn cancel(&mut self) -> Vec<BatchTimerAction> {
        let before = (self.inner.deadline_armed(), self.inner.gathering_armed());
        self.inner.cancel();
        self.diff_timers(before)
    }
}
