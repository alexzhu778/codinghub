//! NDJSON terminal watch stream parser and read-only pane watch session management.
//!
//! 1:1 port of Ovis `server/watch.ts`.

use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::command::{CommandError, CommandRunner, CommandSpec, OutputCapMode};
use crate::js_blank::is_js_blank;

/// Maximum stderr tail characters retained from an observe child process.
pub const STDERR_TAIL_CHARS: usize = 4_096;
/// Default grace period before force-killing an observe child process.
pub const KILL_GRACE_MS: u64 = 1_000;
/// Maximum allowed terminal grid width or height.
pub const MAX_WATCH_DIMENSION: u32 = 1_000;

/// Strongly-typed error returned by watch validation or execution.
#[derive(Debug, Error)]
pub enum WatchError {
    /// Grid dimensions are not integers in `1..=1000`.
    #[error("cols and rows must be integers in 1..1000")]
    InvalidGeometry,
    /// Underlying observer command failed to run.
    #[error("watch observer command failed: {0}")]
    Command(#[from] CommandError),
}

impl WatchError {
    /// Machine-readable Ovis error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidGeometry => "invalid_geometry",
            Self::Command(_) => "watch_failed",
        }
    }
}

/// Event emitted by [`WatchStreamParser`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatchEvent {
    /// Decoded ANSI frame bytes.
    Frame { data: String },
    /// Screen snapshot or delta frame with validated grid dimensions.
    Screen {
        data: String,
        cols: u32,
        rows: u32,
        full: bool,
    },
    /// Stream terminated via `terminal.closed`.
    End { reason: Option<String> },
}

/// Incremental UTF-8 streaming decoder matching WHATWG `TextDecoder` (non-fatal replacement mode).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct StreamingUtf8Decoder {
    pending: Vec<u8>,
}

impl StreamingUtf8Decoder {
    fn decode(&mut self, input: &[u8], stream: bool) -> String {
        let mut combined = Vec::with_capacity(self.pending.len() + input.len());
        combined.extend_from_slice(&self.pending);
        combined.extend_from_slice(input);
        self.pending.clear();

        let mut out = String::new();
        let mut cursor = combined.as_slice();

        while !cursor.is_empty() {
            match std::str::from_utf8(cursor) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0
                        && let Ok(valid) = std::str::from_utf8(&cursor[..valid_up_to])
                    {
                        out.push_str(valid);
                    }
                    let rest = &cursor[valid_up_to..];
                    if let Some(error_len) = err.error_len() {
                        out.push('\u{FFFD}');
                        cursor = &rest[error_len..];
                    } else {
                        // Incomplete sequence at the end of the buffer.
                        if stream {
                            self.pending.extend_from_slice(rest);
                        } else {
                            out.push('\u{FFFD}');
                        }
                        break;
                    }
                }
            }
        }
        out
    }

    fn flush(&mut self) -> String {
        self.decode(&[], false)
    }
}

/// Lenient base64 decoder matching Node/Bun `Buffer.from(str, "base64")`.
fn decode_base64_lenient(input: &str) -> Vec<u8> {
    let mut cleaned = Vec::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => cleaned.push(b),
            b'-' => cleaned.push(b'+'),
            b'_' => cleaned.push(b'/'),
            b'=' => break,
            _ => {}
        }
    }
    let rem = cleaned.len() % 4;
    if rem == 1 {
        cleaned.pop();
    } else if rem == 2 {
        cleaned.push(b'=');
        cleaned.push(b'=');
    } else if rem == 3 {
        cleaned.push(b'=');
    }
    BASE64_STANDARD.decode(&cleaned).unwrap_or_default()
}

fn json_integer_in_range(value: Option<&Value>, min: u32, max: u32) -> Option<u32> {
    let num = value?.as_number()?;
    if let Some(u) = num.as_u64() {
        if u >= u64::from(min) && u <= u64::from(max) {
            return u32::try_from(u).ok();
        }
        return None;
    }
    if let Some(f) = num.as_f64()
        && f.is_finite()
        && f.fract() == 0.0
        && f >= f64::from(min)
        && f <= f64::from(max)
    {
        return Some(f as u32);
    }
    None
}

