//! Connection management, subscriptions, broadcast filtering, watch lifecycle, and backpressure
//! (`server/core/connections.ts`).

use std::collections::HashMap;

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::clock::Clock;
use crate::compact_agents::wire_machine_event;
use crate::error::ConnectionError;

/// High-watermark for terminal output flow control (256 KiB).
pub const OUTPUT_HIGH_BYTES: usize = 256 * 1024;
/// Low-watermark for terminal output and machine-event overflow cap (64 KiB).
pub const OUTPUT_LOW_BYTES: usize = 64 * 1024;
/// Hard per-connection transport queue budget (1 MiB).
pub const OUTPUT_HARD_BYTES: usize = 1024 * 1024;
/// Base stall grace period in milliseconds (2 s).
pub const OUTPUT_STALL_MS: i64 = 2_000;
/// Slowest link rate assumed for crossing time budgets (32 KiB/s).
pub const OUTPUT_JOIN_BYTES_PER_SECOND: usize = 32 * 1024;
/// WebSocket close code used when terminal output transport stalls.
pub const OUTPUT_STALLED_CLOSE_CODE: u16 = 4008;
/// Largest single reply or aggregate excused large frames allowed on a connection (64 MiB).
pub const LARGE_REPLY_BYTES: usize = 64 * 1024 * 1024;
/// Maximum concurrent `herdr terminal session observe` watch processes per connection.
pub const MAX_WATCHES: usize = 64;
/// WebSocket `OPEN` readyState constant.
pub const WS_READY_STATE_OPEN: u16 = 1;

/// Crossing time in milliseconds on the slowest allowed link (`Math.ceil(wire * 1000 / 32768)`).
#[must_use]
pub fn crossing_ms(wire: usize) -> i64 {
    let numerator = (wire as u128).saturating_mul(1_000);
    let denom = OUTPUT_JOIN_BYTES_PER_SECOND as u128;
    let ceil = numerator.div_ceil(denom);
    i64::try_from(ceil).unwrap_or(i64::MAX)
}

/// Unique identifier for a registered client connection.
pub type ClientId = u64;

/// Authority mode of a connection: `Observe` connections cannot type or resize.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientRole {
    Interact,
    Observe,
}

/// Reason why a connection is being ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndReason {
    Stalled,
    Revoked,
    Gated,
    Closed,
}

/// Terminal grid geometry for pane observe watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Geometry {
    pub cols: u32,
    pub rows: u32,
}

/// Per-pane attachment metadata on a connection.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AttachedPane {
    pub keep_size: bool,
    pub visible_cards: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_resume_id: Option<String>,
}

/// Initialization fields for a new connection (`connectionData` in TS).
#[derive(Debug, Clone, Default)]
pub struct ConnectionInit {
    pub connection_id: Option<String>,
    pub device_id: Option<String>,
    pub proved_key: Option<String>,
    pub read_only: bool,
    pub open: bool,
    pub has_relay: bool,
    pub bridge: bool,
    pub managed_receipts: bool,
    pub recheck_ms: Option<i64>,
    pub has_machine_events: bool,
    pub has_until_lock: bool,
}

/// Public per-connection upgrade data (`SocketData` in TS).
#[derive(Debug, Clone)]
pub struct SocketData {
    pub connection_id: String,
    pub device_id: Option<String>,
    pub proved_key: Option<String>,
    pub read_only: bool,
    pub open: bool,
    pub has_relay: bool,
    pub bridge: bool,
    pub managed_receipts: bool,
    pub recheck_ms: Option<i64>,
    pub has_machine_events: bool,
    pub has_until_lock: bool,
    pub attached: IndexMap<String, AttachedPane>,
    pub conversation_interests: IndexSet<String>,
    pub conversation_watches: IndexSet<String>,
    pub prompt_watches: IndexSet<String>,
}

/// Public snapshot of connection state (`connectionOf` in TS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub closing: bool,
    pub mode: ClientRole,
    pub roles: u64,
}

/// Injectable per-socket transport abstraction.
pub trait SocketTransport {
    /// Current WebSocket ready state (`1` = `OPEN`).
    fn ready_state(&self) -> u16;

    /// Sends a serialized text frame.
    ///
    /// Return semantics match Bun WebSocket:
    /// - `> 0`: bytes sent immediately
    /// - `-1`: frame queued in backpressure buffer (already queued, do not retry)
    /// - `0`: delivery refused / dropped
    ///
    /// # Errors
    /// Returns [`ConnectionError::Transport`] if the underlying transport fails unexpectedly.
    fn send(&mut self, data: &str) -> Result<i64, ConnectionError>;

    /// Current bytes buffered in the socket's outbound queue.
    fn buffered_amount(&self) -> usize;

    /// Closes the socket with an optional close code and reason.
    fn close(&mut self, code: Option<u16>, reason: Option<&str>);
}

/// Injectable lifecycle & external-subsystem callbacks for [`ConnectionManager`].
pub trait ConnectionHooks {
    /// Starts a pane observe process; returns a unique `watch_id` or an error.
    ///
    /// # Errors
    /// Returns [`ConnectionError::WatchSpawnFailed`] if the observe process cannot start.
    fn start_watch(
        &mut self,
        client_id: ClientId,
        pane_id: &str,
        geometry: Geometry,
    ) -> Result<u64, ConnectionError>;

