//! Client socket connection state, backpressure queue, and clean disconnect handling.
//!
//! Ported from `ConnectionState`, `send`, and `flush` in `server/herdr-core/adapter.ts`.
//! Guarantees:
//! - Strict FIFO frame ordering even under partial writes and backpressure.
//! - Zero swallowed write/end errors: any sink failure marks the connection closed, clears queued
//!   bytes, and returns [`AdapterEventsError::WriteFailed`].
//! - Clean disconnect cleanup: `on_close` always returns the active subscription ID (if any) so the
//!   caller releases `hc` stream channels, `PanePlaces` hearing counts, and layout watchers.
//! - Safe UTF-8 boundary handling via `ovis_herdr_core_proto::LineReader` bounded by `LINE_BYTES`.

use std::collections::VecDeque;

use ovis_herdr_client::LINE_BYTES;
use ovis_herdr_core_proto::LineReader;

use crate::error::AdapterEventsError;

/// Abstract writable socket sink for [`ConnectionState::send`] and [`ConnectionState::flush`].
pub trait SocketSink {
    /// Attempts to write `bytes`, returning the number of bytes accepted by the transport.
    ///
    /// Returning `Ok(0)` indicates backpressure (kernel buffer full); the caller retains the
    /// remaining bytes in its FIFO queue until the next `drain` / [`ConnectionState::flush`].
    fn write(&mut self, bytes: &[u8]) -> Result<usize, AdapterEventsError>;

    /// Gracefully ends/half-closes the socket after all queued bytes have been written.
    fn end(&mut self) -> Result<(), AdapterEventsError>;
}

/// Outcome of feeding incoming client bytes into [`ConnectionState::feed_chunk`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionReadOutcome {
    /// No complete first request line arrived in this chunk (or a request was already processed).
    None,
    /// The single request line accepted on this connection.
    RequestLine(String),
    /// An incoming request line exceeded [`LINE_BYTES`]; the connection should end.
    Oversize { bytes: usize },
}

/// Per-connection framing, backpressure write queue, and subscription lifecycle state
/// (`ConnectionState` in `adapter.ts`).
#[derive(Debug)]
pub struct ConnectionState {
    reader: LineReader,
    first_request_pending: bool,
    queue: VecDeque<Vec<u8>>,
    ending: bool,
    closed: bool,
    subscription_id: Option<u64>,
}

impl Default for ConnectionState {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionState {
    /// Creates a new [`ConnectionState`] bounded by [`LINE_BYTES`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_line_limit(LINE_BYTES)
    }

    /// Creates a new [`ConnectionState`] with a custom incoming request line byte limit.
    #[must_use]
    pub fn with_line_limit(limit: usize) -> Self {
        Self {
            reader: LineReader::new(limit),
            first_request_pending: true,
            queue: VecDeque::new(),
            ending: false,
            closed: false,
            subscription_id: None,
        }
    }

    /// Returns `true` if the connection is closed.
    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns `true` if the connection will end once its write queue drains.
    #[must_use]
    pub const fn is_ending(&self) -> bool {
        self.ending
    }

    /// Returns the number of queued outgoing byte chunks awaiting flush.
    #[must_use]
    pub fn queued_chunks(&self) -> usize {
        self.queue.len()
    }

    /// Returns the total number of queued outgoing bytes awaiting flush.
    #[must_use]
    pub fn queued_bytes(&self) -> usize {
        self.queue.iter().map(Vec::len).sum()
    }

    /// Returns the attached `hc` event subscription ID, if any.
    #[must_use]
    pub const fn subscription_id(&self) -> Option<u64> {
        self.subscription_id
    }

    /// Attaches an `hc` event subscription ID to this connection.
    pub fn set_subscription_id(&mut self, id: Option<u64>) {
        self.subscription_id = id;
    }

    /// Feeds incoming bytes from the client socket into the bounded request line reader.
    ///
    /// Matches `adapter.ts`: only the first non-empty line is accepted per connection.
    pub fn feed_chunk(&mut self, chunk: &[u8]) -> ConnectionReadOutcome {
        if self.closed {
            return ConnectionReadOutcome::None;
        }
        let res = self.reader.feed(chunk);
        if self.first_request_pending {
            if let Some(first) = res.lines.into_iter().next() {
                self.first_request_pending = false;
                return ConnectionReadOutcome::RequestLine(first.line);
            }
        }
        if let Some(bytes) = res.oversize {
            return ConnectionReadOutcome::Oversize { bytes };
        }
        ConnectionReadOutcome::None
    }

