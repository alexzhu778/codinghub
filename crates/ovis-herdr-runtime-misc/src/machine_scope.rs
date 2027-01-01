//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/machine-scope.ts`.
//!
//! Presents a remote machine reached through `herdr-core` (`<machine>/t3`) as if it were the
//! local core: requests are rewritten to the machine's permanent ID (`<id>/t3`, `on: <id>`),
//! responses and `events.subscribe` JSONL lines are filtered and stripped back to local
//! addresses, and every call checks that `<machine>` still maps to `<id>`.

use ovis_herdr_adapter_core::HcError;
use ovis_herdr_adapter_events::EVENT_LINE_BYTES;
use ovis_herdr_core_proto::HelloInfo;
use ovis_herdr_layout::snapshot::status_time_supported;
use serde_json::{json, Map, Value};

/// Backend RPC and stream interface wrapped by [`MachineScopedConnection`].
pub trait ScopedHcBackend {
    /// Returns the core's `hello` handshake metadata.
    fn hello(&self) -> Result<HelloInfo, HcError>;

    /// Executes a single JSON-RPC request against `herdr-core`.
    fn call(&self, method: &str, params: &Value, timeout_ms: Option<u64>)
        -> Result<Value, HcError>;

    /// Opens a streaming channel against `herdr-core` (`events.subscribe`, `terminal.attach`, ...).
    ///
    /// Returns `(channel_id, initial_result)` on success.
    fn open(
        &self,
        method: &str,
        params: &Value,
        timeout_ms: Option<u64>,
    ) -> Result<(u32, Value), HcError>;
}

/// Result of [`MachineScopedConnection::open`].
#[derive(Debug, Clone)]
pub struct ScopedOpenResult {
    /// Underlying `hc` stream channel ID.
    pub channel: u32,
    /// Scoped initial JSON result.
    pub result: Value,
    /// Whether `status_ms` timestamps are trusted for this machine pair.
    pub timed: bool,
}

/// Pure address/payload rewriting logic for a single remote machine (`MachineScopedConnection`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineScope {
    /// Human-readable machine name used by `hc` in terminal addresses (`<name>/t3`).
    pub machine: String,
    /// Permanent core ID of the remote machine (`<id>/t3`, `on: <id>`).
    pub id: String,
    prefix: String,
}

impl MachineScope {
    /// Creates a new scope for `machine` with permanent core `id`.
    #[must_use]
    pub fn new(machine: impl Into<String>, id: impl Into<String>) -> Self {
        let machine = machine.into();
        let id = id.into();
        let prefix = format!("{machine}/");
        Self {
            machine,
            id,
            prefix,
        }
    }

    /// Rewrites a local terminal address (`t3`) to the permanent remote address (`<id>/t3`).
    #[must_use]
    pub fn address(&self, local: &str) -> String {
        format!("{}/{local}", self.id)
    }

    /// Strips `<machine>/` from a core terminal address, returning `None` for other machines.
    #[must_use]
    pub fn local(&self, address: &str) -> Option<String> {
        address.strip_prefix(&self.prefix).map(str::to_owned)
    }

    /// Rewrites outgoing RPC params so terminal references and `on` target this machine's ID.
    #[must_use]
    pub fn scoped(&self, method: &str, params: &Value) -> Value {
        let mut out = match params.as_object() {
            Some(map) => map.clone(),
            None => Map::new(),
        };
        for key in ["terminal", "parent", "children_of"] {
            if let Some(local) = out.get(key).and_then(Value::as_str).map(str::to_owned) {
                out.insert(key.to_owned(), Value::String(self.address(&local)));
            }
        }
        if matches!(
            method,
            "terminal.run" | "doc.get" | "doc.set" | "machine.exec"
        ) {
            out.insert("on".to_owned(), Value::String(self.id.clone()));
        }
        Value::Object(out)
    }

