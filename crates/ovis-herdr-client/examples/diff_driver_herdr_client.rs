#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};

use ovis_herdr_client::{
    EnvMap, EventFrame, FailureViewOutput, HerdrClient, HerdrError, HerdrSubscription,
    PaneReadOptions, PaneScrollInfo, Platform, SubscribeHandlers, UnixHerdrTransport, fault_of,
    herdr_fault, herdr_rpc_count_requested, live_sessions_refused, same_socket,
    strip_vt_control_characters, terminal_attach_supported, viewport_top,
};
use serde_json::{Map, Value, json};

#[derive(Default)]
struct DiffSubHandlers {
    started: usize,
    events: Vec<Value>,
    errors: Vec<Value>,
    closed: usize,
}

impl SubscribeHandlers for DiffSubHandlers {
    fn on_event(&mut self, frame: EventFrame) {
        self.events.push(json!({
            "event": frame.event,
            "data": frame.data,
        }));
    }

    fn on_started(&mut self) {
        self.started += 1;
    }

    fn on_error(&mut self, err: HerdrError) {
        self.errors.push(json!({
            "code": err.code,
            "fromReply": err.from_reply,
            "failedCall": err.failed_call,
        }));
    }

    fn on_close(&mut self) {
        self.closed += 1;
    }
}

fn parse_env(val: &Value) -> EnvMap {
    let mut env = EnvMap::new();
    if let Some(obj) = val.as_object() {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                env.insert(k.clone(), s.to_owned());
            }
        }
    }
    env
}

fn handle_request(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "live_sessions_refused" => {
            let env = parse_env(req.get("env").unwrap_or(&Value::Null));
            json!({ "ok": live_sessions_refused(&env) })
        }
        "same_socket" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": same_socket(path, Platform::current()) })
        }
        "herdr_rpc_count_requested" => {
            let env = parse_env(req.get("env").unwrap_or(&Value::Null));
            json!({ "ok": herdr_rpc_count_requested(&env) })
        }
        "terminal_attach_supported" => {
            let caps = req.get("capabilities").and_then(Value::as_object);
            json!({ "ok": terminal_attach_supported(caps, Platform::current()) })
        }
        "viewport_top" => {
            let scroll = req
                .get("scroll")
                .filter(|v| !v.is_null())
                .and_then(|v| serde_json::from_value::<PaneScrollInfo>(v.clone()).ok());
            json!({ "ok": viewport_top(scroll.as_ref()) })
        }
        "strip_vt" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": strip_vt_control_characters(text) })
        }
        "herdr_fault" => {
            let code = req.get("code").and_then(Value::as_str).unwrap_or("");
            let message = req.get("message").and_then(Value::as_str).unwrap_or("");
            let from_reply = req
                .get("fromReply")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let failed_call = req
                .get("failedCall")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let outcome = req
                .get("outcome")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let use_view = req.get("useView").and_then(Value::as_bool).unwrap_or(false);
            let err = HerdrError::with_flags(code, message, from_reply, failed_call, outcome);
            let view = |e: &HerdrError| FailureViewOutput {
                code: format!("view_{}", e.code),
                message: format!("mapped:{}", e.code),
            };
            let out = if use_view {
                herdr_fault(&err, Some(&view))
            } else {
                herdr_fault(&err, None)
            };
            json!({
                "ok": {
                    "code": out.code,
                    "message": out.message,
                    "enumerable": err.to_enumerable_json(),
                    "outcome": err.outcome,
                    "fromReply": err.from_reply,
                    "failedCall": err.failed_call,
                }
            })
        }
        "fault_of" => {
            let is_herdr = req.get("isHerdr").and_then(Value::as_bool).unwrap_or(false);
            let code = req.get("code").and_then(Value::as_str).unwrap_or("");
            let message = req.get("message").and_then(Value::as_str).unwrap_or("");
            let failed_call = req
                .get("failedCall")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let use_view = req.get("useView").and_then(Value::as_bool).unwrap_or(false);
            let view = |e: &HerdrError| FailureViewOutput {
                code: format!("view_{}", e.code),
                message: format!("mapped:{}", e.code),
            };
            let out = if is_herdr {
                let err = HerdrError::with_flags(code, message, false, failed_call, None);
                if use_view {
                    fault_of(Ok(&err), "fallback", Some(&view))
                } else {
                    fault_of(Ok(&err), "fallback", None)
                }
            } else if use_view {
                fault_of(Err(message), code, Some(&view))
            } else {
                fault_of(Err(message), code, None)
            };
            json!({ "ok": { "code": out.code, "message": out.message } })
        }
        "rpc_call" => {
            let socket = req.get("socket").and_then(Value::as_str).unwrap_or("");
            let method = req.get("method").and_then(Value::as_str).unwrap_or("ping");
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            let timeout_ms = req.get("timeoutMs").and_then(Value::as_u64).unwrap_or(200);
            let mut client = HerdrClient::new(UnixHerdrTransport);
            match client.herdr_rpc(method, params, Some(socket), Some(timeout_ms)) {
                Ok(val) => json!({ "status": "ok", "result": val }),
                Err(err) => json!({
                    "status": "err",
                    "code": err.code,
                    "fromReply": err.from_reply,
                    "failedCall": err.failed_call,
                }),
            }
        }
        "ping_call" => {
            let socket = req.get("socket").and_then(Value::as_str).unwrap_or("");
            let mut client = HerdrClient::new(UnixHerdrTransport);
            match client.ping(Some(socket), Some(500)) {
                Ok(id) => json!({ "status": "ok", "result": id }),
                Err(err) => json!({
                    "status": "err",
                    "code": err.code,
                    "fromReply": err.from_reply,
                    "failedCall": err.failed_call,
                }),
            }
        }
        "pane_read_call" => {
            let socket = req.get("socket").and_then(Value::as_str).unwrap_or("");
            let opts = PaneReadOptions {
                pane_id: req
                    .get("paneId")
                    .and_then(Value::as_str)
                    .unwrap_or("p1")
                    .to_owned(),
                source: req
                    .get("source")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                format: req
                    .get("format")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                lines: req.get("lines").and_then(Value::as_u64).map(|n| n as u32),
                strip_ansi: req.get("stripAnsi").and_then(Value::as_bool),
                timeout_ms: Some(500),
            };
            let mut client = HerdrClient::new(UnixHerdrTransport);
            match client.pane_read(&opts, Some(socket)) {
                Ok(res) => json!({ "status": "ok", "result": res }),
                Err(err) => json!({
                    "status": "err",
                    "code": err.code,
                    "fromReply": err.from_reply,
                    "failedCall": err.failed_call,
                }),
            }
        }
        "subscribe_call" => {
            let socket = req.get("socket").and_then(Value::as_str).unwrap_or("");
            let subs = vec![HerdrSubscription::new("workspace.focused")];
            let mut client = HerdrClient::new(UnixHerdrTransport);
            let mut handlers = DiffSubHandlers::default();
            let mut sub = client.subscribe_events(&subs, &mut handlers, Some(socket));
            sub.run_to_end(300, &mut handlers);
            json!({
                "status": "ok",
                "started": handlers.started,
                "events": handlers.events,
                "errors": handlers.errors,
                "closed": handlers.closed,
            })
        }
        _ => {
            let mut m = Map::new();
            m.insert("error".to_owned(), json!(format!("unknown op: {op}")));
            Value::Object(m)
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle_request(&req),
            Err(err) => json!({ "error": format!("invalid json: {err}") }),
        };
        if let Ok(encoded) = serde_json::to_string(&resp) {
            let _ = writeln!(out, "{encoded}");
            let _ = out.flush();
        }
    }
}
