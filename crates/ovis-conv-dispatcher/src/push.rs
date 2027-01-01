//! Push/watch interest and live conversation-delta contract coordinator.
//!
//! Models the full server-side watch & delta delivery contract verified by
//! `ovis/server/conversation-push.contract.test.ts` without network sockets or subprocesses:
//! - Attached vs detached `conversation-watch` interest tracking
//! - Strict validation (`invalid_conversation_watch`, `not_attached`, `too_many_conversation_watches`)
//! - Shared per-pane monitor reference counting (`monitor_size`)
//! - Detach, client disconnect, pane exit, and server `stop()` lifecycle (no monitor revival after stop)
//! - Scoped delivery of `conversation-changed` and `conversation-delta` frames exclusively to watching clients

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use js_blank::is_js_blank;
use ovis_conv_pagination::{
    ConversationDeltaCoalescer, ConversationDeltaEvent, ConversationDeltaMessage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{ConvDispatcherError, Result};

/// Maximum number of detached `conversation-watch` subscriptions per client.
pub const MAX_DETACHED_WATCHES: usize = 32;

/// Unique identifier for a connected client session.
pub type ClientId = u64;

/// Parsed `conversation-watch` client request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationWatchRequest {
    pub pane_id: String,
    pub enabled: bool,
    #[serde(default)]
    pub detached: bool,
}

impl ConversationWatchRequest {
    /// Validates a raw JSON `conversation-watch` payload with the exact field rules from Ovis:
    /// - `pane_id` must be a non-blank string (checked via `js_blank::is_js_blank`)
    /// - `enabled` must be a boolean
    /// - `detached`, if present, must be a boolean
    pub fn parse_json(value: &Value) -> Result<Self> {
        let Some(obj) = value.as_object() else {
            return Err(ConvDispatcherError::InvalidWatch(
                "payload must be an object".to_string(),
            ));
        };
        let Some(pane_id) = obj.get("pane_id").and_then(Value::as_str) else {
            return Err(ConvDispatcherError::InvalidWatch(
                "pane_id must be a string".to_string(),
            ));
        };
        if pane_id.is_empty() || is_js_blank(pane_id) {
            return Err(ConvDispatcherError::InvalidWatch(
                "pane_id must not be blank".to_string(),
            ));
        }
        let Some(enabled) = obj.get("enabled").and_then(Value::as_bool) else {
            return Err(ConvDispatcherError::InvalidWatch(
                "enabled must be a boolean".to_string(),
            ));
        };
        let detached = match obj.get("detached") {
            None => false,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => {
                    return Err(ConvDispatcherError::InvalidWatch(
                        "detached must be a boolean".to_string(),
                    ));
                }
            },
        };
        Ok(Self {
            pane_id: pane_id.to_string(),
            enabled,
            detached,
        })
    }
}

/// Outbound server frame emitted by [`ConversationWatchCoordinator`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum PushFrame {
    #[serde(rename = "conversation-changed")]
    ConversationChanged { pane_id: String, signature: String },
    #[serde(rename = "conversation-delta")]
    ConversationDelta(ConversationDeltaMessage),
    #[serde(rename = "error")]
    Error { code: String },
}

#[derive(Debug, Default)]
struct ClientWatchState {
    attached_panes: BTreeSet<String>,
    attached_watches: BTreeSet<String>,
    detached_watches: BTreeSet<String>,
    inbox: Vec<PushFrame>,
}

/// Coordinates per-client conversation watch interest, shared pane monitors, and live deltas.
pub struct ConversationWatchCoordinator {
    stopped: bool,
    clients: BTreeMap<ClientId, ClientWatchState>,
    /// Shared active monitor count per pane (`0` or `1` active monitor per watched pane).
    monitors: HashMap<String, usize>,
    /// Per-pane signature last broadcast.
    signatures: HashMap<String, String>,
    /// Coalesced delta sink shared with [`ConversationDeltaCoalescer`].
    emitted_deltas: Rc<RefCell<Vec<ConversationDeltaMessage>>>,
    /// Coalescer for live conversation deltas.
    coalescer: ConversationDeltaCoalescer<Box<dyn FnMut(ConversationDeltaMessage)>>,
    /// Monotonic virtual clock (ms) for deterministic coalescing.
    now_ms: i64,
}