    /// Kills a previously started pane observe process.
    fn kill_watch(&mut self, watch_id: u64);

    /// Closes pending inputs for `client_id`.
    fn on_pending_close(&mut self, client_id: ClientId);

    /// Detaches claimed panes for `client_id`.
    fn on_detach_claimed(&mut self, client_id: ClientId);

    /// Drops claims for `client_id`.
    fn on_drop_claims(&mut self, client_id: ClientId);

    /// Closes the relay associated with `client_id`, if any.
    fn on_relay_close(&mut self, client_id: ClientId, code: Option<u16>, reason: Option<&str>);

    /// Unwatches device revocation notifications for `client_id`.
    fn on_unwatch_device(&mut self, client_id: ClientId);

    /// Unwatches pairing-gate notifications for `client_id`.
    fn on_unwatch_gate(&mut self, client_id: ClientId);

    /// Unwatches lock refusal notifications for `client_id`.
    fn on_unwatch_lock(&mut self, client_id: ClientId);

    /// Called when a client's machine-events subscription stops.
    fn on_stop_machine_events(&mut self, _client_id: ClientId) {}
}

/// Admission checks supplied when calling [`ConnectionManager::admit`].
#[derive(Debug, Clone, Copy, Default)]
pub struct AdmissionCheck {
    /// True if the pairing gate is already closed.
    pub gate_closed: bool,
    /// True if the device was already revoked before admission.
    pub device_revoked: bool,
    /// True if the device is allowed to drive (`devices.canDrive`).
    pub can_drive: bool,
    /// True if `untilLock` already refused before admission.
    pub lock_refused: bool,
}

/// Parses a raw WebSocket text message for a `"presence"` active boolean (`presenceOf` in TS).
#[must_use]
pub fn presence_of(raw: &str) -> Option<bool> {
    if !raw.contains("\"presence\"") {
        return None;
    }
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    if obj.get("type").and_then(Value::as_str) == Some("presence") {
        Some(obj.get("active").and_then(Value::as_bool) == Some(true))
    } else {
        None
    }
}

#[derive(Debug, Clone)]
struct ExcusedFrame {
    id: u64,
    ahead: usize,
    frame: usize,
    expires_at: i64,
}

#[derive(Debug, Clone)]
struct ExcusedState {
    frames: Vec<ExcusedFrame>,
    last: usize,
}

#[derive(Debug, Clone)]
struct PaneView {
    watch_id: u64,
    over: bool,
    stopped: bool,
    next: Option<Geometry>,
}

impl PaneView {
    const fn wanted(&self) -> bool {
        !self.over || self.next.is_some()
    }
}

struct ClientRecord<T: SocketTransport> {
    data: SocketData,
    transport: T,
    closing: bool,
    machine_events_active: bool,
    compact_machine_agents: bool,
    machine_events_notify: bool,
    machine_events_revision: u64,
    pending_notice: bool,
    revoked: bool,
    gated: bool,
    mode: ClientRole,
    roles: u64,
    watches: IndexMap<String, PaneView>,
    waiting: IndexMap<String, Geometry>,
    watching_device: bool,
    watching_gate: bool,
    watching_lock: bool,
    recheck_at: Option<i64>,
    excused: Option<ExcusedState>,
}

/// Deterministic in-memory manager for WebSocket client connections, subscriptions,
/// watch processes, backpressure budgets, and lifecycle transitions.
pub struct ConnectionManager<T: SocketTransport, H: ConnectionHooks> {
    records: HashMap<ClientId, ClientRecord<T>>,
    clients: IndexSet<ClientId>,
    present: IndexSet<ClientId>,
    hooks: H,
    next_client_id: ClientId,
    next_excused_id: u64,
}

impl<T: SocketTransport, H: ConnectionHooks> ConnectionManager<T, H> {
    /// Creates an empty connection manager with the provided lifecycle hooks.
    #[must_use]
    pub fn new(hooks: H) -> Self {
        Self {
            records: HashMap::new(),
            clients: IndexSet::new(),
            present: IndexSet::new(),
            hooks,
            next_client_id: 1,
            next_excused_id: 1,
        }
    }

    /// Returns a reference to the injected hooks.
    #[must_use]
    pub const fn hooks(&self) -> &H {
        &self.hooks
    }

    /// Returns a mutable reference to the injected hooks.
    pub fn hooks_mut(&mut self) -> &mut H {
        &mut self.hooks
    }