    /// Enqueues UTF-8 `text` and flushes to `sink`, optionally ending the socket once drained
    /// (`send` in `adapter.ts`).
    ///
    /// Write failures are never swallowed: on error, the connection is marked closed, queued bytes
    /// are cleared, and the error is returned.
    pub fn send(
        &mut self,
        sink: &mut dyn SocketSink,
        text: &str,
        end: bool,
    ) -> Result<(), AdapterEventsError> {
        if self.closed {
            return Ok(());
        }
        self.queue.push_back(text.as_bytes().to_vec());
        if end {
            self.ending = true;
        }
        self.flush(sink)
    }

    /// Flushes as many queued bytes as `sink` accepts without blocking (`flush` in `adapter.ts`).
    pub fn flush(&mut self, sink: &mut dyn SocketSink) -> Result<(), AdapterEventsError> {
        if self.closed {
            return Ok(());
        }
        while let Some(front) = self.queue.front_mut() {
            match sink.write(front) {
                Ok(0) => return Ok(()),
                Ok(written) if written < front.len() => {
                    front.drain(..written);
                    return Ok(());
                }
                Ok(_) => {
                    self.queue.pop_front();
                }
                Err(err) => {
                    self.closed = true;
                    self.queue.clear();
                    return Err(err);
                }
            }
        }
        if self.ending && !self.closed {
            self.closed = true;
            sink.end()?;
        }
        Ok(())
    }

    /// Marks the connection as ending and flushes any already-queued bytes to `sink`.
    pub fn end_when_drained(
        &mut self,
        sink: &mut dyn SocketSink,
    ) -> Result<(), AdapterEventsError> {
        if self.closed {
            return Ok(());
        }
        self.ending = true;
        self.flush(sink)
    }

    /// Marks the connection closed (from peer close or socket error), clears buffered outgoing
    /// bytes, and returns any attached subscription ID so the caller can clean up resources.
    pub fn on_close(&mut self) -> Option<u64> {
        self.closed = true;
        self.queue.clear();
        self.subscription_id.take()
    }
}

/// Deterministic in-memory [`SocketSink`] supporting simulated partial writes (backpressure)
/// and injected write/end failures for tests and diff drivers.
#[derive(Debug, Default, Clone)]
pub struct BufferSink {
    written: Vec<u8>,
    ended: bool,
    max_write_per_call: Option<usize>,
    fail_writes: bool,
    fail_end: bool,
}

impl BufferSink {
    /// Creates an unrestricted [`BufferSink`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Limits each `write` call to at most `max_bytes` bytes (0 simulates a full kernel buffer).
    pub fn set_max_write_per_call(&mut self, max_bytes: Option<usize>) {
        self.max_write_per_call = max_bytes;
    }

    /// Configures whether subsequent `write` calls return [`AdapterEventsError::WriteFailed`].
    pub fn set_fail_writes(&mut self, fail: bool) {
        self.fail_writes = fail;
    }

    /// Configures whether `end` returns [`AdapterEventsError::WriteFailed`].
    pub fn set_fail_end(&mut self, fail: bool) {
        self.fail_end = fail;
    }

    /// Returns all bytes written so far.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.written
    }

    /// Returns all written bytes decoded as UTF-8 (lossy).
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.written).into_owned()
    }

    /// Parses all complete newline-delimited JSON frames written to the sink.
    pub fn json_frames(&self) -> Result<Vec<serde_json::Value>, AdapterEventsError> {
        let mut frames = Vec::new();
        for line in self.text().split('\n') {
            if line.is_empty() {
                continue;
            }
            frames.push(serde_json::from_str(line)?);
        }
        Ok(frames)
    }

    /// Returns `true` if [`SocketSink::end`] was called.
    #[must_use]
    pub const fn is_ended(&self) -> bool {
        self.ended
    }
}

impl SocketSink for BufferSink {
    fn write(&mut self, bytes: &[u8]) -> Result<usize, AdapterEventsError> {
        if self.fail_writes {
            return Err(AdapterEventsError::WriteFailed {
                detail: "simulated socket write failure".to_owned(),
            });
        }
        let n = match self.max_write_per_call {
            Some(cap) => cap.min(bytes.len()),
            None => bytes.len(),
        };
        if n > 0 {
            self.written.extend_from_slice(&bytes[..n]);
        }
        Ok(n)
    }

    fn end(&mut self) -> Result<(), AdapterEventsError> {
        if self.fail_end {
            return Err(AdapterEventsError::WriteFailed {
                detail: "simulated socket end failure".to_owned(),
            });
        }
        self.ended = true;
        Ok(())
    }
}
