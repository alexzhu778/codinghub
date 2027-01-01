//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/event-stream.ts`.
//!
//! Reads `hc`'s newline-delimited JSON event stream using `ovis_herdr_core_proto::LineReader`
//! with a 4 MiB line limit (`EVENT_LINE_BYTES`), preserving split multi-byte UTF-8 sequences
//! across chunk boundaries and surfacing `missed` resyncs, invalid JSON, oversize lines, and
//! clean stream closures.

use ovis_herdr_adapter_core::{HcError, HcEvent};
use ovis_herdr_core_proto::LineReader;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A status or layout notification must fit in 4 MiB, even across `hc` frames (`EVENT_LINE_BYTES`).
pub const EVENT_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Fresh snapshot sent by `hc` with a `missed` notification (`MissedSnapshot`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissedSnapshot {
    pub seq: i64,
    pub terminals: Vec<Value>,
}

/// Signals produced by feeding bytes into [`EventStream`] or closing it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "signal", rename_all = "snake_case")]
pub enum EventStreamSignal {
    /// Any non-empty line arrived (event, heartbeat, `missed`, or invalid JSON): stream is alive.
    Heard,
    /// One `hc` event notification (`method: "event"`), with optional numeric `seq`.
    Event { event: HcEvent, seq: Option<i64> },
    /// Stream state can no longer be trusted (`missed`, invalid JSON, or stream closed).
    Resync {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        missed: Option<MissedSnapshot>,
    },
    /// A line exceeded the byte limit (`EVENT_LINE_BYTES`); the stream ignores further bytes.
    TooLong { bytes: usize },
}

/// Result of opening `events.subscribe` on `hc`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventStreamOpenResult {
    pub channel_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    #[serde(default)]
    pub terminals: Vec<Value>,
}

/// Minimal `hc` stream-open/close surface required by [`open_event_stream`].
pub trait HcEventStreamClient {
    /// Opens `events.subscribe` on `hc`, returning the channel ID and initial terminal snapshot.
    fn open_event_stream(&self) -> Result<EventStreamOpenResult, HcError>;

    /// Closes an open `events.subscribe` channel on `hc`.
    fn close_event_stream(&self, channel_id: u64) -> Result<(), HcError>;
}

fn parse_seq(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).ok();
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
            return Some(f as i64);
        }
    }
    None
}

/// Bounded streaming line reader and JSON frame decoder for `hc`'s `events.subscribe` stream.
#[derive(Debug, Clone)]
pub struct EventStream {
    reader: LineReader,
}

impl Default for EventStream {
    fn default() -> Self {
        Self::new()
    }
}

impl EventStream {
    /// Creates an [`EventStream`] enforcing [`EVENT_LINE_BYTES`] (4 MiB).
    #[must_use]
    pub fn new() -> Self {
        Self::with_limit(EVENT_LINE_BYTES)
    }

    /// Creates an [`EventStream`] with a custom byte limit per line.
    #[must_use]
    pub fn with_limit(limit: usize) -> Self {
        Self {
            reader: LineReader::new(limit),
        }
    }

    /// Returns the configured byte limit per line.
    #[must_use]
    pub const fn limit(&self) -> usize {
        self.reader.limit()
    }

    /// Returns `true` if the stream latched into a failed oversize state.
    #[must_use]
    pub const fn is_failed(&self) -> bool {
        self.reader.is_failed()
    }

    /// Returns the number of partial-line bytes currently buffered.
    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.reader.held_bytes()
    }

    /// Feeds raw bytes from `hc` into the stream and returns all [`EventStreamSignal`]s in order.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<EventStreamSignal> {
        let res = self.reader.feed(chunk);
        let mut signals = Vec::new();

        for item in res.lines {
            signals.push(EventStreamSignal::Heard);
            let Ok(message) = serde_json::from_str::<Value>(&item.line) else {
                signals.push(EventStreamSignal::Resync { missed: None });
                continue;
            };
            let Some(obj) = message.as_object() else {
                continue;
            };
            let method = obj.get("method").and_then(Value::as_str);
            let params = obj.get("params");

            if method == Some("missed") {
                let missed = params.and_then(Value::as_object).and_then(|p| {
                    let seq = parse_seq(p.get("seq"))?;
                    let terminals = p.get("terminals")?.as_array()?.clone();
                    Some(MissedSnapshot { seq, terminals })
                });
                signals.push(EventStreamSignal::Resync { missed });
                continue;
            }

            if method != Some("event") {
                continue;
            }
            let Some(params_obj) = params.and_then(Value::as_object) else {
                continue;
            };
            let Some(event_type) = params_obj.get("type").and_then(Value::as_str) else {
                continue;
            };

            let event = HcEvent {
                event_type: event_type.to_owned(),
                terminal: params_obj
                    .get("terminal")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                machine: params_obj
                    .get("machine")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                data: params_obj.get("data").and_then(Value::as_object).cloned(),
            };
            let seq = parse_seq(params_obj.get("seq"));
            signals.push(EventStreamSignal::Event { event, seq });
        }

        if let Some(bytes) = res.oversize {
            signals.push(EventStreamSignal::TooLong { bytes });
        }

        signals
    }

    /// Signals that the underlying `hc` stream closed (`onClose: () => on.resync()`).
    #[must_use]
    pub fn on_close(&self) -> EventStreamSignal {
        EventStreamSignal::Resync { missed: None }
    }
}

/// Opens `hc`'s `events.subscribe` stream and pairs the result with a fresh [`EventStream`].
pub fn open_event_stream<H: HcEventStreamClient + ?Sized>(
    hc: &H,
) -> Result<(EventStream, EventStreamOpenResult), HcError> {
    let opened = hc.open_event_stream()?;
    Ok((EventStream::new(), opened))
}