    /// Registers a new connection and adds it to both `clients` and `present` sets.
    pub fn register(&mut self, init: ConnectionInit, transport: T) -> ClientId {
        let id = self.next_client_id;
        self.next_client_id = self.next_client_id.saturating_add(1);
        let connection_id = init
            .connection_id
            .unwrap_or_else(|| format!("conn-{id:08}"));
        let mode = if init.read_only {
            ClientRole::Observe
        } else {
            ClientRole::Interact
        };
        let data = SocketData {
            connection_id,
            device_id: init.device_id,
            proved_key: init.proved_key,
            read_only: init.read_only,
            open: init.open,
            has_relay: init.has_relay,
            bridge: init.bridge,
            managed_receipts: init.managed_receipts,
            recheck_ms: init.recheck_ms,
            has_machine_events: init.has_machine_events,
            has_until_lock: init.has_until_lock,
            attached: IndexMap::new(),
            conversation_interests: IndexSet::new(),
            conversation_watches: IndexSet::new(),
            prompt_watches: IndexSet::new(),
        };
        self.records.insert(
            id,
            ClientRecord {
                data,
                transport,
                closing: false,
                machine_events_active: false,
                compact_machine_agents: false,
                machine_events_notify: false,
                machine_events_revision: 0,
                pending_notice: false,
                revoked: false,
                gated: false,
                mode,
                roles: 0,
                watches: IndexMap::new(),
                waiting: IndexMap::new(),
                watching_device: false,
                watching_gate: false,
                watching_lock: false,
                recheck_at: None,
                excused: None,
            },
        );
        self.clients.insert(id);
        self.present.insert(id);
        id
    }

    /// Returns whether `client_id` is currently in the active `clients` set.
    #[must_use]
    pub fn has_client(&self, client_id: ClientId) -> bool {
        self.clients.contains(&client_id)
    }

    /// Returns whether `client_id` is currently in the `present` set.
    #[must_use]
    pub fn is_present(&self, client_id: ClientId) -> bool {
        self.present.contains(&client_id)
    }

    /// Returns a reference to a client's [`SocketData`].
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn data(&self, client_id: ClientId) -> Result<&SocketData, ConnectionError> {
        self.records
            .get(&client_id)
            .map(|r| &r.data)
            .ok_or(ConnectionError::MissingState { client_id })
    }

    /// Returns a mutable reference to a client's [`SocketData`].
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn data_mut(&mut self, client_id: ClientId) -> Result<&mut SocketData, ConnectionError> {
        self.records
            .get_mut(&client_id)
            .map(|r| &mut r.data)
            .ok_or(ConnectionError::MissingState { client_id })
    }

    /// Returns a reference to a client's transport.
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn transport(&self, client_id: ClientId) -> Result<&T, ConnectionError> {
        self.records
            .get(&client_id)
            .map(|r| &r.transport)
            .ok_or(ConnectionError::MissingState { client_id })
    }

    /// Returns a mutable reference to a client's transport.
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn transport_mut(&mut self, client_id: ClientId) -> Result<&mut T, ConnectionError> {
        self.records
            .get_mut(&client_id)
            .map(|r| &mut r.transport)
            .ok_or(ConnectionError::MissingState { client_id })
    }

    /// Returns the public [`ConnectionInfo`] for `client_id` (`connectionOf` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn connection_of(&self, client_id: ClientId) -> Result<ConnectionInfo, ConnectionError> {
        let rec = self
            .records
            .get(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?;
        Ok(ConnectionInfo {
            closing: rec.closing,
            mode: rec.mode,
            roles: rec.roles,
        })
    }