/// Validate watch grid dimensions (`cols` and `rows` must be JSON integers in `1..=1000`).
pub fn validate_watch_geometry(cols: &Value, rows: &Value) -> Result<(u32, u32), WatchError> {
    let c = json_integer_in_range(Some(cols), 1, MAX_WATCH_DIMENSION)
        .ok_or(WatchError::InvalidGeometry)?;
    let r = json_integer_in_range(Some(rows), 1, MAX_WATCH_DIMENSION)
        .ok_or(WatchError::InvalidGeometry)?;
    Ok((c, r))
}

/// Streaming NDJSON parser for `herdr terminal session observe` stdout.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WatchStreamParser {
    pending: String,
    decoder: StreamingUtf8Decoder,
    ended: bool,
}

impl WatchStreamParser {
    /// Create a new parser in its initial state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the parser has already observed `terminal.closed`.
    #[must_use]
    pub const fn is_ended(&self) -> bool {
        self.ended
    }

    /// Feed an arbitrary UTF-8 chunk and return any emitted [`WatchEvent`]s in order.
    pub fn push(&mut self, chunk: &str) -> Vec<WatchEvent> {
        let mut events = Vec::new();
        if self.ended {
            return events;
        }
        self.pending.push_str(chunk);
        let pending = std::mem::take(&mut self.pending);
        let mut start = 0usize;
        while let Some(rel) = pending[start..].find('\n') {
            let newline = start + rel;
            self.process_line(&pending[start..newline], &mut events);
            start = newline + 1;
            if self.ended {
                break;
            }
        }
        if !self.ended {
            self.pending = pending[start..].to_string();
        }
        events
    }

    /// Flush any buffered trailing line and incomplete UTF-8 bytes at EOF.
    pub fn finish(&mut self) -> Vec<WatchEvent> {
        let mut events = Vec::new();
        if self.ended {
            return events;
        }
        let remainder = std::mem::take(&mut self.pending);
        self.process_line(&remainder, &mut events);
        if !self.ended {
            self.flush_decoder(&mut events);
        }
        events
    }

    fn flush_decoder(&mut self, events: &mut Vec<WatchEvent>) {
        let data = self.decoder.flush();
        if !data.is_empty() {
            events.push(WatchEvent::Frame { data });
        }
    }

    fn process_line(&mut self, line: &str, events: &mut Vec<WatchEvent>) {
        if is_js_blank(line) {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let Some(obj) = record.as_object() else {
            return;
        };
        let Some(msg_type) = obj.get("type").and_then(Value::as_str) else {
            return;
        };

        if msg_type == "terminal.frame"
            && obj.get("encoding").and_then(Value::as_str) == Some("ansi")
        {
            if let Some(b64) = obj.get("bytes").and_then(Value::as_str) {
                let raw = decode_base64_lenient(b64);
                let data = self.decoder.decode(&raw, true);
                if let (Some(width), Some(height)) = (
                    json_integer_in_range(obj.get("width"), 1, MAX_WATCH_DIMENSION),
                    json_integer_in_range(obj.get("height"), 1, MAX_WATCH_DIMENSION),
                ) {
                    let full = obj.get("full").and_then(Value::as_bool) == Some(true);
                    events.push(WatchEvent::Screen {
                        data: data.clone(),
                        cols: width,
                        rows: height,
                        full,
                    });
                }
                if !data.is_empty() {
                    events.push(WatchEvent::Frame { data });
                }
            }
        } else if msg_type == "terminal.closed" {
            self.ended = true;
            self.flush_decoder(events);
            let reason = obj
                .get("reason")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            events.push(WatchEvent::End { reason });
        }
    }
}

/// Configuration for observing a terminal pane via `herdr terminal session observe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneWatchOptions {
    pub pane_id: String,
    pub cols: u32,
    pub rows: u32,
    pub socket_path: String,
    pub herdr_bin: Option<String>,
    pub kill_grace_ms: Option<u64>,
    pub deadline_ms: Option<u64>,
}

