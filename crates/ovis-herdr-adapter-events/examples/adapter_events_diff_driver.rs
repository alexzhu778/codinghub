//! JSONL stdin/stdout differential test driver for `ovis-herdr-adapter-events`.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use indexmap::IndexMap;
use ovis_herdr_adapter_events::{
    CoreHost, CoreModel, CoreModelCallbacks, EventStream, EventStreamSignal, HcEvent,
};
use ovis_herdr_layout::types::HcStatus;
use serde_json::{json, Value};

#[derive(Default)]
struct DriverCallbacks {
    first_turns: HashMap<String, u64>,
    observed: Vec<Value>,
    noted: Vec<Value>,
}

impl DriverCallbacks {
    fn drain_side_effects(&mut self) -> (Vec<Value>, Vec<Value>) {
        (
            std::mem::take(&mut self.observed),
            std::mem::take(&mut self.noted),
        )
    }
}

impl CoreModelCallbacks for DriverCallbacks {
    fn first_turn(&mut self, address: &str, turn: u64) -> u64 {
        *self.first_turns.entry(address.to_owned()).or_insert(turn)
    }

    fn observe_seen(&mut self, address: &str, turn: u64, labels: &IndexMap<String, String>) {
        self.observed.push(json!({
            "address": address,
            "turn": turn,
            "labels": labels,
        }));
    }

    fn note_session(
        &mut self,
        address: &str,
        status: Option<&HcStatus>,
        records: Option<&Value>,
        labels: Option<&IndexMap<String, String>>,
    ) {
        self.noted.push(json!({
            "address": address,
            "status": status,
            "records": records.cloned().unwrap_or(Value::Null),
            "labels": labels,
        }));
    }
}

fn parse_host(s: Option<&str>) -> CoreHost {
    match s {
        Some("macos") => CoreHost::Macos,
        Some("windows") => CoreHost::Windows,
        Some("elsewhere") => CoreHost::Elsewhere,
        Some("unknown") => CoreHost::Unknown,
        _ => CoreHost::Linux,
    }
}

fn signal_to_json(signal: EventStreamSignal) -> Value {
    match signal {
        EventStreamSignal::Heard => json!({ "signal": "heard" }),
        EventStreamSignal::Event { event, seq } => json!({
            "signal": "event",
            "event": event,
            "seq": seq,
        }),
        EventStreamSignal::Resync { missed } => match missed {
            Some(snap) => json!({
                "signal": "resync",
                "missed": {
                    "seq": snap.seq,
                    "terminals": snap.terminals,
                }
            }),
            None => json!({
                "signal": "resync",
                "missed": null,
            }),
        },
        EventStreamSignal::TooLong { .. } => json!({ "signal": "too_long" }),
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    let mut model = CoreModel::new(CoreHost::Linux);
    let mut cb = DriverCallbacks::default();
    let mut stream = EventStream::new();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(err) => {
                writeln!(stdout, "{}", json!({ "error": err.to_string() }))?;
                stdout.flush()?;
                continue;
            }
        };
        let op = req.get("op").and_then(Value::as_str).unwrap_or("");
        let resp = match op {
            "reset" => {
                let host = parse_host(req.get("host").and_then(Value::as_str));
                let limit = req
                    .get("stream_limit")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok());
                model = CoreModel::new(host);
                cb = DriverCallbacks::default();
                stream = match limit {
                    Some(l) => EventStream::with_limit(l),
                    None => EventStream::new(),
                };
                json!({ "ok": true })
            }
            "model_seed" => {
                let terminals = req
                    .get("terminals")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let changes = model.seed(&terminals, &mut cb);
                let (observed, noted) = cb.drain_side_effects();
                json!({
                    "changes": changes,
                    "observed": observed,
                    "noted": noted,
                })
            }
            "model_event" => {
                let ev_val = req.get("event").cloned().unwrap_or(Value::Null);
                let ev: HcEvent = match serde_json::from_value(ev_val) {
                    Ok(e) => e,
                    Err(err) => {
                        writeln!(stdout, "{}", json!({ "error": err.to_string() }))?;
                        stdout.flush()?;
                        continue;
                    }
                };
                let changes = model.event(ev, &mut cb);
                let (observed, noted) = cb.drain_side_effects();
                json!({
                    "changes": changes,
                    "observed": observed,
                    "noted": noted,
                })
            }
            "stream_feed" => {
                let bytes: Vec<u8> = req
                    .get("bytes")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                            .collect()
                    })
                    .unwrap_or_default();
                let signals: Vec<Value> = stream
                    .feed(&bytes)
                    .into_iter()
                    .map(signal_to_json)
                    .collect();
                json!({ "signals": signals })
            }
            "stream_close" => {
                let sig = signal_to_json(stream.on_close());
                json!({ "signals": [sig] })
            }
            other => json!({ "error": format!("unknown op: {other}") }),
        };

        writeln!(stdout, "{resp}")?;
        stdout.flush()?;
    }

    Ok(())
}