impl Default for ConversationWatchCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl ConversationWatchCoordinator {
    /// Creates a new watch coordinator.
    #[must_use]
    pub fn new() -> Self {
        let emitted = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&emitted);
        let emit: Box<dyn FnMut(ConversationDeltaMessage)> = Box::new(move |msg| {
            sink.borrow_mut().push(msg);
        });
        Self {
            stopped: false,
            clients: BTreeMap::new(),
            monitors: HashMap::new(),
            signatures: HashMap::new(),
            emitted_deltas: emitted,
            coalescer: ConversationDeltaCoalescer::new(emit),
            now_ms: 0,
        }
    }

    /// Registers a new client connection.
    pub fn connect(&mut self, client_id: ClientId) {
        self.clients.entry(client_id).or_default();
    }

    /// Attaches a client to a pane (terminal-only attachment does NOT start a monitor).
    pub fn attach(&mut self, client_id: ClientId, pane_id: &str) {
        if self.stopped {
            return;
        }
        let client = self.clients.entry(client_id).or_default();
        client.attached_panes.insert(pane_id.to_string());
    }

    /// Detaches a client from a pane, releasing any attached (non-detached) watch for that pane.
    pub fn detach(&mut self, client_id: ClientId, pane_id: &str) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.attached_panes.remove(pane_id);
            client.attached_watches.remove(pane_id);
        }
        self.recompute_monitor(pane_id);
    }

    /// Disconnects a client and releases all attached and detached watch interests.
    pub fn disconnect(&mut self, client_id: ClientId) {
        let Some(removed) = self.clients.remove(&client_id) else {
            return;
        };
        let affected: BTreeSet<String> = removed
            .attached_watches
            .into_iter()
            .chain(removed.detached_watches)
            .collect();
        for pane_id in affected {
            self.recompute_monitor(&pane_id);
        }
    }

    /// Handles a pane exit (`pty-exit`): clears all attachments and attached watches for `pane_id`.
    pub fn on_pane_exit(&mut self, pane_id: &str) {
        for client in self.clients.values_mut() {
            client.attached_panes.remove(pane_id);
            client.attached_watches.remove(pane_id);
        }
        self.recompute_monitor(pane_id);
    }

    /// Stops the coordinator, tearing down all monitors and preventing future revival.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.coalescer.stop();
        for client in self.clients.values_mut() {
            client.attached_watches.clear();
            client.detached_watches.clear();
        }
        self.monitors.clear();
    }

    /// Returns whether the coordinator has been stopped.
    #[must_use]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Returns the shared monitor count for `pane_id` (`1` while at least one client watches it,
    /// `0` otherwise).
    #[must_use]
    pub fn monitor_size(&self, pane_id: &str) -> usize {
        self.monitors.get(pane_id).copied().unwrap_or(0)
    }

    /// Applies a `conversation-watch` request for `client_id`.
    pub fn handle_watch(
        &mut self,
        client_id: ClientId,
        req: ConversationWatchRequest,
    ) -> Result<()> {
        if self.stopped {
            return Ok(());
        }
        if req.pane_id.is_empty() || is_js_blank(&req.pane_id) {
            return Err(ConvDispatcherError::InvalidWatch(
                "pane_id must not be blank".to_string(),
            ));
        }

        let initial_sig = self
            .signatures
            .get(&req.pane_id)
            .cloned()
            .unwrap_or_else(|| format!("init:{}", req.pane_id));

        let client = self.clients.entry(client_id).or_default();
        if req.detached {
            if req.enabled {
                if !client.detached_watches.contains(&req.pane_id)
                    && client.detached_watches.len() >= MAX_DETACHED_WATCHES
                {
                    client.inbox.push(PushFrame::Error {
                        code: "too_many_conversation_watches".to_string(),
                    });
                    return Err(ConvDispatcherError::TooManyWatches {
                        limit: MAX_DETACHED_WATCHES,
                    });
                }
                client.detached_watches.insert(req.pane_id.clone());
                client.inbox.push(PushFrame::ConversationChanged {
                    pane_id: req.pane_id.clone(),
                    signature: initial_sig,
                });
            } else {
                client.detached_watches.remove(&req.pane_id);
            }
        } else if req.enabled {
            if !client.attached_panes.contains(&req.pane_id) {
                client.inbox.push(PushFrame::Error {
                    code: "not_attached".to_string(),
                });
                return Err(ConvDispatcherError::NotAttached(req.pane_id));
            }
            client.attached_watches.insert(req.pane_id.clone());
            client.inbox.push(PushFrame::ConversationChanged {
                pane_id: req.pane_id.clone(),
                signature: initial_sig,
            });
        } else {
            client.attached_watches.remove(&req.pane_id);
        }

        self.recompute_monitor(&req.pane_id);
        Ok(())
    }

    /// Parses and applies a raw JSON `conversation-watch` message, emitting an in-band `error`
    /// frame on validation failure without closing the client.
    pub fn handle_watch_json(&mut self, client_id: ClientId, value: &Value) -> Result<()> {
        match ConversationWatchRequest::parse_json(value) {
            Ok(req) => self.handle_watch(client_id, req),
            Err(err) => {
                let client = self.clients.entry(client_id).or_default();
                client.inbox.push(PushFrame::Error {
                    code: "invalid_conversation_watch".to_string(),
                });
                Err(err)
            }
        }
    }

    /// Broadcasts a `conversation-changed` notification for `pane_id` to all clients currently
    /// watching `pane_id` (attached or detached). Does not notify terminal-only clients.
    pub fn notify_change(&mut self, pane_id: &str, signature: impl Into<String>) {
        if self.stopped {
            return;
        }
        let sig = signature.into();
        self.signatures.insert(pane_id.to_string(), sig.clone());
        if self.monitor_size(pane_id) == 0 {
            return;
        }
        for client in self.clients.values_mut() {
            if client.attached_watches.contains(pane_id)
                || client.detached_watches.contains(pane_id)
            {
                client.inbox.push(PushFrame::ConversationChanged {
                    pane_id: pane_id.to_string(),
                    signature: sig.clone(),
                });
            }
        }
    }

    /// Pushes a live delta event through the coalescer and delivers flushed frames only to
    /// clients watching `pane_id`.
    pub fn publish_delta(&mut self, pane_id: &str, event: ConversationDeltaEvent) {
        if self.stopped {
            return;
        }
        self.coalescer.push(pane_id, event, self.now_ms);
        self.deliver_emitted();
    }

    /// Advances the coalescer clock by `advance_ms` and flushes any due deltas to watching clients.
    pub fn tick_deltas(&mut self, advance_ms: i64) {
        if self.stopped {
            return;
        }
        self.now_ms = self.now_ms.saturating_add(advance_ms);
        self.coalescer.tick(self.now_ms);
        self.deliver_emitted();
    }

    /// Drains all queued outbound frames for `client_id`.
    pub fn drain_frames(&mut self, client_id: ClientId) -> Vec<PushFrame> {
        self.clients
            .get_mut(&client_id)
            .map(|c| std::mem::take(&mut c.inbox))
            .unwrap_or_default()
    }

    /// Returns whether `client_id` is currently watching `pane_id`.
    #[must_use]
    pub fn is_watching(&self, client_id: ClientId, pane_id: &str) -> bool {
        self.clients.get(&client_id).is_some_and(|c| {
            c.attached_watches.contains(pane_id) || c.detached_watches.contains(pane_id)
        })
    }

    fn deliver_emitted(&mut self) {
        let frames: Vec<ConversationDeltaMessage> =
            std::mem::take(&mut *self.emitted_deltas.borrow_mut());
        for frame in frames {
            let pane_id = frame.pane_id.as_str();
            for client in self.clients.values_mut() {
                if client.attached_watches.contains(pane_id)
                    || client.detached_watches.contains(pane_id)
                {
                    client
                        .inbox
                        .push(PushFrame::ConversationDelta(frame.clone()));
                }
            }
        }
    }

    fn recompute_monitor(&mut self, pane_id: &str) {
        if self.stopped {
            self.monitors.remove(pane_id);
            return;
        }
        let any_watcher = self
            .clients
            .values()
            .any(|c| c.attached_watches.contains(pane_id) || c.detached_watches.contains(pane_id));
        if any_watcher {
            self.monitors.insert(pane_id.to_string(), 1);
        } else {
            self.monitors.remove(pane_id);
        }
    }
}