/// Build the argv-based [`CommandSpec`] for `herdr terminal session observe`.
#[must_use]
pub fn build_pane_watch_spec(options: &PaneWatchOptions) -> CommandSpec {
    let program = options
        .herdr_bin
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("herdr")
        .to_string();
    CommandSpec {
        program,
        args: vec![
            "terminal".to_string(),
            "session".to_string(),
            "observe".to_string(),
            options.pane_id.clone(),
            "--cols".to_string(),
            options.cols.to_string(),
            "--rows".to_string(),
            options.rows.to_string(),
        ],
        cwd: None,
        env_set: vec![("HERDR_SOCKET_PATH".to_string(), options.socket_path.clone())],
        env_remove: Vec::new(),
        max_stdout_bytes: 16 * 1024 * 1024,
        stdout_cap_mode: OutputCapMode::HeadCap,
        max_stderr_bytes: STDERR_TAIL_CHARS * 4,
        deadline_ms: options.deadline_ms.unwrap_or(30_000),
    }
}

/// Outcome of running a pane watch command through a [`CommandRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneWatchRunResult {
    pub exit_code: Option<i32>,
    pub frames: Vec<String>,
    pub ended: bool,
    pub end_reason: Option<String>,
    pub stderr_tail: String,
}

/// Run a pane watch session via [`CommandRunner`], parsing stdout through [`WatchStreamParser`].
pub fn run_pane_watch(
    options: &PaneWatchOptions,
    runner: &dyn CommandRunner,
) -> Result<PaneWatchRunResult, WatchError> {
    if options.cols == 0
        || options.cols > MAX_WATCH_DIMENSION
        || options.rows == 0
        || options.rows > MAX_WATCH_DIMENSION
    {
        return Err(WatchError::InvalidGeometry);
    }
    let spec = build_pane_watch_spec(options);
    let output = runner.run(&spec)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr_tail: String = {
        let chars: Vec<char> = stderr.chars().collect();
        let start = chars.len().saturating_sub(STDERR_TAIL_CHARS);
        chars[start..].iter().collect()
    };

    let mut parser = WatchStreamParser::new();
    let mut events = parser.push(&stdout);
    events.extend(parser.finish());

    let mut frames = Vec::new();
    let mut end_reason = None;
    for ev in events {
        match ev {
            WatchEvent::Frame { data } => frames.push(data),
            WatchEvent::Screen { .. } => {}
            WatchEvent::End { reason } => {
                end_reason = reason;
            }
        }
    }

    Ok(PaneWatchRunResult {
        exit_code: output.exit_code,
        frames,
        ended: true,
        end_reason,
        stderr_tail,
    })
}

/// Outbound server message matching the Ovis WebSocket watch contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WatchServerMessage {
    #[serde(rename = "watch-data")]
    WatchData { pane_id: String, data: String },
    #[serde(rename = "watch-end")]
    WatchEnd { pane_id: String },
    #[serde(rename = "error")]
    Error { code: String, message: String },
}

/// Active watch entry tracked per pane in a [`WatchSessionRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveWatch {
    pub pane_id: String,
    pub cols: u32,
    pub rows: u32,
    pub killed: bool,
    pub ended: bool,
    pub parser: WatchStreamParser,
}

/// Connection-level watch lifecycle state machine matching `watch.contract.test.ts`.
///
/// Guarantees:
/// - `unwatch` and re-`watch` at a new grid kill the previous watcher without emitting `watch-end`.
/// - `close_all` kills all watchers without emitting `watch-end`.
/// - A natural process exit or `terminal.closed` emits `watch-end` once unless already killed.
/// - Invalid geometry is rejected in-band with `invalid_geometry` without starting a watcher.
#[derive(Debug, Default)]
pub struct WatchSessionRegistry {
    watches: HashMap<String, ActiveWatch>,
}

