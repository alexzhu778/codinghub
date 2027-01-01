use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use indexmap::IndexMap;
use ovis_herdr_adapter_core::{
    painted_screen, HcError, LabelHcClient, SeenHcClient, SeenMarker, SessionLabeler,
};
use ovis_herdr_layout::types::HcTerminal;
use serde_json::{json, Value};

#[derive(Default)]
struct DriverHc {
    terminals: RefCell<HashMap<String, HcTerminal>>,
    writes: RefCell<Vec<Value>>,
    fail_label: RefCell<bool>,
}

impl SeenHcClient for DriverHc {
    fn terminal_get(&self, terminal: &str) -> Result<HcTerminal, HcError> {
        self.terminals
            .borrow()
            .get(terminal)
            .cloned()
            .ok_or_else(|| HcError::reply("not_found", format!("no terminal {terminal}")))
    }

    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError> {
        if *self.fail_label.borrow() {
            return Err(HcError::new("closed", "simulated failure"));
        }
        self.writes
            .borrow_mut()
            .push(json!({ "terminal": terminal, "labels": labels }));
        if let Some(t) = self.terminals.borrow_mut().get_mut(terminal) {
            let map = t.labels.get_or_insert_with(IndexMap::new);
            for (k, v) in labels {
                map.insert(k.clone(), v.clone());
            }
        }
        Ok(())
    }
}

impl LabelHcClient for DriverHc {
    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError> {
        SeenHcClient::terminal_label(self, terminal, labels)
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    let mut hc = DriverHc::default();
    let mut seen = SeenMarker::new();
    let mut labeler = SessionLabeler::new();

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.is_empty() {
            continue;
        }
        let Ok(cmd) = serde_json::from_str::<Value>(&line) else {
            let _ = writeln!(out, "{{\"error\":\"invalid_json\"}}");
            let _ = out.flush();
            continue;
        };
        let op = cmd.get("op").and_then(Value::as_str).unwrap_or("");
        let resp = match op {
            "reset" => {
                hc = DriverHc::default();
                seen = SeenMarker::new();
                labeler = SessionLabeler::new();
                json!({ "ok": true })
            }
            "set_terminal" => {
                let addr = cmd
                    .get("address")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let state = cmd
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("live")
                    .to_owned();
                let turn = cmd.get("turn").and_then(Value::as_u64);
                let labels: Option<IndexMap<String, String>> =
                    cmd.get("labels").and_then(Value::as_object).map(|obj| {
                        obj.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                            .collect()
                    });
                let mut t = HcTerminal::live(addr.clone(), "/work");
                t.state = state;
                t.turn = turn;
                t.labels = labels;
                hc.terminals.borrow_mut().insert(addr, t);
                json!({ "ok": true })
            }
            "set_fail_label" => {
                let fail = cmd.get("fail").and_then(Value::as_bool).unwrap_or(false);
                *hc.fail_label.borrow_mut() = fail;
                json!({ "ok": true })
            }
            "seen_observe" => {
                let addr = cmd.get("address").and_then(Value::as_str).unwrap_or("");
                let turn = cmd.get("turn").and_then(Value::as_u64).unwrap_or(0);
                let labels: IndexMap<String, String> = cmd
                    .get("labels")
                    .and_then(Value::as_object)
                    .map(|obj| {
                        obj.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                            .collect()
                    })
                    .unwrap_or_default();
                seen.observe(addr, turn, Some(&labels));
                json!({ "writes": [] })
            }
            "seen_mark" => {
                hc.writes.borrow_mut().clear();
                let addr = cmd.get("address").and_then(Value::as_str).unwrap_or("");
                let again = cmd.get("again").and_then(Value::as_bool).unwrap_or(false);
                let looked = cmd.get("looked").and_then(Value::as_u64);
                let res = seen.mark(&hc, addr, again, looked);
                let writes = hc.writes.borrow().clone();
                json!({ "ok": res.is_ok(), "writes": writes })
            }
            "seen_unread" => {
                hc.writes.borrow_mut().clear();
                let addr = cmd.get("address").and_then(Value::as_str).unwrap_or("");
                let res = seen.unread(&hc, addr);
                let writes = hc.writes.borrow().clone();
                json!({ "ok": res.is_ok(), "writes": writes })
            }
            "labeler_label" => {
                hc.writes.borrow_mut().clear();
                let addr = cmd.get("address").and_then(Value::as_str).unwrap_or("");
                let kept = cmd.get("kept").and_then(Value::as_str).unwrap_or("");
                let named: Vec<String> = cmd
                    .get("named")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let _ = labeler.label(&hc, addr, kept, &named);
                let writes = hc.writes.borrow().clone();
                json!({ "writes": writes })
            }
            "labeler_forget" => {
                let addr = cmd.get("address").and_then(Value::as_str).unwrap_or("");
                labeler.forget(addr);
                json!({ "writes": [] })
            }
            "labeler_stop" => {
                let drain = cmd.get("drain").and_then(Value::as_bool).unwrap_or(false);
                labeler.stop(drain);
                json!({ "writes": [] })
            }
            "painted_screen" => {
                let paint = cmd.get("paint").and_then(Value::as_str).unwrap_or("");
                let rows = cmd.get("rows").and_then(Value::as_u64).unwrap_or(1) as usize;
                let res = painted_screen(paint, rows);
                json!({ "screen": res })
            }
            _ => json!({ "error": "unknown_op" }),
        };
        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
    }
}
