//! Port of `work/ovis/server/mirror.ts` with pure frame builders and a deterministic
//! event-driven `MirrorSession` state machine.

use serde::{Deserialize, Serialize};

use crate::types::HerdrError;

pub const MIRROR_ACTIVE_MS: u64 = 80;
pub const MIRROR_IDLE_MS: u64 = 400;
pub const MIRROR_ECHO_MS: u64 = 15;
pub const MIRROR_WHOLE_MS: u64 = 10_000;
pub const MIRROR_QUIET_MS: u64 = 1_000;
pub const MIRROR_SIZE_MS: u64 = 2_000;
pub const MIRROR_FAILURES: u32 = 10;

fn strip_trailing_newlines(mut s: &str) -> &str {
    loop {
        if let Some(rest) = s.strip_suffix("\r\n") {
            s = rest;
        } else if let Some(rest) = s.strip_suffix('\n') {
            s = rest;
        } else {
            return s;
        }
    }
}

/// Mirrors `rowsOf(screen)` in `server/mirror.ts`:
/// `screen.replace(/(?:\r?\n)+$/, "").split(/\r?\n/)`.
#[must_use]
pub fn rows_of(screen: &str) -> Vec<&str> {
    let trimmed = strip_trailing_newlines(screen);
    let mut rows = Vec::new();
    let bytes = trimmed.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            rows.push(&trimmed[start..end]);
            start = i + 1;
        }
        i += 1;
    }
    rows.push(&trimmed[start..]);
    rows
}

fn slice_last_rows<'a, 'b>(rows: &'b [&'a str], grid_rows: Option<usize>) -> &'b [&'a str] {
    match grid_rows {
        None | Some(0) => rows,
        Some(n) => {
            let start = rows.len().saturating_sub(n);
            &rows[start..]
        }
    }
}

/// Mirrors `mirrorFrame(screen, gridRows = Infinity)` in `server/mirror.ts`.
#[must_use]
pub fn mirror_frame(screen: &str, grid_rows: Option<usize>) -> String {
    let rows = rows_of(screen);
    let sliced = slice_last_rows(&rows, grid_rows);
    format!(
        "\x1b[?25l\x1b[0m\x1b[H\x1b[2J\x1b[?7l{}\x1b[0m\x1b[?7h",
        sliced.join("\r\n")
    )
}

/// Mirrors `mirrorRows(before, after, gridRows)` in `server/mirror.ts`.
#[must_use]
pub fn mirror_rows(before: &str, after: &str, grid_rows: usize) -> String {
    let before_rows = rows_of(before);
    let after_rows = rows_of(after);
    let was = slice_last_rows(&before_rows, Some(grid_rows));
    let now = slice_last_rows(&after_rows, Some(grid_rows));
    let last = now.len() - 1;
    let mut frame = String::from("\x1b[?25l\x1b[?7l");
    let max_len = was.len().max(now.len());
    for row in 0..max_len {
        if row == last || was.get(row) == now.get(row) {
            continue;
        }
        let text = now.get(row).copied().unwrap_or("");
        frame.push_str(&format!("\x1b[{};1H\x1b[0m\x1b[2K{text}", row + 1));
    }
    let last_text = now.get(last).copied().unwrap_or("");
    frame.push_str(&format!(
        "\x1b[{};1H\x1b[0m\x1b[2K{last_text}\x1b[0m\x1b[?7h",
        last + 1
    ));
    frame
}

/// Configuration for `MirrorSession`, mirroring `MirrorOptions` timing/grid fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorConfig {
    pub cols: usize,
    pub rows: usize,
    pub has_size_probe: bool,
    pub active_ms: u64,
    pub idle_ms: u64,
    pub size_ms: u64,
    pub echo_ms: u64,
    pub whole_ms: u64,
    pub quiet_ms: u64,
}

impl MirrorConfig {
    #[must_use]
    pub fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols,
            rows,
            has_size_probe: false,
            active_ms: MIRROR_ACTIVE_MS,
            idle_ms: MIRROR_IDLE_MS,
            size_ms: MIRROR_SIZE_MS,
            echo_ms: MIRROR_ECHO_MS,
            whole_ms: MIRROR_WHOLE_MS,
            quiet_ms: MIRROR_QUIET_MS,
        }
    }
}

/// Error passed to `MirrorSession::on_read_err`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirrorReadError {
    Herdr(HerdrError),
    Other(String),
}

/// Actions emitted by `MirrorSession` for the host runtime (or test harness) to execute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MirrorAction {
    RequestSize { generation: u64 },
    RequestRead { generation: u64 },
    ScheduleTick { delay_ms: u64 },
    CancelTimer,
    Data(String),
    Resize { cols: usize, rows: usize },
    Exit(Option<i32>),
    Write(String),
}