    /// Returns whether `client_id` currently has an active machine-events subscription.
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn machine_events_active(&self, client_id: ClientId) -> Result<bool, ConnectionError> {
        let rec = self
            .records
            .get(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?;
        Ok(rec.machine_events_active)
    }

    /// Computes non-excused buffered bytes (`backlog` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn backlog(&mut self, client_id: ClientId) -> Result<i64, ConnectionError> {
        let buffered = self
            .records
            .get(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?
            .transport
            .buffered_amount();
        let held = self.excused_bytes(client_id)?;
        Ok(buffered as i64 - held as i64)
    }

    /// Computes bytes currently excused for in-flight oversized frames.
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn excused_bytes(&mut self, client_id: ClientId) -> Result<usize, ConnectionError> {
        let rec = self
            .records
            .get_mut(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?;
        let Some(excused) = rec.excused.as_mut() else {
            return Ok(0);
        };
        let buffered = rec.transport.buffered_amount();
        let drained = excused.last.saturating_sub(buffered);
        excused.last = buffered;
        let mut held = 0usize;
        excused.frames.retain_mut(|frame| {
            frame.ahead = frame.ahead.saturating_sub(drained);
            if frame.ahead == 0 {
                return false;
            }
            held = held.saturating_add(frame.frame.min(frame.ahead));
            true
        });
        if excused.frames.is_empty() {
            rec.excused = None;
        }
        Ok(held)
    }

    /// Sends a JSON message to `client_id` (`send` in TS).
    ///
    /// Applies compact-agent encoding when `message["type"] == "machine-event"`.
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown, or
    /// [`ConnectionError::Serialization`] if serialization fails.
    pub fn send(
        &mut self,
        client_id: ClientId,
        message: &Value,
        clock: &dyn Clock,
    ) -> Result<i64, ConnectionError> {
        let (closing, compact) = {
            let rec = self
                .records
                .get(&client_id)
                .ok_or(ConnectionError::MissingState { client_id })?;
            (rec.closing, rec.compact_machine_agents)
        };
        if closing {
            return Ok(0);
        }
        let encoded = if message.get("type").and_then(Value::as_str) == Some("machine-event") {
            let mut out = message.as_object().cloned().unwrap_or_default();
            if let Some(ev) = out.get("event").cloned() {
                out.insert("event".to_owned(), wire_machine_event(&ev, compact));
            }
            serde_json::to_string(&Value::Object(out))
                .map_err(|e| ConnectionError::Serialization(e.to_string()))?
        } else {
            serde_json::to_string(message)
                .map_err(|e| ConnectionError::Serialization(e.to_string()))?
        };
        let (result, _) = self.send_encoded(client_id, &encoded, false, clock)?;
        Ok(result)
    }

    /// Sends a pre-encoded raw string frame (used by `relayClient` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn send_raw(
        &mut self,
        client_id: ClientId,
        raw: &str,
        clock: &dyn Clock,
    ) -> Result<i64, ConnectionError> {
        let (result, _) = self.send_encoded(client_id, raw, false, clock)?;
        Ok(result)
    }

    /// Serializes once and sends `message` to all open recipients (`broadcastMessage` in TS).
    ///
    /// Falls back to per-client serialization for compact-aware `machine-event` frames.
    ///
    /// # Errors
    /// Returns [`ConnectionError::Serialization`] if serialization fails, or
    /// [`ConnectionError::MissingState`] if any recipient ID is unknown.
    pub fn broadcast_message(
        &mut self,
        recipients: &[ClientId],
        message: &Value,
        clock: &dyn Clock,
    ) -> Result<(), ConnectionError> {
        if message.get("type").and_then(Value::as_str) == Some("machine-event") {
            for &id in recipients {
                let _ = self.send(id, message, clock)?;
            }
            return Ok(());
        }
        let mut encoded: Option<String> = None;
        for &id in recipients {
            let closing = self
                .records
                .get(&id)
                .ok_or(ConnectionError::MissingState { client_id: id })?
                .closing;
            if closing {
                continue;
            }
            let payload = match encoded.as_deref() {
                Some(s) => s,
                None => {
                    let s = serde_json::to_string(message)
                        .map_err(|e| ConnectionError::Serialization(e.to_string()))?;
                    encoded = Some(s);
                    encoded.as_deref().unwrap_or("")
                }
            };
            let _ = self.send_encoded(id, payload, false, clock)?;
        }
        Ok(())
    }

    /// Enables or disables machine-events subscription (`setMachineEvents` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn set_machine_events(
        &mut self,
        client_id: ClientId,
        enabled: bool,
        compact_agents: bool,
        notify: bool,
    ) -> Result<bool, ConnectionError> {
        let rec = self
            .records
            .get_mut(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?;
        if !enabled {
            let was_active = rec.machine_events_active;
            rec.machine_events_active = false;
            if rec.machine_events_notify {
                rec.pending_notice = false;
            }
            if was_active {
                self.hooks.on_stop_machine_events(client_id);
            }
            return Ok(false);
        }
        if rec.closing || rec.machine_events_active || !rec.data.has_machine_events {
            return Ok(false);
        }
        rec.compact_machine_agents = compact_agents;
        rec.machine_events_notify = notify;
        rec.machine_events_revision = 0;
        rec.pending_notice = false;
        rec.machine_events_active = true;
        Ok(true)
    }

    /// Delivers a machine event to a subscribed client, enforcing `OUTPUT_LOW_BYTES` overflow
    /// and `notify` revision semantics.
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown, or
    /// [`ConnectionError::Serialization`] if encoding fails.
    pub fn push_machine_event(
        &mut self,
        client_id: ClientId,
        event: &Value,
        clock: &dyn Clock,
    ) -> Result<i64, ConnectionError> {
        let (active, closing, notify, compact) = {
            let rec = self
                .records
                .get(&client_id)
                .ok_or(ConnectionError::MissingState { client_id })?;
            (
                rec.machine_events_active,
                rec.closing,
                rec.machine_events_notify,
                rec.compact_machine_agents,
            )
        };
        if !active || closing {
            return Ok(0);
        }
        if notify && event.get("type").and_then(Value::as_str) == Some("machines") {
            if let Some(rec) = self.records.get_mut(&client_id) {
                rec.machine_events_revision = rec.machine_events_revision.saturating_add(1);
            }
            return self.send_machine_notice(client_id, clock);
        }
        let wire = wire_machine_event(event, compact);
        let msg = json!({ "type": "machine-event", "event": wire });
        let encoded = serde_json::to_string(&msg)
            .map_err(|e| ConnectionError::Serialization(e.to_string()))?;
        let (result, overflowed) = self.send_encoded(client_id, &encoded, true, clock)?;
        if overflowed {
            self.end_machine_events_on_overflow(client_id)?;
        }
        Ok(result)
    }

    /// Flushes a refused roster notice after the socket drains (`drainMachineEvents` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn drain_machine_events(
        &mut self,
        client_id: ClientId,
        clock: &dyn Clock,
    ) -> Result<i64, ConnectionError> {
        let has_pending = self
            .records
            .get(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?
            .pending_notice;
        if !has_pending {
            return Ok(0);
        }
        self.send_machine_notice(client_id, clock)
    }

    fn send_machine_notice(
        &mut self,
        client_id: ClientId,
        clock: &dyn Clock,
    ) -> Result<i64, ConnectionError> {
        let revision = {
            let rec = self
                .records
                .get_mut(&client_id)
                .ok_or(ConnectionError::MissingState { client_id })?;
            rec.pending_notice = false;
            rec.machine_events_revision
        };
        let encoded = serde_json::to_string(&json!({
            "type": "machines-changed",
            "revision": revision
        }))
        .map_err(|e| ConnectionError::Serialization(e.to_string()))?;
        let (result, overflowed) = self.send_encoded(client_id, &encoded, true, clock)?;
        if overflowed && let Some(rec) = self.records.get_mut(&client_id) {
            rec.pending_notice = true;
        }
        Ok(result)
    }

    fn end_machine_events_on_overflow(
        &mut self,
        client_id: ClientId,
    ) -> Result<(), ConnectionError> {
        let closing = {
            let rec = self
                .records
                .get_mut(&client_id)
                .ok_or(ConnectionError::MissingState { client_id })?;
            let was_active = rec.machine_events_active;
            rec.machine_events_active = false;
            rec.pending_notice = false;
            if was_active {
                self.hooks.on_stop_machine_events(client_id);
            }
            rec.closing
        };
        if closing {
            return Ok(());
        }
        let ended = r#"{"type":"machine-events-ended","use":"sse"}"#;
        if let Some(rec) = self.records.get_mut(&client_id) {
            let _ = rec.transport.send(ended);
        }
        Ok(())
    }

    fn send_encoded(
        &mut self,
        client_id: ClientId,
        encoded: &str,
        has_overflow: bool,
        clock: &dyn Clock,
    ) -> Result<(i64, bool), ConnectionError> {
        let closing = self
            .records
            .get(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?
            .closing;
        if closing {
            return Ok((0, false));
        }

        let bytes = encoded.len();
        let held = self.excused_bytes(client_id)?;
        let buffered = self
            .records
            .get(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?
            .transport
            .buffered_amount();
        let queued = buffered as i64 - held as i64;

        if has_overflow && queued + (bytes as i64) > OUTPUT_LOW_BYTES as i64 {
            return Ok((0, true));
        }

        let oversized = bytes > OUTPUT_HARD_BYTES
            && queued <= OUTPUT_HARD_BYTES as i64
            && held.saturating_add(bytes) <= LARGE_REPLY_BYTES;

        let effective_add = if oversized { 0 } else { bytes as i64 };
        if queued + effective_add > OUTPUT_HARD_BYTES as i64 {
            if let Some(rec) = self.records.get_mut(&client_id) {
                rec.transport.close(
                    Some(OUTPUT_STALLED_CLOSE_CODE),
                    Some("terminal output transport stalled"),
                );
            }
            return Ok((0, false));
        }

        let send_res = {
            let rec = self
                .records
                .get_mut(&client_id)
                .ok_or(ConnectionError::MissingState { client_id })?;
            rec.transport.send(encoded)
        };

        let result = match send_res {
            Ok(v) => v,
            Err(_) => return Ok((0, false)),
        };

        if result == 0 {
            if has_overflow {
                return Ok((0, true));
            }
            if let Some(rec) = self.records.get_mut(&client_id) {
                rec.transport.close(
                    Some(OUTPUT_STALLED_CLOSE_CODE),
                    Some("output delivery failed"),
                );
            }
            return Ok((0, false));
        }

        let has_excused = self
            .records
            .get(&client_id)
            .is_some_and(|r| r.excused.is_some());
        if has_excused {
            if let Some(rec) = self.records.get_mut(&client_id)
                && let Some(excused) = rec.excused.as_mut()
            {
                excused.last = excused.last.saturating_add(bytes);
            }
            let _ = self.excused_bytes(client_id)?;
        }

        let after = self
            .records
            .get(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?
            .transport
            .buffered_amount();
        if oversized && after > 0 {
            let frame_id = self.next_excused_id;
            self.next_excused_id = self.next_excused_id.saturating_add(1);
            let expires_at = clock
                .now_ms()
                .saturating_add(OUTPUT_STALL_MS)
                .saturating_add(crossing_ms(after));
            let frame = ExcusedFrame {
                id: frame_id,
                ahead: after,
                frame: bytes.min(after),
                expires_at,
            };
            if let Some(rec) = self.records.get_mut(&client_id) {
                let excused = rec.excused.get_or_insert_with(|| ExcusedState {
                    frames: Vec::new(),
                    last: after,
                });
                excused.frames.push(frame);
            }
        }

        Ok((result, false))
    }

    /// Processes deterministic timers: excused oversized-frame stall deadlines and Portal recheck timers.
    pub fn tick(&mut self, clock: &dyn Clock) {
        let now = clock.now_ms();
        let ids: Vec<ClientId> = self.records.keys().copied().collect();
        for id in ids {
            let (closing, expired_frames, recheck_due) = {
                let Some(rec) = self.records.get(&id) else {
                    continue;
                };
                if rec.closing {
                    continue;
                }
                let expired: Vec<u64> = rec
                    .excused
                    .as_ref()
                    .map(|ex| {
                        ex.frames
                            .iter()
                            .filter(|f| f.expires_at <= now)
                            .map(|f| f.id)
                            .collect()
                    })
                    .unwrap_or_default();
                let recheck = rec.recheck_at.is_some_and(|at| at <= now);
                (rec.closing, expired, recheck)
            };
            if closing {
                continue;
            }
            if !expired_frames.is_empty() {
                let _ = self.excused_bytes(id);
                let still_present = self.records.get(&id).is_some_and(|rec| {
                    rec.excused
                        .as_ref()
                        .is_some_and(|ex| ex.frames.iter().any(|f| expired_frames.contains(&f.id)))
                });
                if still_present && let Some(rec) = self.records.get_mut(&id) {
                    rec.transport.close(
                        Some(OUTPUT_STALLED_CLOSE_CODE),
                        Some("terminal output transport stalled"),
                    );
                }
            }
            if recheck_due && let Some(rec) = self.records.get_mut(&id) {
                rec.recheck_at = None;
                rec.transport
                    .close(Some(1000), Some("Portal sign-in check"));
            }
        }
    }

    /// Returns whether `client_id` is allowed to type/drive (`mayType` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn may_type(&self, client_id: ClientId) -> Result<bool, ConnectionError> {
        let rec = self
            .records
            .get(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?;
        Ok(self.clients.contains(&client_id)
            && !rec.closing
            && !rec.revoked
            && !rec.data.read_only
            && rec.mode != ClientRole::Observe)
    }

    /// Validates that `client_id` is authorized to drive (`authorizeSocket` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`], [`ConnectionError::PairingRequired`],
    /// [`ConnectionError::DeviceRevoked`], or [`ConnectionError::ReadOnly`].
    pub fn authorize_socket(&self, client_id: ClientId) -> Result<(), ConnectionError> {
        let rec = self
            .records
            .get(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?;
        if rec.gated {
            return Err(ConnectionError::PairingRequired);
        }
        if rec.revoked {
            return Err(ConnectionError::DeviceRevoked);
        }
        if rec.data.read_only || rec.mode == ClientRole::Observe {
            return Err(ConnectionError::ReadOnly);
        }
        Ok(())
    }

    /// Admits a newly upgraded connection, checking gate, device revocation, lock refusal,
    /// and Portal recheck timer (`admit` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn admit(
        &mut self,
        client_id: ClientId,
        check: AdmissionCheck,
        clock: &dyn Clock,
    ) -> Result<bool, ConnectionError> {
        let (open, has_device, read_only, has_until_lock, recheck_ms) = {
            let rec = self
                .records
                .get(&client_id)
                .ok_or(ConnectionError::MissingState { client_id })?;
            (
                rec.data.open,
                rec.data.device_id.is_some(),
                rec.data.read_only,
                rec.data.has_until_lock,
                rec.data.recheck_ms,
            )
        };

        if open {
            if let Some(rec) = self.records.get_mut(&client_id) {
                rec.watching_gate = true;
            }
            if check.gate_closed {
                self.end(client_id, EndReason::Gated)?;
            }
            if self.records.get(&client_id).is_some_and(|r| r.revoked) {
                return Ok(false);
            }
        }

        if has_device {
            if let Some(rec) = self.records.get_mut(&client_id) {
                rec.watching_device = true;
            }
            if check.device_revoked {
                self.end(client_id, EndReason::Revoked)?;
            }
            let revoked = self.records.get(&client_id).is_some_and(|r| r.revoked);
            if !revoked && !read_only && !check.can_drive {
                self.end(client_id, EndReason::Revoked)?;
            }
            if self.records.get(&client_id).is_some_and(|r| r.revoked) {
                return Ok(false);
            }
        }

        if has_until_lock {
            if let Some(rec) = self.records.get_mut(&client_id) {
                rec.watching_lock = true;
            }
            if check.lock_refused {
                self.end(client_id, EndReason::Revoked)?;
            }
            if self.records.get(&client_id).is_some_and(|r| r.revoked) {
                return Ok(false);
            }
        }

        if let Some(ms) = recheck_ms
            && let Some(rec) = self.records.get_mut(&client_id)
        {
            rec.recheck_at = Some(clock.now_ms().saturating_add(ms));
        }

        Ok(true)
    }

    /// Updates the connection's role and increments `roles` on each actual change (`setRole` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn set_role(
        &mut self,
        client_id: ClientId,
        mode: ClientRole,
    ) -> Result<(), ConnectionError> {
        let rec = self
            .records
            .get_mut(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?;
        if rec.mode != mode {
            rec.roles = rec.roles.saturating_add(1);
        }
        rec.mode = mode;
        Ok(())
    }

    /// Starts or updates an observe watch on `pane_id` for `client_id`, enforcing [`MAX_WATCHES`]
    /// and single-process-per-pane replacement (`watchPane` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn watch_pane(
        &mut self,
        client_id: ClientId,
        pane_id: &str,
        geometry: Geometry,
        clock: &dyn Clock,
    ) -> Result<(), ConnectionError> {
        let rec = self
            .records
            .get_mut(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?;

        if rec.waiting.contains_key(pane_id) {
            rec.waiting.insert(pane_id.to_owned(), geometry);
            return Ok(());
        }

        if let Some(current) = rec.watches.get_mut(pane_id)
            && current.wanted()
        {
            current.next = Some(geometry);
            current.over = true;
            if !current.stopped {
                current.stopped = true;
                let watch_id = current.watch_id;
                self.hooks.kill_watch(watch_id);
            }
            return Ok(());
        }

        let mut views = rec.waiting.len();
        for view in rec.watches.values() {
            if view.wanted() {
                views = views.saturating_add(1);
            }
        }
        if views >= MAX_WATCHES {
            let _ = self.send(
                client_id,
                &json!({ "type": "watch-end", "pane_id": pane_id }),
                clock,
            )?;
            return Ok(());
        }

        if let Some(current) = rec.watches.get_mut(pane_id) {
            current.next = Some(geometry);
            current.over = true;
            if !current.stopped {
                current.stopped = true;
                let watch_id = current.watch_id;
                self.hooks.kill_watch(watch_id);
            }
            return Ok(());
        }

        if rec.watches.len() >= MAX_WATCHES {
            rec.waiting.insert(pane_id.to_owned(), geometry);
            return Ok(());
        }

        self.start_view(client_id, pane_id, geometry, clock)
    }

    fn start_waiting(
        &mut self,
        client_id: ClientId,
        clock: &dyn Clock,
    ) -> Result<(), ConnectionError> {
        loop {
            let next_waiting = {
                let rec = self
                    .records
                    .get_mut(&client_id)
                    .ok_or(ConnectionError::MissingState { client_id })?;
                if rec.watches.len() >= MAX_WATCHES {
                    return Ok(());
                }
                rec.waiting.shift_remove_index(0)
            };
            let Some((pane_id, geometry)) = next_waiting else {
                return Ok(());
            };
            self.start_view(client_id, &pane_id, geometry, clock)?;
        }
    }

    fn start_view(
        &mut self,
        client_id: ClientId,
        pane_id: &str,
        geometry: Geometry,
        clock: &dyn Clock,
    ) -> Result<(), ConnectionError> {
        match self.hooks.start_watch(client_id, pane_id, geometry) {
            Ok(watch_id) => {
                if let Some(rec) = self.records.get_mut(&client_id) {
                    rec.watches.insert(
                        pane_id.to_owned(),
                        PaneView {
                            watch_id,
                            over: false,
                            stopped: false,
                            next: None,
                        },
                    );
                }
                Ok(())
            }
            Err(_) => {
                let _ = self.send(
                    client_id,
                    &json!({ "type": "watch-end", "pane_id": pane_id }),
                    clock,
                )?;
                Ok(())
            }
        }
    }

    /// Delivers a frame emitted by an active pane observe watch (`onFrame`).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn on_watch_frame(
        &mut self,
        client_id: ClientId,
        pane_id: &str,
        data: &str,
        clock: &dyn Clock,
    ) -> Result<i64, ConnectionError> {
        self.send(
            client_id,
            &json!({ "type": "watch-data", "pane_id": pane_id, "data": data }),
            clock,
        )
    }

    /// Signals that a pane observe watch ended naturally (`onEnd`).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn on_watch_end(
        &mut self,
        client_id: ClientId,
        pane_id: &str,
        watch_id: u64,
        clock: &dyn Clock,
    ) -> Result<(), ConnectionError> {
        let should_send = {
            let rec = self
                .records
                .get_mut(&client_id)
                .ok_or(ConnectionError::MissingState { client_id })?;
            if let Some(view) = rec.watches.get_mut(pane_id)
                && view.watch_id == watch_id
                && !view.over
            {
                view.over = true;
                true
            } else {
                false
            }
        };
        if should_send {
            let _ = self.send(
                client_id,
                &json!({ "type": "watch-end", "pane_id": pane_id }),
                clock,
            )?;
        }
        Ok(())
    }

    /// Signals that a pane observe watch process has fully exited (`process.exited`).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn on_watch_exited(
        &mut self,
        client_id: ClientId,
        pane_id: &str,
        watch_id: u64,
        clock: &dyn Clock,
    ) -> Result<(), ConnectionError> {
        let matches = self
            .records
            .get(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?
            .watches
            .get(pane_id)
            .is_some_and(|v| v.watch_id == watch_id);
        if !matches {
            return Ok(());
        }

        self.on_watch_end(client_id, pane_id, watch_id, clock)?;

        let next_geom = {
            let rec = self
                .records
                .get_mut(&client_id)
                .ok_or(ConnectionError::MissingState { client_id })?;
            rec.watches.shift_remove(pane_id).and_then(|v| v.next)
        };

        if let Some(geometry) = next_geom {
            self.start_view(client_id, pane_id, geometry, clock)?;
        }
        self.start_waiting(client_id, clock)
    }

    /// Stops watching `pane_id` for `client_id` (`unwatchPane` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn unwatch_pane(
        &mut self,
        client_id: ClientId,
        pane_id: &str,
    ) -> Result<(), ConnectionError> {
        let rec = self
            .records
            .get_mut(&client_id)
            .ok_or(ConnectionError::MissingState { client_id })?;
        if rec.waiting.shift_remove(pane_id).is_some() {
            return Ok(());
        }
        let Some(view) = rec.watches.get_mut(pane_id) else {
            return Ok(());
        };
        view.next = None;
        view.over = true;
        if !view.stopped {
            view.stopped = true;
            let watch_id = view.watch_id;
            self.hooks.kill_watch(watch_id);
        }
        Ok(())
    }

    /// Kills all active and waiting observe watches for `client_id` (`killWatches` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn kill_watches(&mut self, client_id: ClientId) -> Result<(), ConnectionError> {
        let watch_ids: Vec<u64> = {
            let rec = self
                .records
                .get_mut(&client_id)
                .ok_or(ConnectionError::MissingState { client_id })?;
            let ids = rec.watches.values().map(|v| v.watch_id).collect();
            rec.watches.clear();
            rec.waiting.clear();
            ids
        };
        for watch_id in watch_ids {
            self.hooks.kill_watch(watch_id);
        }
        Ok(())
    }