    /// Rewrites a single terminal or event-data record from core format to local format.
    ///
    /// Returns `None` when the record has a string `address` belonging to another machine.
    #[must_use]
    pub fn record(&self, value: &Value, timed: bool) -> Option<Value> {
        let Some(obj) = value.as_object() else {
            return Some(value.clone());
        };
        let Some(addr_str) = obj.get("address").and_then(Value::as_str) else {
            if timed || !obj.contains_key("status_ms") {
                return Some(value.clone());
            }
            let mut rest = obj.clone();
            rest.remove("status_ms");
            return Some(Value::Object(rest));
        };
        let address = self.local(addr_str)?;
        let parent = obj
            .get("parent")
            .and_then(Value::as_str)
            .and_then(|p| self.local(p));
        let status_ms = obj.get("status_ms").cloned();

        let mut rest = obj.clone();
        rest.remove("parent");
        rest.remove("status_ms");
        rest.insert("address".to_owned(), Value::String(address));
        if timed {
            if let Some(ms) = status_ms {
                rest.insert("status_ms".to_owned(), ms);
            }
        }
        match parent {
            Some(local_parent) => {
                rest.insert("parent".to_owned(), Value::String(local_parent));
            }
            None => {
                rest.insert("parent".to_owned(), Value::Null);
            }
        }
        Some(Value::Object(rest))
    }

    /// Filters and rewrites an RPC response payload to contain only this machine's records.
    #[must_use]
    pub fn mine(&self, method: &str, result: &Value, timed: bool) -> Value {
        let Some(obj) = result.as_object() else {
            return result.clone();
        };
        if let Some(terminals) = obj.get("terminals").and_then(Value::as_array) {
            let mut rest = obj.clone();
            rest.remove("machines");
            let filtered: Vec<Value> = terminals
                .iter()
                .filter_map(|t| self.record(t, timed))
                .collect();
            rest.insert("terminals".to_owned(), Value::Array(filtered));
            return Value::Object(rest);
        }
        if matches!(method, "terminal.get" | "terminal.run") {
            return self.record(result, timed).unwrap_or(Value::Null);
        }
        result.clone()
    }

    /// Filters and rewrites a single JSONL line from `events.subscribe`.
    ///
    /// Non-JSON lines and non-event notifications (e.g. `missed`) pass through unchanged.
    #[must_use]
    pub fn event_line(&self, line: &str, timed: bool) -> Option<String> {
        let Ok(Value::Object(mut message)) = serde_json::from_str::<Value>(line) else {
            return Some(line.to_owned());
        };
        if message.get("method").and_then(Value::as_str) != Some("event") {
            return Some(line.to_owned());
        }
        let Some(Value::Object(mut params)) = message.remove("params") else {
            return Some(line.to_owned());
        };
        let terminal = params.remove("terminal");
        let machine = params.remove("machine");
        let data = params.remove("data");

        let mut own = params;
        if let Some(Value::String(term)) = terminal {
            let local = self.local(&term)?;
            own.insert("terminal".to_owned(), Value::String(local));
        } else if machine.as_ref().and_then(Value::as_str) == Some(self.machine.as_str()) {
            // Document event for this machine: strip `machine` so it looks local.
        } else {
            return None;
        }

        if let Some(d) = data {
            let rec = self.record(&d, timed)?;
            own.insert("data".to_owned(), rec);
        }
        message.insert("params".to_owned(), Value::Object(own));
        serde_json::to_string(&Value::Object(message)).ok()
    }
}

/// Streaming JSONL event-line filter preserving [`EVENT_LINE_BYTES`] oversize passthrough
/// semantics (`MachineScopedConnection.eventLines` in `machine-scope.ts`).
#[derive(Debug, Default, Clone)]
pub struct EventLineFilter {
    pending_bytes: Vec<u8>,
    pending_text: String,
}

impl EventLineFilter {
    /// Creates an empty event-line filter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds raw bytes from `hc`'s `events.subscribe` channel and returns filtered bytes to
    /// forward downstream.
    pub fn feed(&mut self, payload: &[u8], scope: &MachineScope, timed: bool) -> Vec<u8> {
        self.pending_bytes.extend_from_slice(payload);
        let decoded = decode_utf8_prefix(&mut self.pending_bytes);
        self.pending_text.push_str(&decoded);

        if self.pending_text.len() > EVENT_LINE_BYTES && !self.pending_text.contains('\n') {
            let raw = std::mem::take(&mut self.pending_text).into_bytes();
            return raw;
        }

        let mut lines: Vec<&str> = self.pending_text.split('\n').collect();
        let tail = lines.pop().unwrap_or("").to_owned();
        let mut kept: Vec<String> = Vec::new();
        for line in lines {
            if let Some(event) = scope.event_line(line, timed) {
                kept.push(event);
            }
        }
        self.pending_text = tail;

        if kept.is_empty() {
            Vec::new()
        } else {
            let mut out = kept.join("\n");
            out.push('\n');
            out.into_bytes()
        }
    }
}