impl WatchSessionRegistry {
    /// Create an empty watch registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently active watches.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.watches.len()
    }

    /// Look up the active watch for `pane_id`.
    #[must_use]
    pub fn get(&self, pane_id: &str) -> Option<&ActiveWatch> {
        self.watches.get(pane_id)
    }

    /// Start or replace a watch for `pane_id` at `(cols, rows)`.
    ///
    /// Replaces any existing watch for `pane_id` without emitting `watch-end`.
    pub fn start_watch(
        &mut self,
        pane_id: &str,
        cols: &Value,
        rows: &Value,
    ) -> Result<CommandSpec, WatchServerMessage> {
        let (c, r) = match validate_watch_geometry(cols, rows) {
            Ok(dims) => dims,
            Err(err) => {
                return Err(WatchServerMessage::Error {
                    code: err.code().to_string(),
                    message: err.to_string(),
                });
            }
        };

        // Mark any previous watch killed so its exit will not emit watch-end.
        if let Some(prev) = self.watches.get_mut(pane_id) {
            prev.killed = true;
        }
        self.watches.insert(
            pane_id.to_string(),
            ActiveWatch {
                pane_id: pane_id.to_string(),
                cols: c,
                rows: r,
                killed: false,
                ended: false,
                parser: WatchStreamParser::new(),
            },
        );

        Ok(build_pane_watch_spec(&PaneWatchOptions {
            pane_id: pane_id.to_string(),
            cols: c,
            rows: r,
            socket_path: String::new(),
            herdr_bin: None,
            kill_grace_ms: None,
            deadline_ms: None,
        }))
    }

    /// Feed stdout chunk from the observer for `pane_id`.
    pub fn feed_chunk(&mut self, pane_id: &str, chunk: &str) -> Vec<WatchServerMessage> {
        let mut out = Vec::new();
        let Some(watch) = self.watches.get_mut(pane_id) else {
            return out;
        };
        if watch.killed || watch.ended {
            return out;
        }
        let events = watch.parser.push(chunk);
        for ev in events {
            match ev {
                WatchEvent::Frame { data } => {
                    if !watch.killed && !watch.ended {
                        out.push(WatchServerMessage::WatchData {
                            pane_id: pane_id.to_string(),
                            data,
                        });
                    }
                }
                WatchEvent::Screen { .. } => {}
                WatchEvent::End { .. } => {
                    if !watch.killed && !watch.ended {
                        watch.ended = true;
                        out.push(WatchServerMessage::WatchEnd {
                            pane_id: pane_id.to_string(),
                        });
                    }
                }
            }
        }
        if watch.ended {
            self.watches.remove(pane_id);
        }
        out
    }

    /// Handle natural exit of the observer process for `pane_id`.
    pub fn on_process_exit(&mut self, pane_id: &str) -> Vec<WatchServerMessage> {
        let mut out = Vec::new();
        let Some(mut watch) = self.watches.remove(pane_id) else {
            return out;
        };
        if watch.killed || watch.ended {
            return out;
        }
        for ev in watch.parser.finish() {
            if let WatchEvent::Frame { data } = ev {
                out.push(WatchServerMessage::WatchData {
                    pane_id: pane_id.to_string(),
                    data,
                });
            }
        }
        watch.ended = true;
        out.push(WatchServerMessage::WatchEnd {
            pane_id: pane_id.to_string(),
        });
        out
    }

    /// Stop watching `pane_id` without emitting `watch-end`.
    pub fn unwatch(&mut self, pane_id: &str) -> bool {
        if let Some(mut watch) = self.watches.remove(pane_id) {
            watch.killed = true;
            true
        } else {
            false
        }
    }

    /// Stop all active watches (e.g., on WebSocket close) without emitting `watch-end`.
    pub fn close_all(&mut self) -> usize {
        let count = self.watches.len();
        self.watches.clear();
        count
    }
}
