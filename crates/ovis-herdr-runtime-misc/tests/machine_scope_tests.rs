//! Unit tests for `machine_scope.rs` (`server/herdr-core/machine-scope.ts`).

use std::cell::RefCell;

use ovis_herdr_adapter_core::HcError;
use ovis_herdr_core_proto::{CoreInfo, HelloInfo};
use ovis_herdr_runtime_misc::{
    EventLineFilter, MachineScope, MachineScopedConnection, ScopedHcBackend, EVENT_LINE_BYTES,
};
use serde_json::{json, Value};

struct FakeBackend {
    hello: HelloInfo,
    machines: Value,
    calls: RefCell<Vec<(String, Value)>>,
    call_reply: Value,
    open_reply: Value,
}

impl FakeBackend {
    fn new(hub_version: &str, machines: Value) -> Self {
        Self {
            hello: HelloInfo {
                version: hub_version.to_owned(),
                core: CoreInfo {
                    id: "hub-1".into(),
                    name: "hub".into(),
                },
                methods: vec![],
                features: vec![],
                logout_warning: None,
            },
            machines,
            calls: RefCell::new(Vec::new()),
            call_reply: json!({}),
            open_reply: json!({}),
        }
    }
}

impl ScopedHcBackend for FakeBackend {
    fn hello(&self) -> Result<HelloInfo, HcError> {
        Ok(self.hello.clone())
    }

    fn call(
        &self,
        method: &str,
        params: &Value,
        _timeout_ms: Option<u64>,
    ) -> Result<Value, HcError> {
        self.calls
            .borrow_mut()
            .push((method.to_owned(), params.clone()));
        if method == "machine.list" {
            Ok(self.machines.clone())
        } else {
            Ok(self.call_reply.clone())
        }
    }

    fn open(
        &self,
        method: &str,
        params: &Value,
        _timeout_ms: Option<u64>,
    ) -> Result<(u32, Value), HcError> {
        self.calls
            .borrow_mut()
            .push((format!("open:{method}"), params.clone()));
        Ok((7, self.open_reply.clone()))
    }
}

#[test]
fn address_and_local_translate_between_machine_name_and_permanent_id() {
    let scope = MachineScope::new("lab", "core-abc");
    assert_eq!(scope.address("t3"), "core-abc/t3");
    assert_eq!(scope.local("lab/t3").as_deref(), Some("t3"));
    assert_eq!(scope.local("other/t3"), None);
    assert_eq!(scope.local("t3"), None);
}

#[test]
fn scoped_rewrites_terminal_references_and_injects_on_for_machine_methods() {
    let scope = MachineScope::new("lab", "core-abc");
    let run = scope.scoped(
        "terminal.run",
        &json!({ "parent": "t1", "children_of": "t2", "argv": ["bash"] }),
    );
    assert_eq!(run["parent"], "core-abc/t1");
    assert_eq!(run["children_of"], "core-abc/t2");
    assert_eq!(run["on"], "core-abc");

    let doc = scope.scoped("doc.get", &json!({ "name": "layout" }));
    assert_eq!(doc["on"], "core-abc");

    let exec = scope.scoped("machine.exec", &json!({ "argv": ["env"] }));
    assert_eq!(exec["on"], "core-abc");

    let get = scope.scoped("terminal.get", &json!({ "terminal": "t9" }));
    assert_eq!(get["terminal"], "core-abc/t9");
    assert!(get.get("on").is_none());
}

#[test]
fn record_and_mine_filter_other_machines_strip_machines_and_gate_status_ms() {
    let scope = MachineScope::new("lab", "core-abc");
    let listed = json!({
        "machines": [{ "id": "core-abc", "name": "lab" }],
        "terminals": [
            { "address": "lab/t1", "parent": "lab/t0", "status_ms": 1234, "state": "live" },
            { "address": "lab/t2", "parent": "other/t0", "status_ms": 5678, "state": "live" },
            { "address": "other/t3", "parent": null, "status_ms": 9999, "state": "live" },
            { "address": "t4", "parent": null, "state": "live" }
        ]
    });

    let timed = scope.mine("terminal.list", &listed, true);
    assert!(timed.get("machines").is_none());
    let terms = timed["terminals"].as_array().unwrap();
    assert_eq!(terms.len(), 2);
    assert_eq!(terms[0]["address"], "t1");
    assert_eq!(terms[0]["parent"], "t0");
    assert_eq!(terms[0]["status_ms"], 1234);
    assert_eq!(terms[1]["address"], "t2");
    assert_eq!(terms[1]["parent"], Value::Null);
    assert_eq!(terms[1]["status_ms"], 5678);

    let untimed = scope.mine("terminal.list", &listed, false);
    let terms = untimed["terminals"].as_array().unwrap();
    assert!(terms[0].get("status_ms").is_none());
    assert!(terms[1].get("status_ms").is_none());
}