    /// Ends a connection for the given [`EndReason`] (`end` in TS).
    ///
    /// # Errors
    /// Returns [`ConnectionError::MissingState`] if `client_id` is unknown.
    pub fn end(&mut self, client_id: ClientId, reason: EndReason) -> Result<(), ConnectionError> {
        {
            let rec = self
                .records
                .get_mut(&client_id)
                .ok_or(ConnectionError::MissingState { client_id })?;
            let was_active = rec.machine_events_active;
            rec.machine_events_active = false;
            rec.pending_notice = false;
            if was_active {
                self.hooks.on_stop_machine_events(client_id);
            }
        }

        match reason {
            EndReason::Stalled => {
                {
                    let rec = self
                        .records
                        .get_mut(&client_id)
                        .ok_or(ConnectionError::MissingState { client_id })?;
                    if rec.closing {
                        return Ok(());
                    }
                    rec.closing = true;
                }
                self.kill_watches(client_id)?;
                self.hooks.on_pending_close(client_id);
                self.clients.shift_remove(&client_id);
                self.hooks.on_detach_claimed(client_id);
                self.hooks.on_drop_claims(client_id);
                if let Some(rec) = self.records.get_mut(&client_id) {
                    rec.transport.close(
                        Some(OUTPUT_STALLED_CLOSE_CODE),
                        Some("terminal output consumer stalled"),
                    );
                }
                Ok(())
            }
            EndReason::Revoked | EndReason::Gated => {
                let why = if reason == EndReason::Gated {
                    "Pairing required"
                } else {
                    "Device access revoked"
                };
                let has_relay = {
                    let rec = self
                        .records
                        .get_mut(&client_id)
                        .ok_or(ConnectionError::MissingState { client_id })?;
                    if reason == EndReason::Gated {
                        rec.gated = true;
                    }
                    rec.revoked = true;
                    rec.closing = true;
                    rec.data.has_relay
                };
                self.kill_watches(client_id)?;
                self.clients.shift_remove(&client_id);
                self.present.shift_remove(&client_id);
                self.hooks.on_detach_claimed(client_id);
                self.hooks.on_drop_claims(client_id);
                if has_relay {
                    self.hooks.on_relay_close(client_id, Some(1008), Some(why));
                }
                if let Some(rec) = self.records.get_mut(&client_id) {
                    rec.transport.close(Some(1008), Some(why));
                }
                Ok(())
            }
            EndReason::Closed => {
                let (unwatch_device, unwatch_gate, unwatch_lock, has_relay) = {
                    let rec = self
                        .records
                        .get_mut(&client_id)
                        .ok_or(ConnectionError::MissingState { client_id })?;
                    rec.excused = None;
                    let ud = std::mem::take(&mut rec.watching_device);
                    let ug = std::mem::take(&mut rec.watching_gate);
                    let ul = std::mem::take(&mut rec.watching_lock);
                    rec.recheck_at = None;
                    rec.closing = true;
                    (ud, ug, ul, rec.data.has_relay)
                };
                if unwatch_device {
                    self.hooks.on_unwatch_device(client_id);
                }
                if unwatch_gate {
                    self.hooks.on_unwatch_gate(client_id);
                }
                if unwatch_lock {
                    self.hooks.on_unwatch_lock(client_id);
                }
                self.present.shift_remove(&client_id);
                if has_relay {
                    self.hooks.on_relay_close(client_id, None, None);
                    return Ok(());
                }
                self.kill_watches(client_id)?;
                self.hooks.on_pending_close(client_id);
                self.clients.shift_remove(&client_id);
                self.hooks.on_detach_claimed(client_id);
                self.hooks.on_drop_claims(client_id);
                Ok(())
            }
        }
    }

    /// Returns whether any open foreground Chat driver is attached with visible cards
    /// and conversation interest for `pane_id` (`chatConnected` in TS).
    #[must_use]
    pub fn chat_connected(&self, pane_id: &str) -> bool {
        for &id in &self.clients {
            let Some(rec) = self.records.get(&id) else {
                continue;
            };
            if rec.transport.ready_state() == WS_READY_STATE_OPEN
                && !rec.closing
                && !rec.revoked
                && !rec.data.read_only
                && rec.mode != ClientRole::Observe
                && rec.data.conversation_interests.contains(pane_id)
                && rec
                    .data
                    .attached
                    .get(pane_id)
                    .is_some_and(|a| a.visible_cards)
            {
                return true;
            }
        }
        false
    }
}