/// Deterministic state machine mirroring `MirrorSession` in `server/mirror.ts`.
#[derive(Debug, Clone)]
pub struct MirrorSession {
    config: MirrorConfig,
    closed: bool,
    exited: bool,
    paused: bool,
    screen: Option<String>,
    sent: Option<String>,
    failures: u32,
    delay: u64,
    cols: usize,
    rows: usize,
    sized_at: u64,
    whole_at: u64,
    reading: bool,
    poked: bool,
    echoing: bool,
    patched: bool,
    changed_at: u64,
    suspended: bool,
    announce_size: bool,
    generation: u64,
}

impl MirrorSession {
    /// Creates a new `MirrorSession` and kicks off its initial tick.
    #[must_use]
    pub fn new(config: MirrorConfig, now_ms: u64) -> (Self, Vec<MirrorAction>) {
        let mut session = Self {
            delay: config.active_ms,
            cols: config.cols,
            rows: config.rows,
            sized_at: now_ms,
            config,
            closed: false,
            exited: false,
            paused: false,
            screen: None,
            sent: None,
            failures: 0,
            whole_at: 0,
            reading: false,
            poked: false,
            echoing: false,
            patched: false,
            changed_at: 0,
            suspended: false,
            announce_size: false,
            generation: 0,
        };
        let actions = session.start_tick(now_ms);
        (session, actions)
    }

    fn start_tick(&mut self, now_ms: u64) -> Vec<MirrorAction> {
        let mut actions = Vec::new();
        self.echoing = false;
        if self.closed || self.suspended {
            return actions;
        }
        let generation = self.generation;
        self.reading = true;
        if self.config.has_size_probe && now_ms.saturating_sub(self.sized_at) >= self.config.size_ms
        {
            self.sized_at = now_ms;
            actions.push(MirrorAction::RequestSize { generation });
        } else {
            actions.push(MirrorAction::RequestRead { generation });
        }
        actions
    }

    /// Invoked when the scheduled tick timer fires.
    pub fn on_timer(&mut self, now_ms: u64) -> Vec<MirrorAction> {
        self.start_tick(now_ms)
    }

    /// Invoked when `RequestSize` completes (with `Some((cols, rows))` or `None` on failure).
    pub fn on_size_result(
        &mut self,
        generation: u64,
        size: Option<(usize, usize)>,
    ) -> Vec<MirrorAction> {
        let mut actions = Vec::new();
        if self.closed || generation != self.generation {
            return actions;
        }
        if let Some((cols, rows)) = size
            && (self.announce_size || cols != self.cols || rows != self.rows)
        {
            self.announce_size = false;
            self.cols = cols;
            self.rows = rows;
            actions.push(MirrorAction::Resize { cols, rows });
            self.sent = None;
            self.screen = None;
        }
        actions.push(MirrorAction::RequestRead { generation });
        actions
    }

    /// Invoked when `RequestRead` succeeds with `screen`.
    pub fn on_read_ok(
        &mut self,
        generation: u64,
        screen: String,
        now_ms: u64,
    ) -> Vec<MirrorAction> {
        let mut actions = Vec::new();
        if self.closed || generation != self.generation {
            return actions;
        }
        self.screen = Some(screen);
        self.failures = 0;
        self.reading = false;
        if self.closed {
            return actions;
        }
        let changed = self.flush(now_ms, &mut actions);
        self.delay = if changed {
            self.config.active_ms
        } else {
            // Math.min(idle, Math.ceil(this.delay * 1.5))
            let grown = (self.delay.saturating_mul(3)).div_ceil(2);
            self.config.idle_ms.min(grown)
        };
        if changed {
            self.changed_at = now_ms;
        } else if self.screen == self.sent
            && now_ms.saturating_sub(self.changed_at) >= self.config.quiet_ms
        {
            self.settle(now_ms, &mut actions);
        }
        if self.poked {
            self.poked = false;
            self.delay = self.config.active_ms;
            self.echoing = true;
            actions.push(MirrorAction::ScheduleTick {
                delay_ms: self.config.echo_ms,
            });
            return actions;
        }
        actions.push(MirrorAction::ScheduleTick {
            delay_ms: self.delay,
        });
        actions
    }

    /// Invoked when `RequestRead` fails with `error`.
    pub fn on_read_err(
        &mut self,
        generation: u64,
        error: &MirrorReadError,
        retry_read: bool,
    ) -> Vec<MirrorAction> {
        let mut actions = Vec::new();
        if self.closed || generation != self.generation {
            return actions;
        }
        self.reading = false;
        let gone = match error {
            MirrorReadError::Herdr(err) => err.code != "connect_failed" && err.code != "timeout",
            MirrorReadError::Other(_) => false,
        };
        if !retry_read {
            if gone {
                self.closed = true;
                self.exited = true;
                actions.push(MirrorAction::Exit(None));
                return actions;
            }
            self.failures += 1;
            if self.failures >= MIRROR_FAILURES {
                self.closed = true;
                self.exited = true;
                actions.push(MirrorAction::Exit(None));
                return actions;
            }
        }
        actions.push(MirrorAction::ScheduleTick {
            delay_ms: self.config.idle_ms,
        });
        actions
    }