#[test]
fn event_line_filters_terminal_and_machine_doc_events_and_passes_missed_through() {
    let scope = MachineScope::new("lab", "core-abc");

    // Own terminal event with data record
    let own = json!({
        "method": "event",
        "params": {
            "kind": "terminal.status",
            "terminal": "lab/t5",
            "data": { "address": "lab/t5", "parent": "lab/t1", "status_ms": 42 }
        }
    })
    .to_string();
    let rewritten: Value = serde_json::from_str(&scope.event_line(&own, false).unwrap()).unwrap();
    assert_eq!(rewritten["params"]["terminal"], "t5");
    assert_eq!(rewritten["params"]["data"]["address"], "t5");
    assert_eq!(rewritten["params"]["data"]["parent"], "t1");
    assert!(rewritten["params"]["data"].get("status_ms").is_none());

    // Own machine document event strips `machine`
    let doc_evt = json!({
        "method": "event",
        "params": { "kind": "doc.changed", "machine": "lab", "name": "layout" }
    })
    .to_string();
    let doc_out: Value = serde_json::from_str(&scope.event_line(&doc_evt, true).unwrap()).unwrap();
    assert!(doc_out["params"].get("machine").is_none());
    assert_eq!(doc_out["params"]["name"], "layout");

    // Other machine's terminal or document event is dropped
    let other_term = json!({
        "method": "event",
        "params": { "kind": "terminal.status", "terminal": "other/t5" }
    })
    .to_string();
    assert!(scope.event_line(&other_term, true).is_none());

    let local_doc = json!({
        "method": "event",
        "params": { "kind": "doc.changed", "name": "layout" }
    })
    .to_string();
    assert!(scope.event_line(&local_doc, true).is_none());

    // Non-event notification (`missed`) and invalid JSON pass through verbatim
    let missed = json!({ "method": "missed", "params": { "count": 2 } }).to_string();
    assert_eq!(
        scope.event_line(&missed, true).as_deref(),
        Some(missed.as_str())
    );
    assert_eq!(
        scope.event_line("{bad json", true).as_deref(),
        Some("{bad json")
    );
}

#[test]
fn event_line_filter_handles_split_utf8_chunks_and_oversize_passthrough() {
    let scope = MachineScope::new("lab", "core-abc");
    let mut filter = EventLineFilter::new();

    let evt = json!({
        "method": "event",
        "params": { "kind": "title", "terminal": "lab/t1", "title": "수정" }
    })
    .to_string()
        + "\n";
    let raw = evt.as_bytes();
    // Split right in the middle of a 3-byte UTF-8 character
    let split_at = evt.find('수').unwrap() + 1;
    let out1 = filter.feed(&raw[..split_at], &scope, true);
    assert!(out1.is_empty());
    let out2 = filter.feed(&raw[split_at..], &scope, true);
    let parsed: Value = serde_json::from_str(std::str::from_utf8(&out2).unwrap().trim()).unwrap();
    assert_eq!(parsed["params"]["terminal"], "t1");
    assert_eq!(parsed["params"]["title"], "수정");

    // Oversize line without newline is forwarded raw and buffer cleared
    let huge = vec![b'x'; EVENT_LINE_BYTES + 16];
    let flushed = filter.feed(&huge, &scope, true);
    assert_eq!(flushed.len(), EVENT_LINE_BYTES + 16);
}

#[test]
fn connection_call_verifies_machine_identity_and_status_time_support() {
    let mut backend = FakeBackend::new(
        "0.1.25",
        json!({ "machines": [{ "id": "core-abc", "name": "lab", "version": "0.1.25" }] }),
    );
    backend.call_reply = json!({
        "address": "lab/t1",
        "parent": null,
        "status_ms": 999
    });
    let conn = MachineScopedConnection::new(backend, "lab", "core-abc");
    let got = conn
        .call("terminal.get", &json!({ "terminal": "t1" }), None)
        .unwrap();
    assert_eq!(got["address"], "t1");
    assert_eq!(got["status_ms"], 999);
    let calls = conn.backend().calls.borrow();
    assert_eq!(calls[0].0, "machine.list");
    assert_eq!(calls[1].0, "terminal.get");
    assert_eq!(calls[1].1["terminal"], "core-abc/t1");
}

#[test]
fn connection_rejects_renamed_or_removed_machine() {
    let backend = FakeBackend::new(
        "0.1.25",
        json!({ "machines": [{ "id": "core-abc", "name": "renamed-lab", "version": "0.1.25" }] }),
    );
    let conn = MachineScopedConnection::new(backend, "lab", "core-abc");
    let err = conn.call("terminal.list", &json!({}), None).unwrap_err();
    assert_eq!(err.kind, "closed");
    assert!(err.message.contains("no longer calls this machine lab"));
}

#[test]
fn connection_open_scopes_params_and_returns_timed_flag() {
    let mut backend = FakeBackend::new(
        "0.1.25",
        json!({ "machines": [{ "id": "core-abc", "name": "lab", "version": "0.1.18" }] }),
    );
    backend.open_reply = json!({
        "terminals": [{ "address": "lab/t1", "status_ms": 100 }]
    });
    let conn = MachineScopedConnection::new(backend, "lab", "core-abc");
    let opened = conn.open("events.subscribe", &json!({}), None).unwrap();
    assert_eq!(opened.channel, 7);
    // Remote 0.1.18 does not support status_ms -> timed=false -> status_ms stripped
    assert!(!opened.timed);
    assert!(opened.result["terminals"][0].get("status_ms").is_none());
}
