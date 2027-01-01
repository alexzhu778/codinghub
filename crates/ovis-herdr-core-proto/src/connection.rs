//! Framed connection protocol, frame codec, and transport abstraction for herdr-core (`hc`).
//!
//! Ported from `server/herdr-core/connection.ts` (and `shared/logout-warning.ts`),
//! with telemetry/diagnostics cleanly decoupled and transport abstracted behind [`HcTransport`].

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub use crate::errors::{HcError, HcReplyError};

/// Protocol generation spoken by Ovis and herdr-core.
pub const HC_GENERATION: u32 = 1;
/// Default call and CLOSE timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;
/// Default hello timeout in milliseconds.
pub const HELLO_TIMEOUT_MS: u64 = 10_000;
/// Frame header length: `[channel u32 LE][kind u8][len u32 LE]`.
pub const HEADER_BYTES: usize = 9;
/// Maximum payload length for one frame and for the plain hello line (16 MiB).
pub const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

pub const FRAME_DATA: u8 = 0;
pub const FRAME_CREDIT: u8 = 1;
pub const FRAME_CLOSE: u8 = 2;
pub const FRAME_RESIZE: u8 = 3;
pub const FRAME_FOCUS: u8 = 4;
pub const FRAME_FACTS: u8 = 5;
pub const FRAME_AUTOMATIC_INPUT: u8 = 6;

/// The hello feature a core advertises when it accepts [`FRAME_AUTOMATIC_INPUT`].
pub const AUTOMATIC_INPUT_FEATURE: &str = "automatic_input";

/// A single decoded protocol frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame {
    pub channel: u32,
    pub kind: u8,
    pub payload: Vec<u8>,
}

/// Encodes a binary protocol frame: `[channel u32 LE][kind u8][len u32 LE][payload]`.
#[must_use]
pub fn encode_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u32;
    let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
    frame.extend_from_slice(&channel.to_le_bytes());
    frame.push(kind);
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// Encodes a UTF-8 string payload into a binary protocol frame.
#[must_use]
pub fn encode_frame_str(channel: u32, kind: u8, payload: &str) -> Vec<u8> {
    encode_frame(channel, kind, payload.as_bytes())
}

/// Encodes a `FRAME_CREDIT` 4-byte little-endian payload.
#[must_use]
pub const fn encode_credit_payload(bytes: u32) -> [u8; 4] {
    bytes.to_le_bytes()
}

/// Encodes a `FRAME_RESIZE` 4-byte payload (`cols u16 LE`, `rows u16 LE`).
#[must_use]
pub fn encode_resize_payload(cols: u16, rows: u16) -> [u8; 4] {
    let c = cols.to_le_bytes();
    let r = rows.to_le_bytes();
    [c[0], c[1], r[0], r[1]]
}

/// Encodes a `FRAME_FOCUS` 1-byte payload (`1` if focused, `0` otherwise).
#[must_use]
pub const fn encode_focus_payload(focused: bool) -> [u8; 1] {
    [if focused { 1 } else { 0 }]
}

/// Result of feeding a byte chunk into [`FrameReader`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FrameFeedResult {
    pub frames: Vec<Frame>,
    pub invalid: Option<String>,
}

/// Stateful framed-mode parser matching `makeFrameReader` in `connection.ts`.
#[derive(Debug, Clone, Default)]
pub struct FrameReader {
    pending: Vec<u8>,
    pending_offset: usize,
    failed: bool,
}

impl FrameReader {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn is_failed(&self) -> bool {
        self.failed
    }

    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.len().saturating_sub(self.pending_offset)
    }

    /// Feeds a chunk of bytes, returning all complete frames parsed before any error and an
    /// optional invalid-frame reason if a frame exceeded [`MAX_PAYLOAD_BYTES`].
    pub fn feed(&mut self, chunk: &[u8]) -> FrameFeedResult {
        if self.failed || chunk.is_empty() {
            return FrameFeedResult::default();
        }

        let held = self.pending_len();
        let use_pending = held > 0;
        if use_pending {
            if self.pending_offset > 0 && self.pending.capacity() - self.pending.len() < chunk.len()
            {
                self.pending.copy_within(self.pending_offset.., 0);
                self.pending.truncate(held);
                self.pending_offset = 0;
            }
            self.pending.extend_from_slice(chunk);
        }

        let buf: &[u8] = if use_pending {
            &self.pending[self.pending_offset..]
        } else {
            chunk
        };

        let mut offset = 0usize;
        let mut frames = Vec::new();
        let mut invalid: Option<String> = None;

        while buf.len() - offset >= HEADER_BYTES {
            let length = u32::from_le_bytes([
                buf[offset + 5],
                buf[offset + 6],
                buf[offset + 7],
                buf[offset + 8],
            ]) as usize;
            if length > MAX_PAYLOAD_BYTES {
                self.failed = true;
                self.pending.clear();
                self.pending_offset = 0;
                invalid = Some(format!(
                    "a {length}-byte frame is over hc's {MAX_PAYLOAD_BYTES}-byte limit"
                ));
                return FrameFeedResult { frames, invalid };
            }
            if buf.len() - offset < HEADER_BYTES + length {
                break;
            }
            let channel = u32::from_le_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
            ]);
            let kind = buf[offset + 4];
            let payload = buf[offset + HEADER_BYTES..offset + HEADER_BYTES + length].to_vec();
            frames.push(Frame {
                channel,
                kind,
                payload,
            });
            offset += HEADER_BYTES + length;
        }

        let remaining = buf.len() - offset;
        if remaining == 0 {
            self.pending.clear();
            self.pending_offset = 0;
            if self.pending.capacity() > 65536 {
                self.pending = Vec::new();
            }
        } else if use_pending {
            self.pending_offset += offset;
            if self.pending.capacity() > 65536 && remaining <= 4096 {
                let tail = self.pending[self.pending_offset..].to_vec();
                self.pending = tail;
                self.pending_offset = 0;
            }
        } else {
            self.pending.clear();
            self.pending_offset = 0;
            self.pending.extend_from_slice(&chunk[offset..]);
        }

        FrameFeedResult { frames, invalid }
    }
}

