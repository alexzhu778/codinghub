use std::collections::HashMap;

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::messages::{record, text, KeeperError};

pub const SUBMIT_TIMEOUT_MS: i64 = 5_000;

#[derive(Debug, Clone, PartialEq)]
pub enum RequestOutcome {
    Ok(Value),
    Err(KeeperError),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubmitOutcome {
    Delivered,
    Err(KeeperError),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RequestStart {
    Pending(u64),
    ImmediateErr(KeeperError),
}

#[derive(Debug, Clone, PartialEq)]
pub enum CallStatus {
    Pending,
    Submit(SubmitOutcome),
    Request(RequestOutcome),
}

struct InFlightCall {
    is_submit: bool,
}

/// Pure state-machine port of `KeeperRequests` in `server/acp/requests.ts`.
pub struct KeeperRequests<W> {
    write: W,
    next_id: u64,
    receipts: IndexMap<u64, i64>,
    in_flight: IndexMap<u64, InFlightCall>,
    submit_outcomes: HashMap<u64, SubmitOutcome>,
    request_outcomes: HashMap<u64, RequestOutcome>,
}

impl<W> KeeperRequests<W>
where
    W: FnMut(Value),
{
    pub fn new(write: W) -> Self {
        Self {
            write,
            next_id: 1,
            receipts: IndexMap::new(),
            in_flight: IndexMap::new(),
            submit_outcomes: HashMap::new(),
            request_outcomes: HashMap::new(),
        }
    }

    pub fn submit(
        &mut self,
        session_id: &str,
        prompt: &[Map<String, Value>],
        expected_mode: Option<&str>,
        now_ms: i64,
    ) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.receipts
            .insert(id, now_ms.saturating_add(SUBMIT_TIMEOUT_MS));
        self.in_flight.insert(id, InFlightCall { is_submit: true });

        let mut msg = Map::new();
        msg.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        msg.insert("id".to_owned(), json!(id));
        if let Some(mode) = expected_mode {
            msg.insert(
                "method".to_owned(),
                Value::String("_keeper/tool_prompt".to_owned()),
            );
            msg.insert("expectedMode".to_owned(), Value::String(mode.to_owned()));
        } else {
            msg.insert(
                "method".to_owned(),
                Value::String("session/prompt".to_owned()),
            );
        }
        msg.insert(
            "params".to_owned(),
            json!({
                "sessionId": session_id,
                "prompt": prompt,
            }),
        );
        (self.write)(Value::Object(msg));
        id
    }

    pub fn request(&mut self, method: &str, params: Value, aborted: bool) -> RequestStart {
        if aborted {
            return RequestStart::ImmediateErr(KeeperError::Disconnected);
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.in_flight.insert(id, InFlightCall { is_submit: false });
        (self.write)(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        RequestStart::Pending(id)
    }

    pub fn abort(&mut self, id: u64) {
        if self.in_flight.get(&id).is_some_and(|c| !c.is_submit) {
            self.in_flight.shift_remove(&id);
            self.request_outcomes
                .entry(id)
                .or_insert(RequestOutcome::Err(KeeperError::Disconnected));
        }
    }

    pub fn delivered(&mut self, key: &Value) {
        let Some(id_f64) = key.as_f64() else {
            return;
        };
        if id_f64 < 0.0 || id_f64.fract() != 0.0 {
            return;
        }
        let id = id_f64 as u64;
        if self.receipts.shift_remove(&id).is_some() {
            self.in_flight.shift_remove(&id);
            self.submit_outcomes
                .entry(id)
                .or_insert(SubmitOutcome::Delivered);
        }
    }

    pub fn answered(&mut self, message: &Map<String, Value>) {
        let Some(id_f64) = message.get("id").and_then(Value::as_f64) else {
            return;
        };
        if id_f64 < 0.0 || id_f64.fract() != 0.0 {
            return;
        }
        let id = id_f64 as u64;
        let Some(call) = self.in_flight.get(&id) else {
            return;
        };
        let is_submit = call.is_submit;
        let has_receipt = self.receipts.contains_key(&id);
        if !has_receipt {
            self.in_flight.shift_remove(&id);
        }
        if let Some(error) = message.get("error").and_then(record) {
            let code = error.get("code").and_then(Value::as_f64).unwrap_or(0.0);
            let msg = error.get("message").and_then(text).unwrap_or("error");
            let err = KeeperError::Request {
                code,
                message: msg.to_owned(),
            };
            if is_submit {
                self.receipts.shift_remove(&id);
                self.in_flight.shift_remove(&id);
                self.submit_outcomes
                    .entry(id)
                    .or_insert(SubmitOutcome::Err(err));
            } else {
                self.request_outcomes
                    .entry(id)
                    .or_insert(RequestOutcome::Err(err));
            }
        } else if !is_submit {
            let result = message.get("result").cloned().unwrap_or(Value::Null);
            self.request_outcomes
                .entry(id)
                .or_insert(RequestOutcome::Ok(result));
        }
    }

    pub fn tick(&mut self, now_ms: i64) {
        let expired: Vec<u64> = self
            .receipts
            .iter()
            .filter_map(|(&id, &deadline)| if deadline <= now_ms { Some(id) } else { None })
            .collect();
        for id in expired {
            self.receipts.shift_remove(&id);
            self.in_flight.shift_remove(&id);
            self.submit_outcomes
                .entry(id)
                .or_insert(SubmitOutcome::Err(KeeperError::Disconnected));
        }
    }

    pub fn dropped(&mut self) {
        let calls: Vec<(u64, bool)> = self
            .in_flight
            .drain(..)
            .map(|(id, call)| (id, call.is_submit))
            .collect();
        for (id, is_submit) in calls {
            if is_submit {
                self.receipts.shift_remove(&id);
                self.submit_outcomes
                    .entry(id)
                    .or_insert(SubmitOutcome::Err(KeeperError::Disconnected));
            } else {
                self.request_outcomes
                    .entry(id)
                    .or_insert(RequestOutcome::Err(KeeperError::Disconnected));
            }
        }
    }

    pub fn status(&self, id: u64) -> CallStatus {
        if let Some(outcome) = self.submit_outcomes.get(&id) {
            return CallStatus::Submit(outcome.clone());
        }
        if let Some(outcome) = self.request_outcomes.get(&id) {
            return CallStatus::Request(outcome.clone());
        }
        CallStatus::Pending
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn receipts_count(&self) -> usize {
        self.receipts.len()
    }
}