    fn flush(&mut self, now_ms: u64, actions: &mut Vec<MirrorAction>) -> bool {
        let Some(ref screen) = self.screen else {
            return false;
        };
        if self.paused || self.sent.as_deref() == Some(screen.as_str()) {
            return false;
        }
        let all = mirror_frame(screen, Some(self.rows));
        let due =
            self.sent.is_none() || now_ms.saturating_sub(self.whole_at) >= self.config.whole_ms;
        let rows = if due {
            None
        } else {
            self.sent
                .as_deref()
                .map(|prev| mirror_rows(prev, screen, self.rows))
        };
        let whole = rows.as_ref().is_none_or(|r| r.len() >= all.len());
        let frame = if whole { all } else { rows.unwrap_or(all) };
        if whole {
            self.whole_at = now_ms;
        }
        self.patched = !whole;
        self.sent = Some(screen.clone());
        actions.push(MirrorAction::Data(frame));
        true
    }

    fn settle(&mut self, now_ms: u64, actions: &mut Vec<MirrorAction>) {
        if !self.patched || self.paused {
            return;
        }
        let Some(ref sent) = self.sent else {
            return;
        };
        self.patched = false;
        self.whole_at = now_ms;
        actions.push(MirrorAction::Data(mirror_frame(sent, Some(self.rows))));
    }

    /// Mirrors `poke()` in `server/mirror.ts`.
    pub fn poke(&mut self) -> Vec<MirrorAction> {
        let mut actions = Vec::new();
        if self.closed || self.suspended {
            return actions;
        }
        if self.reading {
            self.poked = true;
            return actions;
        }
        if self.echoing {
            return actions;
        }
        self.echoing = true;
        actions.push(MirrorAction::CancelTimer);
        self.delay = self.config.active_ms;
        actions.push(MirrorAction::ScheduleTick {
            delay_ms: self.config.echo_ms,
        });
        actions
    }

    /// Mirrors `suspendScreen(suspended)` in `server/mirror.ts`.
    pub fn suspend_screen(&mut self, suspended: bool, now_ms: u64) -> Vec<MirrorAction> {
        let mut actions = Vec::new();
        if self.closed || self.suspended == suspended {
            return actions;
        }
        self.suspended = suspended;
        self.generation += 1;
        actions.push(MirrorAction::CancelTimer);
        self.reading = false;
        self.poked = false;
        self.echoing = false;
        self.patched = false;
        self.sent = None;
        self.screen = None;
        if !suspended {
            self.announce_size = true;
            self.sized_at = 0;
            actions.extend(self.start_tick(now_ms));
        }
        actions
    }

    /// Mirrors `get current()` in `server/mirror.ts`.
    #[must_use]
    pub fn current(&self) -> Option<String> {
        self.sent
            .as_deref()
            .map(|s| mirror_frame(s, Some(self.rows)))
    }

    /// Mirrors `write(data)` in `server/mirror.ts`.
    pub fn write(&mut self, data: String) -> Vec<MirrorAction> {
        if self.closed {
            return Vec::new();
        }
        vec![MirrorAction::Write(data)]
    }

    /// Invoked when the `Write` action resolves successfully.
    pub fn on_write_ok(&mut self) -> Vec<MirrorAction> {
        self.poke()
    }

    /// Mirrors `pause()` in `server/mirror.ts`.
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// Mirrors `resume()` in `server/mirror.ts`.
    pub fn resume(&mut self, now_ms: u64) -> Vec<MirrorAction> {
        let mut actions = Vec::new();
        if !self.paused || self.closed {
            return actions;
        }
        self.paused = false;
        let _ = self.flush(now_ms, &mut actions);
        actions
    }

    /// Mirrors `kill()` in `server/mirror.ts`.
    pub fn kill(&mut self) -> Vec<MirrorAction> {
        if self.closed {
            return Vec::new();
        }
        self.closed = true;
        self.exited = true;
        vec![MirrorAction::CancelTimer]
    }

    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    #[must_use]
    pub const fn is_exited(&self) -> bool {
        self.exited
    }

    #[must_use]
    pub const fn delay(&self) -> u64 {
        self.delay
    }

    #[must_use]
    pub const fn cols(&self) -> usize {
        self.cols
    }

    #[must_use]
    pub const fn rows(&self) -> usize {
        self.rows
    }

    #[must_use]
    pub const fn failures(&self) -> u32 {
        self.failures
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub const fn is_patched(&self) -> bool {
        self.patched
    }
}