/// Reentrant wrapper around [`FrameReader`] that queues chunks fed from inside `on_frame`
/// callbacks and processes them strictly in order, matching `makeFrameReader` in `connection.ts`.
#[derive(Debug, Default)]
pub struct ReentrantFrameReader {
    inner: RefCell<ReentrantState>,
}

#[derive(Debug, Default)]
struct ReentrantState {
    reader: FrameReader,
    feeding: bool,
    queued: VecDeque<Vec<u8>>,
}

impl ReentrantFrameReader {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed<FF, FI>(&self, chunk: &[u8], on_frame: &mut FF, on_invalid: &mut FI)
    where
        FF: FnMut(Frame),
        FI: FnMut(String),
    {
        {
            let mut st = self.inner.borrow_mut();
            if st.reader.is_failed() || chunk.is_empty() {
                return;
            }
            if st.feeding {
                st.queued.push_back(chunk.to_vec());
                return;
            }
            st.feeding = true;
        }

        let mut current: Option<Vec<u8>> = Some(chunk.to_vec());
        while let Some(bytes) = current {
            let res = {
                let mut st = self.inner.borrow_mut();
                if st.reader.is_failed() {
                    break;
                }
                st.reader.feed(&bytes)
            };
            for frame in res.frames {
                if self.inner.borrow().reader.is_failed() && res.invalid.is_none() {
                    break;
                }
                on_frame(frame);
            }
            if let Some(reason) = res.invalid {
                on_invalid(reason);
                break;
            }
            current = {
                let mut st = self.inner.borrow_mut();
                if st.reader.is_failed() {
                    None
                } else {
                    st.queued.pop_front()
                }
            };
        }

        let mut st = self.inner.borrow_mut();
        st.feeding = false;
        if st.reader.is_failed() {
            st.queued.clear();
        }
    }
}

/// Warning emitted when a core reports `keeps_running_after_logout: false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogoutWarning {
    pub linger_user: Option<String>,
}

/// Ported from `shared/logout-warning.ts`.
#[must_use]
pub fn logout_warning(fields: &Map<String, Value>) -> Option<LogoutWarning> {
    if fields.get("keeps_running_after_logout") != Some(&Value::Bool(false)) {
        return None;
    }
    let linger_user = fields
        .get("logout_linger_user")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(LogoutWarning { linger_user })
}

/// Core identity inside [`HelloInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreInfo {
    pub id: String,
    pub name: String,
}

/// Parsed response to the initial `hello` handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloInfo {
    pub version: String,
    pub core: CoreInfo,
    pub methods: Vec<String>,
    pub features: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "logoutWarning")]
    pub logout_warning: Option<LogoutWarning>,
}

/// Parses the core's plain JSON-RPC `hello` reply line.
///
/// Returns `Ok(HelloInfo)` on success or `Err(reason)` matching `parseHello` in `connection.ts`.
pub fn parse_hello(text: &str) -> Result<HelloInfo, String> {
    let message: Value = serde_json::from_str(text)
        .map_err(|_| "hc answered hello with something that is not JSON".to_owned())?;

    let Some(obj) = message.as_object() else {
        return Err(format!(
            "hc speaks protocol generation undefined; Ovis speaks {HC_GENERATION}"
        ));
    };

    if let Some(err_val) = obj.get("error")
        && is_js_truthy(err_val)
    {
        let reason = err_val
            .as_object()
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("no reason given");
        return Err(format!("hc refused hello: {reason}"));
    }

    let result = obj.get("result").and_then(Value::as_object);
    let gen_val = result.and_then(|r| r.get("generation"));
    let is_gen_ok = gen_val.and_then(Value::as_u64) == Some(u64::from(HC_GENERATION))
        || gen_val.and_then(Value::as_f64) == Some(f64::from(HC_GENERATION));
    if !is_gen_ok {
        let gen_str = match gen_val {
            None => "undefined".to_owned(),
            Some(v) => js_value_to_string(v),
        };
        return Err(format!(
            "hc speaks protocol generation {gen_str}; Ovis speaks {HC_GENERATION}"
        ));
    }

    let Some(result) = result else {
        return Err("hc did not switch the connection to framed mode".to_owned());
    };

    if result.get("framed") != Some(&Value::Bool(true)) {
        return Err("hc did not switch the connection to framed mode".to_owned());
    }

    let version = result.get("version").and_then(Value::as_str);
    let core_obj = result.get("core").and_then(Value::as_object);
    let core_id = core_obj.and_then(|c| c.get("id")).and_then(Value::as_str);
    let core_name = core_obj.and_then(|c| c.get("name")).and_then(Value::as_str);

    let (Some(version), Some(id), Some(name)) = (version, core_id, core_name) else {
        return Err("hc's hello is missing its version or core".to_owned());
    };

    let extract_strings = |key: &str| -> Vec<String> {
        result
            .get(key)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };

    Ok(HelloInfo {
        version: version.to_owned(),
        core: CoreInfo {
            id: id.to_owned(),
            name: name.to_owned(),
        },
        methods: extract_strings("methods"),
        features: extract_strings("features"),
        logout_warning: logout_warning(result),
    })
}