/// Decodes the longest valid UTF-8 prefix from `buf`, keeping an incomplete trailing multibyte
/// sequence (1..=3 bytes) for the next chunk and replacing genuinely invalid bytes with U+FFFD.
fn decode_utf8_prefix(buf: &mut Vec<u8>) -> String {
    let mut out = String::new();
    let mut idx = 0usize;
    while idx < buf.len() {
        match std::str::from_utf8(&buf[idx..]) {
            Ok(valid) => {
                out.push_str(valid);
                idx = buf.len();
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    if let Ok(s) = std::str::from_utf8(&buf[idx..idx + valid_len]) {
                        out.push_str(s);
                    }
                    idx += valid_len;
                }
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        idx += bad_len;
                    }
                    None => {
                        // Incomplete trailing UTF-8 sequence: keep remaining bytes.
                        break;
                    }
                }
            }
        }
    }
    if idx > 0 {
        buf.drain(..idx);
    }
    out
}

/// Machine-scoped wrapper over a [`ScopedHcBackend`] (`MachineScopedConnection`).
#[derive(Debug)]
pub struct MachineScopedConnection<B: ScopedHcBackend> {
    backend: B,
    scope: MachineScope,
}

impl<B: ScopedHcBackend> MachineScopedConnection<B> {
    /// Wraps `backend` scoped to remote `machine` name and permanent core `id`.
    #[must_use]
    pub fn new(backend: B, machine: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            backend,
            scope: MachineScope::new(machine, id),
        }
    }

    /// Returns the underlying [`MachineScope`].
    #[must_use]
    pub const fn scope(&self) -> &MachineScope {
        &self.scope
    }

    /// Returns a reference to the wrapped backend.
    #[must_use]
    pub const fn backend(&self) -> &B {
        &self.backend
    }

    /// Returns the remote machine name.
    #[must_use]
    pub fn machine(&self) -> &str {
        &self.scope.machine
    }

    /// Returns the permanent core ID of the remote machine.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.scope.id
    }

    /// Verifies that `machine.list` still maps `self.machine` to `self.id`, returning whether
    /// both the hub and remote machine support `status_ms` timestamps.
    pub fn still_this(&self, timeout_ms: Option<u64>) -> Result<bool, HcError> {
        let hello = self.backend.hello()?;
        let listed = self.backend.call("machine.list", &json!({}), timeout_ms)?;
        let machines = listed
            .get("machines")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for m in machines {
            let name = m.get("name").and_then(Value::as_str);
            let id = m.get("id").and_then(Value::as_str);
            if name == Some(self.scope.machine.as_str()) && id == Some(self.scope.id.as_str()) {
                let remote_version = m.get("version").and_then(Value::as_str).unwrap_or("");
                return Ok(
                    status_time_supported(&hello.version) && status_time_supported(remote_version)
                );
            }
        }
        Err(HcError::new(
            "closed",
            format!(
                "herdr-core no longer calls this machine {}: it was renamed or removed",
                self.scope.machine
            ),
        ))
    }

    /// Executes a machine-scoped RPC call.
    pub fn call(
        &self,
        method: &str,
        params: &Value,
        timeout_ms: Option<u64>,
    ) -> Result<Value, HcError> {
        let timed = if method == "machine.list" {
            false
        } else {
            self.still_this(timeout_ms)?
        };
        let scoped_params = self.scope.scoped(method, params);
        let result = self.backend.call(method, &scoped_params, timeout_ms)?;
        Ok(self.scope.mine(method, &result, timed))
    }

    /// Opens a machine-scoped stream channel (`events.subscribe`, `terminal.attach`, ...).
    pub fn open(
        &self,
        method: &str,
        params: &Value,
        timeout_ms: Option<u64>,
    ) -> Result<ScopedOpenResult, HcError> {
        let timed = self.still_this(timeout_ms)?;
        let scoped_params = self.scope.scoped(method, params);
        let (channel, result) = self.backend.open(method, &scoped_params, timeout_ms)?;
        let mine = self.scope.mine(method, &result, timed);
        Ok(ScopedOpenResult {
            channel,
            result: mine,
            timed,
        })
    }
}