fn is_js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn js_value_to_string(v: &Value) -> String {
    match v {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .map(|x| match x {
                Value::Null => String::new(),
                other => js_value_to_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// Parses a `FRAME_CLOSE` payload as a JSON object reason, returning `None` if empty or non-object.
#[must_use]
pub fn parse_reason(payload: &[u8]) -> Option<Map<String, Value>> {
    if payload.is_empty() {
        return None;
    }
    let decoded = String::from_utf8_lossy(payload);
    match serde_json::from_str::<Value>(&decoded) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

/// Outcome of a non-blocking read poll on [`HcTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportRead {
    Data(Vec<u8>),
    Pending,
    Eof,
}

/// Transport abstraction for `HcConnection` (implemented by [`MockTransport`] for offline tests
/// and by Unix-socket or custom transports in `ovis-herdr-client`).
pub trait HcTransport {
    fn write(&mut self, bytes: &[u8]) -> Result<(), HcError>;
    fn read_chunk(&mut self) -> Result<TransportRead, HcError>;
    fn is_ready(&self) -> bool {
        true
    }
    fn has_exited(&self) -> bool {
        false
    }
    fn kill(&mut self);
}

#[derive(Debug, Default)]
struct MockTransportInner {
    incoming: VecDeque<Result<TransportRead, HcError>>,
    written: Vec<Vec<u8>>,
    ready: bool,
    exited: bool,
    kill_count: usize,
}

/// Shared handle for driving and inspecting a [`MockTransport`] in offline tests.
#[derive(Debug, Clone)]
pub struct MockTransportHandle {
    inner: Arc<Mutex<MockTransportInner>>,
}

impl MockTransportHandle {
    pub fn push_incoming(&self, bytes: impl Into<Vec<u8>>) {
        if let Ok(mut g) = self.inner.lock() {
            g.incoming.push_back(Ok(TransportRead::Data(bytes.into())));
        }
    }

    pub fn push_eof(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.incoming.push_back(Ok(TransportRead::Eof));
        }
    }

    pub fn push_error(&self, err: HcError) {
        if let Ok(mut g) = self.inner.lock() {
            g.incoming.push_back(Err(err));
        }
    }

    pub fn set_ready(&self, ready: bool) {
        if let Ok(mut g) = self.inner.lock() {
            g.ready = ready;
        }
    }

    pub fn set_exited(&self, exited: bool) {
        if let Ok(mut g) = self.inner.lock() {
            g.exited = exited;
        }
    }

    #[must_use]
    pub fn written_chunks(&self) -> Vec<Vec<u8>> {
        self.inner
            .lock()
            .map(|g| g.written.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn written_bytes(&self) -> Vec<u8> {
        self.inner
            .lock()
            .map(|g| g.written.iter().flatten().copied().collect())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn kill_count(&self) -> usize {
        self.inner.lock().map(|g| g.kill_count).unwrap_or(0)
    }
}

/// In-memory [`HcTransport`] implementation for offline unit and differential tests.
#[derive(Debug, Clone)]
pub struct MockTransport {
    inner: Arc<Mutex<MockTransportInner>>,
}

impl MockTransport {
    #[must_use]
    pub fn new(ready: bool) -> (Self, MockTransportHandle) {
        let inner = Arc::new(Mutex::new(MockTransportInner {
            ready,
            ..MockTransportInner::default()
        }));
        (
            Self {
                inner: Arc::clone(&inner),
            },
            MockTransportHandle { inner },
        )
    }
}

impl HcTransport for MockTransport {
    fn write(&mut self, bytes: &[u8]) -> Result<(), HcError> {
        if let Ok(mut g) = self.inner.lock() {
            g.written.push(bytes.to_vec());
        }
        Ok(())
    }

    fn read_chunk(&mut self) -> Result<TransportRead, HcError> {
        let Ok(mut g) = self.inner.lock() else {
            return Ok(TransportRead::Eof);
        };
        match g.incoming.pop_front() {
            Some(item) => item,
            None => Ok(TransportRead::Pending),
        }
    }

    fn is_ready(&self) -> bool {
        self.inner.lock().map(|g| g.ready).unwrap_or(false)
    }

    fn has_exited(&self) -> bool {
        self.inner.lock().map(|g| g.exited).unwrap_or(true)
    }

    fn kill(&mut self) {
        if let Ok(mut g) = self.inner.lock() {
            g.kill_count += 1;
            g.exited = true;
        }
    }
}

/// Flow-control credit mode for an opened stream channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CreditMode {
    #[default]
    Auto,
    Manual,
}

/// Unique JSON-RPC call identifier issued by [`HcConnection`].
pub type CallId = u64;

/// Events emitted by [`HcConnection::poll`] and [`HcConnection::close`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionEvent {
    HelloReady(HelloInfo),
    CallResolved {
        id: CallId,
        result: Value,
    },
    CallRejected {
        id: CallId,
        error: HcError,
    },
    StreamOpened {
        call_id: CallId,
        channel: u32,
        automatic_input: bool,
        result: Value,
    },
    ChannelData {
        channel: u32,
        payload: Vec<u8>,
    },
    ChannelClosed {
        channel: u32,
        reason: Option<Map<String, Value>>,
    },
    ChannelCloseSettled {
        channel: u32,
    },
    LineEnded {
        kind: String,
        message: String,
    },
}

/// Callback invoked once when a connection line ends.
pub type OnEndCallback = Box<dyn FnMut(&str, &str)>;

/// Configuration for [`HcConnection`].
pub struct HcConnectionOptions {
    pub timeout_ms: u64,
    pub hello_timeout_ms: u64,
    pub on_end: Option<OnEndCallback>,
}

impl Default for HcConnectionOptions {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_TIMEOUT_MS,
            hello_timeout_ms: HELLO_TIMEOUT_MS,
            on_end: None,
        }
    }
}

struct PendingCall {
    method: String,
    params: Value,
    timeout_ms: u64,
    deadline_ms: Option<u64>,
    sent_at_ms: Option<u64>,
    cancelled: bool,
    stream_credit: Option<CreditMode>,
}

struct OpenChannel {
    credit: CreditMode,
    automatic_input: bool,
    closing_deadline_ms: Option<u64>,
}

struct Line<T: HcTransport> {
    transport: T,
    hello_info: Option<HelloInfo>,
    hello_deadline_ms: Option<u64>,
    hello_plain: Vec<u8>,
    framed: bool,
    frame_reader: FrameReader,
    pending: BTreeMap<CallId, PendingCall>,
    channels: BTreeMap<u32, OpenChannel>,
    early: BTreeMap<u32, Vec<Frame>>,
    abandoned: BTreeSet<u32>,
    heard_at_ms: u64,
    dead: bool,
}

/// Deterministic, transport-abstracted state machine for one framed `herdr-core` connection.
pub struct HcConnection<T: HcTransport> {
    line: Option<Line<T>>,
    next_id: CallId,
    spawn: Box<dyn FnMut() -> T>,
    timeout_ms: u64,
    hello_timeout_ms: u64,
    on_end: Option<OnEndCallback>,
    pending_events: Vec<ConnectionEvent>,
}

impl<T: HcTransport> HcConnection<T> {
    pub fn new<F>(spawn: F, options: HcConnectionOptions) -> Self
    where
        F: FnMut() -> T + 'static,
    {
        Self {
            line: None,
            next_id: 1,
            spawn: Box::new(spawn),
            timeout_ms: options.timeout_ms,
            hello_timeout_ms: options.hello_timeout_ms,
            on_end: options.on_end,
            pending_events: Vec::new(),
        }
    }

    #[must_use]
    pub fn hello_info(&self) -> Option<&HelloInfo> {
        self.line.as_ref().and_then(|l| l.hello_info.as_ref())
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.line.as_ref().is_some_and(|l| !l.dead)
    }

    /// Ensures a live transport line exists (sending the plain `hello` line if newly spawned).
    pub fn ensure_line(&mut self, now_ms: u64) {
        if self.line.as_ref().is_some_and(|l| !l.dead) {
            return;
        }
        let mut transport = (self.spawn)();
        let hello_deadline_ms = if transport.is_ready() {
            Some(now_ms.saturating_add(self.hello_timeout_ms))
        } else {
            None
        };
        let hello_req = format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "hello",
                "params": { "generation": HC_GENERATION, "framed": true }
            })
        );
        let hello_write_err = transport.write(hello_req.as_bytes()).err();
        self.line = Some(Line {
            transport,
            hello_info: None,
            hello_deadline_ms,
            hello_plain: Vec::new(),
            framed: false,
            frame_reader: FrameReader::new(),
            pending: BTreeMap::new(),
            channels: BTreeMap::new(),
            early: BTreeMap::new(),
            abandoned: BTreeSet::new(),
            heard_at_ms: now_ms,
            dead: false,
        });
        if let Some(err) = hello_write_err {
            self.end_line(&err.kind, &err.message);
        }
    }

    /// Initiates a JSON-RPC call on channel 0.
    pub fn call(
        &mut self,
        method: &str,
        params: Value,
        timeout_ms: Option<u64>,
        now_ms: u64,
    ) -> CallId {
        self.request(method, params, timeout_ms, None, now_ms)
    }

    /// Initiates a stream-opening JSON-RPC call (`terminal.attach` / `events.subscribe`).
    pub fn open(
        &mut self,
        method: &str,
        params: Value,
        credit: CreditMode,
        timeout_ms: Option<u64>,
        now_ms: u64,
    ) -> CallId {
        self.request(method, params, timeout_ms, Some(credit), now_ms)
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout_ms: Option<u64>,
        stream_credit: Option<CreditMode>,
        now_ms: u64,
    ) -> CallId {
        self.ensure_line(now_ms);
        let id = self.next_id;
        self.next_id += 1;
        let tmo = timeout_ms.unwrap_or(self.timeout_ms);

        let mut write_err = None;
        if let Some(line) = self.line.as_mut() {
            let deadline_ms = if line.transport.is_ready() {
                Some(now_ms.saturating_add(tmo))
            } else {
                None
            };
            let mut sent_at_ms = None;
            if line.hello_info.is_some() {
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": method,
                    "params": params,
                })
                .to_string();
                if let Err(err) = line
                    .transport
                    .write(&encode_frame_str(0, FRAME_DATA, &payload))
                {
                    write_err = Some(err);
                } else {
                    sent_at_ms = Some(now_ms);
                }
            }
            line.pending.insert(
                id,
                PendingCall {
                    method: method.to_owned(),
                    params,
                    timeout_ms: tmo,
                    deadline_ms,
                    sent_at_ms,
                    cancelled: false,
                    stream_credit,
                },
            );
        } else {
            self.pending_events.push(ConnectionEvent::CallRejected {
                id,
                error: HcError::new("closed", format!("hc {method} could not be sent: line closed")),
            });
        }
        if let Some(err) = write_err {
            self.end_line(&err.kind, &err.message);
        }
        id
    }

    /// Requests cancellation of an in-flight or pre-hello call.
    ///
    /// If the call has not been sent yet (waiting for `hello`), it will never be sent and will
    /// be rejected locally with `HcError::new("cancelled", ...)` once `hello` completes.
    /// If already sent, sends `$/cancelRequest` on channel 0.
    pub fn cancel_call(&mut self, id: CallId) {
        let Some(line) = self.line.as_mut() else {
            return;
        };
        if line.dead {
            return;
        }
        let mut write_err = None;
        if let Some(call) = line.pending.get_mut(&id) {
            call.cancelled = true;
            if call.sent_at_ms.is_some() {
                let payload = json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancelRequest",
                    "params": { "id": id }
                })
                .to_string();
                if let Err(err) = line
                    .transport
                    .write(&encode_frame_str(0, FRAME_DATA, &payload))
                {
                    write_err = Some(err);
                }
            }
        }
        if let Some(err) = write_err {
            self.end_line(&err.kind, &err.message);
        }
    }

    /// Writes `FRAME_DATA` to an open, non-closing stream channel.
    pub fn channel_write(&mut self, channel: u32, payload: &[u8]) {
        let mut write_err = None;
        if let Some(line) = self.line.as_mut()
            && !line.dead
            && line
                .channels
                .get(&channel)
                .is_some_and(|ch| ch.closing_deadline_ms.is_none())
            && let Err(err) = line
                .transport
                .write(&encode_frame(channel, FRAME_DATA, payload))
        {
            write_err = Some(err);
        }
        if let Some(err) = write_err {
            self.end_line(&err.kind, &err.message);
        }
    }

    /// Writes `FRAME_AUTOMATIC_INPUT` when negotiated on `channel`, else `FRAME_DATA`.
    pub fn channel_write_automatic(&mut self, channel: u32, payload: &[u8]) {
        let mut write_err = None;
        if let Some(line) = self.line.as_mut()
            && !line.dead
            && let Some(ch) = line.channels.get(&channel)
            && ch.closing_deadline_ms.is_none()
        {
            let kind = if ch.automatic_input {
                FRAME_AUTOMATIC_INPUT
            } else {
                FRAME_DATA
            };
            if let Err(err) = line.transport.write(&encode_frame(channel, kind, payload)) {
                write_err = Some(err);
            }
        }
        if let Some(err) = write_err {
            self.end_line(&err.kind, &err.message);
        }
    }

    /// Sends a `FRAME_RESIZE` control frame on an open, non-closing stream channel.
    pub fn channel_resize(&mut self, channel: u32, cols: u16, rows: u16) {
        let mut write_err = None;
        if let Some(line) = self.line.as_mut()
            && !line.dead
            && line
                .channels
                .get(&channel)
                .is_some_and(|ch| ch.closing_deadline_ms.is_none())
            && let Err(err) = line.transport.write(&encode_frame(
                channel,
                FRAME_RESIZE,
                &encode_resize_payload(cols, rows),
            ))
        {
            write_err = Some(err);
        }
        if let Some(err) = write_err {
            self.end_line(&err.kind, &err.message);
        }
    }

    /// Sends a `FRAME_CREDIT` control frame on an open, non-closing stream channel when `bytes > 0`.
    pub fn channel_credit(&mut self, channel: u32, bytes: u32) {
        if bytes == 0 {
            return;
        }
        let mut write_err = None;
        if let Some(line) = self.line.as_mut()
            && !line.dead
            && line
                .channels
                .get(&channel)
                .is_some_and(|ch| ch.closing_deadline_ms.is_none())
            && let Err(err) = line.transport.write(&encode_frame(
                channel,
                FRAME_CREDIT,
                &encode_credit_payload(bytes),
            ))
        {
            write_err = Some(err);
        }
        if let Some(err) = write_err {
            self.end_line(&err.kind, &err.message);
        }
    }

    /// Sends a `FRAME_FOCUS` control frame on an open, non-closing stream channel.
    pub fn channel_focus(&mut self, channel: u32, focused: bool) {
        let mut write_err = None;
        if let Some(line) = self.line.as_mut()
            && !line.dead
            && line
                .channels
                .get(&channel)
                .is_some_and(|ch| ch.closing_deadline_ms.is_none())
            && let Err(err) = line.transport.write(&encode_frame(
                channel,
                FRAME_FOCUS,
                &encode_focus_payload(focused),
            ))
        {
            write_err = Some(err);
        }
        if let Some(err) = write_err {
            self.end_line(&err.kind, &err.message);
        }
    }

    /// Sends a `FRAME_FACTS` JSON control frame on an open, non-closing stream channel.
    pub fn channel_facts(&mut self, channel: u32, display: &Value) {
        let mut write_err = None;
        if let Some(line) = self.line.as_mut()
            && !line.dead
            && line
                .channels
                .get(&channel)
                .is_some_and(|ch| ch.closing_deadline_ms.is_none())
            && let Err(err) = line.transport.write(&encode_frame_str(
                channel,
                FRAME_FACTS,
                &display.to_string(),
            ))
        {
            write_err = Some(err);
        }
        if let Some(err) = write_err {
            self.end_line(&err.kind, &err.message);
        }
    }

    /// Initiates a graceful `FRAME_CLOSE` handshake on `channel`.
    pub fn channel_close(&mut self, channel: u32, now_ms: u64) {
        let mut write_err = None;
        if let Some(line) = self.line.as_mut()
            && !line.dead
            && let Some(ch) = line.channels.get_mut(&channel)
            && ch.closing_deadline_ms.is_none()
        {
            ch.closing_deadline_ms = Some(now_ms.saturating_add(self.timeout_ms));
            if let Err(err) = line
                .transport
                .write(&encode_frame(channel, FRAME_CLOSE, &[]))
            {
                write_err = Some(err);
            }
        }
        if let Some(err) = write_err {
            self.end_line(&err.kind, &err.message);
        }
    }

    /// Closes the active connection line, rejecting pending calls, notifying open channels,
    /// and killing the transport — even if `on_end` panics.
    pub fn close(&mut self) -> Vec<ConnectionEvent> {
        self.end_line("closed", "the hc connection was closed");
        std::mem::take(&mut self.pending_events)
    }

    /// Advances the connection state machine at logical timestamp `now_ms`:
    /// arms deadlines when ready, reads incoming transport chunks, dispatches frames,
    /// and checks timeouts/exit.
    pub fn poll(&mut self, now_ms: u64) -> Vec<ConnectionEvent> {
        self.arm_deadlines_if_ready(now_ms);
        self.drain_transport(now_ms);
        self.check_timeouts(now_ms);
        self.check_exited();
        std::mem::take(&mut self.pending_events)
    }

    fn arm_deadlines_if_ready(&mut self, now_ms: u64) {
        let Some(line) = self.line.as_mut() else {
            return;
        };
        if line.dead || !line.transport.is_ready() {
            return;
        }
        if line.hello_info.is_none() && line.hello_deadline_ms.is_none() {
            line.hello_deadline_ms = Some(now_ms.saturating_add(self.hello_timeout_ms));
        }
        for call in line.pending.values_mut() {
            if call.deadline_ms.is_none() {
                call.deadline_ms = Some(now_ms.saturating_add(call.timeout_ms));
            }
        }
    }

    fn drain_transport(&mut self, now_ms: u64) {
        loop {
            let read_res = {
                let Some(line) = self.line.as_mut() else {
                    return;
                };
                if line.dead {
                    return;
                }
                line.transport.read_chunk()
            };

            match read_res {
                Ok(TransportRead::Pending) => break,
                Ok(TransportRead::Eof) => {
                    self.end_line("closed", "hc connect ended");
                    break;
                }
                Err(err) => {
                    self.end_line(&err.kind, &err.message);
                    break;
                }
                Ok(TransportRead::Data(chunk)) => {
                    self.handle_chunk(&chunk, now_ms);
                }
            }
        }
    }

    fn handle_chunk(&mut self, chunk: &[u8], now_ms: u64) {
        let Some(line) = self.line.as_mut() else {
            return;
        };
        if line.dead {
            return;
        }
        line.heard_at_ms = now_ms;

        if line.framed {
            let res = line.frame_reader.feed(chunk);
            for frame in res.frames {
                self.on_frame(frame);
            }
            if let Some(reason) = res.invalid {
                self.end_line("bad_frame", &format!("hc sent an invalid frame ({reason})"));
            }
            return;
        }

        // Plain hello line mode: bytes up to first `\n`, remainder is framed.
        let nl = chunk.iter().position(|&b| b == b'\n');
        let plain_piece = match nl {
            Some(pos) => &chunk[..pos],
            None => chunk,
        };
        line.hello_plain.extend_from_slice(plain_piece);
        let decoded_hello = String::from_utf8_lossy(&line.hello_plain).into_owned();
        if decoded_hello.len() > MAX_PAYLOAD_BYTES {
            self.end_line("bad_hello", "hc's hello answer is over its size limit");
            return;
        }
        let Some(pos) = nl else {
            return;
        };

        line.framed = true;
        line.hello_plain.clear();
        match parse_hello(&decoded_hello) {
            Err(reason) => {
                self.end_line("bad_hello", &reason);
            }
            Ok(info) => {
                line.hello_info = Some(info.clone());
                line.hello_deadline_ms = None;
                self.pending_events.push(ConnectionEvent::HelloReady(info));
                self.flush_queued_calls(now_ms);
                if pos + 1 < chunk.len() {
                    let tail = &chunk[pos + 1..];
                    if let Some(line) = self.line.as_mut()
                        && !line.dead
                    {
                        let res = line.frame_reader.feed(tail);
                        for frame in res.frames {
                            self.on_frame(frame);
                        }
                        if let Some(reason) = res.invalid {
                            self.end_line(
                                "bad_frame",
                                &format!("hc sent an invalid frame ({reason})"),
                            );
                        }
                    }
                }
            }
        }
    }

    fn flush_queued_calls(&mut self, now_ms: u64) {
        let Some(line) = self.line.as_mut() else {
            return;
        };
        if line.dead {
            return;
        }
        let mut to_cancel: Vec<(CallId, String)> = Vec::new();
        for (&id, call) in &mut line.pending {
            if call.sent_at_ms.is_some() {
                continue;
            }
            if call.cancelled {
                to_cancel.push((id, call.method.clone()));
                continue;
            }
            let payload = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": call.method,
                "params": call.params,
            })
            .to_string();
            if let Err(err) = line
                .transport
                .write(&encode_frame_str(0, FRAME_DATA, &payload))
            {
                self.end_line(&err.kind, &err.message);
                return;
            }
            call.sent_at_ms = Some(now_ms);
        }
        for (id, method) in to_cancel {
            line.pending.remove(&id);
            self.pending_events.push(ConnectionEvent::CallRejected {
                id,
                error: HcError::new(
                    "cancelled",
                    format!("hc {method} was cancelled before it was sent"),
                ),
            });
        }
    }

    fn on_frame(&mut self, frame: Frame) {
        let Some(line) = self.line.as_mut() else {
            return;
        };
        if line.dead {
            return;
        }
        if frame.channel == 0 {
            if frame.kind == FRAME_DATA {
                self.on_message(&frame.payload);
            }
            return;
        }

        if !line.channels.contains_key(&frame.channel) {
            if line.abandoned.contains(&frame.channel) {
                if frame.kind == FRAME_CLOSE {
                    line.abandoned.remove(&frame.channel);
                }
                return;
            }
            line.early.entry(frame.channel).or_default().push(frame);
            return;
        }

        if frame.kind == FRAME_DATA {
            if let Some(ch) = line.channels.get(&frame.channel)
                && ch.closing_deadline_ms.is_none()
            {
                if ch.credit == CreditMode::Auto
                    && let Err(err) = line.transport.write(&encode_frame(
                        frame.channel,
                        FRAME_CREDIT,
                        &encode_credit_payload(frame.payload.len() as u32),
                    ))
                {
                    self.pending_events.push(ConnectionEvent::ChannelData {
                        channel: frame.channel,
                        payload: frame.payload,
                    });
                    self.end_line(&err.kind, &err.message);
                    return;
                }
                self.pending_events.push(ConnectionEvent::ChannelData {
                    channel: frame.channel,
                    payload: frame.payload,
                });
            }
        } else if frame.kind == FRAME_CLOSE {
            let removed = line.channels.remove(&frame.channel);
            if removed
                .as_ref()
                .is_some_and(|ch| ch.closing_deadline_ms.is_some())
            {
                self.pending_events
                    .push(ConnectionEvent::ChannelCloseSettled {
                        channel: frame.channel,
                    });
            }
            self.pending_events.push(ConnectionEvent::ChannelClosed {
                channel: frame.channel,
                reason: parse_reason(&frame.payload),
            });
        }
    }

    fn on_message(&mut self, payload: &[u8]) {
        let decoded = String::from_utf8_lossy(payload);
        let Ok(message) = serde_json::from_str::<Value>(&decoded) else {
            self.end_line("bad_frame", "hc sent a message that is not JSON");
            return;
        };
        let Some(obj) = message.as_object() else {
            return;
        };
        let Some(id) = obj.get("id").and_then(Value::as_u64) else {
            return;
        };

        let answered_channel = obj
            .get("result")
            .and_then(Value::as_object)
            .and_then(|r| r.get("channel"))
            .and_then(Value::as_u64)
            .and_then(|c| u32::try_from(c).ok());

        let call = {
            let Some(line) = self.line.as_mut() else {
                return;
            };
            match line.pending.remove(&id) {
                Some(call) => call,
                None => {
                    if let Some(ch) = answered_channel {
                        line.early.remove(&ch);
                        line.abandoned.insert(ch);
                        if let Err(err) = line.transport.write(&encode_frame(ch, FRAME_CLOSE, &[]))
                        {
                            self.end_line(&err.kind, &err.message);
                        }
                    }
                    return;
                }
            }
        };

        if let Some(err_obj) = obj.get("error").and_then(Value::as_object) {
            let kind = err_obj
                .get("data")
                .and_then(Value::as_object)
                .and_then(|d| d.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("error");
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("hc refused the call");
            self.pending_events.push(ConnectionEvent::CallRejected {
                id,
                error: HcError::reply(kind, msg),
            });
            return;
        }

        let result = obj.get("result").cloned().unwrap_or(Value::Null);
        if let (Some(credit_mode), Some(channel)) = (call.stream_credit, answered_channel) {
            let (automatic_input, early_frames) = {
                let Some(line) = self.line.as_mut() else {
                    return;
                };
                let has_feature = line
                    .hello_info
                    .as_ref()
                    .is_some_and(|h| h.features.iter().any(|f| f == AUTOMATIC_INPUT_FEATURE));
                let confirmed = result.as_object().and_then(|r| r.get("automatic_input"))
                    == Some(&Value::Bool(true));
                let auto_in = has_feature && confirmed;
                line.channels.insert(
                    channel,
                    OpenChannel {
                        credit: credit_mode,
                        automatic_input: auto_in,
                        closing_deadline_ms: None,
                    },
                );
                let early = line.early.remove(&channel).unwrap_or_default();
                (auto_in, early)
            };
            self.pending_events.push(ConnectionEvent::StreamOpened {
                call_id: id,
                channel,
                automatic_input,
                result,
            });
            for frame in early_frames {
                self.on_frame(frame);
            }
        } else {
            self.pending_events
                .push(ConnectionEvent::CallResolved { id, result });
        }
    }

    fn check_timeouts(&mut self, now_ms: u64) {
        // 1. Hello timeout
        let hello_expired = self.line.as_ref().is_some_and(|l| {
            !l.dead && l.hello_info.is_none() && l.hello_deadline_ms.is_some_and(|d| now_ms >= d)
        });
        if hello_expired {
            self.end_line(
                "timeout",
                &format!(
                    "hc connect did not answer hello within {}ms",
                    self.hello_timeout_ms
                ),
            );
            return;
        }

        // 2. Pending call timeouts
        let expired_calls: Vec<(CallId, String, u64, Option<u64>)> = match self.line.as_ref() {
            Some(line) if !line.dead => line
                .pending
                .iter()
                .filter_map(|(&id, c)| {
                    if c.deadline_ms.is_some_and(|d| now_ms >= d) {
                        Some((id, c.method.clone(), c.timeout_ms, c.sent_at_ms))
                    } else {
                        None
                    }
                })
                .collect(),
            _ => Vec::new(),
        };

        for (id, method, tmo, sent_at) in expired_calls {
            let waiting_hello = sent_at.is_none();
            if waiting_hello {
                self.end_line("timeout", &format!("hc hello timed out after {tmo}ms"));
                return;
            }
            let wedged = if let Some(line) = self.line.as_mut() {
                if line.dead {
                    return;
                }
                line.pending.remove(&id);
                self.pending_events.push(ConnectionEvent::CallRejected {
                    id,
                    error: HcError::new("timeout", format!("hc {method} timed out after {tmo}ms")),
                });
                sent_at.is_some_and(|s| line.heard_at_ms < s)
            } else {
                false
            };
            if wedged {
                self.end_line("timeout", "hc stopped answering");
                return;
            }
        }

        // 3. Closing channel timeouts
        let close_expired = self.line.as_ref().is_some_and(|l| {
            !l.dead
                && l.channels
                    .values()
                    .any(|ch| ch.closing_deadline_ms.is_some_and(|d| now_ms >= d))
        });
        if close_expired {
            self.end_line("timeout", "hc did not answer a CLOSE");
        }
    }

    fn check_exited(&mut self) {
        let exited = self
            .line
            .as_ref()
            .is_some_and(|l| !l.dead && l.transport.has_exited());
        if exited {
            self.end_line("closed", "hc connect ended");
        }
    }

    fn end_line(&mut self, kind: &str, message: &str) {
        let Some(mut line) = self.line.take() else {
            return;
        };
        if line.dead {
            return;
        }
        line.dead = true;

        // RAII guard ensures cleanup + transport.kill() ALWAYS run even if `on_end` panics.
        struct EndCleanup<'a, T: HcTransport> {
            line: Option<Line<T>>,
            pending_events: &'a mut Vec<ConnectionEvent>,
            kind: String,
            message: String,
        }

        impl<T: HcTransport> Drop for EndCleanup<'_, T> {
            fn drop(&mut self) {
                let Some(mut line) = self.line.take() else {
                    return;
                };
                self.pending_events.push(ConnectionEvent::LineEnded {
                    kind: self.kind.clone(),
                    message: self.message.clone(),
                });
                for (id, _) in std::mem::take(&mut line.pending) {
                    self.pending_events.push(ConnectionEvent::CallRejected {
                        id,
                        error: HcError::new(self.kind.clone(), self.message.clone()),
                    });
                }
                line.early.clear();
                line.abandoned.clear();
                let mut lost_reason = Map::new();
                lost_reason.insert(
                    "reason".to_owned(),
                    Value::String("connection_lost".to_owned()),
                );
                for (ch_id, ch) in std::mem::take(&mut line.channels) {
                    if ch.closing_deadline_ms.is_some() {
                        self.pending_events
                            .push(ConnectionEvent::ChannelCloseSettled { channel: ch_id });
                    }
                    self.pending_events.push(ConnectionEvent::ChannelClosed {
                        channel: ch_id,
                        reason: Some(lost_reason.clone()),
                    });
                }
                line.transport.kill();
            }
        }

        let _guard = EndCleanup {
            line: Some(line),
            pending_events: &mut self.pending_events,
            kind: kind.to_owned(),
            message: message.to_owned(),
        };

        if let Some(on_end) = self.on_end.as_mut() {
            on_end(kind, message);
        }
    }
}

#[cfg(test)]
mod carbon_004_regression {
    use super::*;

    struct FailingTransport;
    impl HcTransport for FailingTransport {
        fn write(&mut self, _bytes: &[u8]) -> Result<(), HcError> {
            Err(HcError::new("closed", "broken pipe"))
        }
        fn read_chunk(&mut self) -> Result<TransportRead, HcError> {
            Ok(TransportRead::Eof)
        }
        fn kill(&mut self) {}
    }

    #[test]
    fn call_with_failing_transport_closes_line_and_rejects_immediately() {
        // Carbon 004 #4: transport.write Err must not be swallowed
        let mut conn = HcConnection::new(|| FailingTransport, HcConnectionOptions::default());
        let _id = conn.call("list", json!({}), None, 1000);
        assert!(!conn.is_connected());
        assert!(conn.pending_events.iter().any(|e| matches!(e, ConnectionEvent::CallRejected { .. })));
    }
}
