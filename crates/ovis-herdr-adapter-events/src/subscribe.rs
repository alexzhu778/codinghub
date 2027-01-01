//! 1:1 Rust port of `subscribe` from Ovis `v0.5.16` `server/herdr-core/adapter.ts`.
//!
//! Translates [`CoreChange`] records from [`CoreModel`] into `herdr` event frames while
//! maintaining strict acknowledgement-before-event ordering, `PanePlaces` hearing counts,
//! layout watcher registration, ACP status forwarding, oversize-line errors, and clean
//! teardown on resync/disconnect.

use std::collections::HashSet;

use indexmap::IndexMap;
use ovis_herdr_adapter_core::{
    is_structure_event, AcpChildInfo, AcpRegistry, HcError, HcEvent, LifecycleKind,
    OpenCodeSessionTracker, PanePlaces, Request, STATUS_EVENT,
};
use ovis_herdr_layout::snapshot::status_time_supported;
use ovis_herdr_layout::types::{CoreHost, CoreStatusTime, HcStatus};
use serde_json::{json, Map, Value};

use crate::connection::{ConnectionState, SocketSink};
use crate::core_model::{CoreChange, CoreModel, CoreModelCallbacks};
use crate::error::AdapterEventsError;
use crate::event_stream::{
    open_event_stream, EventStream, EventStreamSignal, HcEventStreamClient, EVENT_LINE_BYTES,
};

/// Parsed subscription filter extracted from `events.subscribe` `params.subscriptions`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubscriptionFilter {
    /// Pane IDs subscribed to `pane.agent_status_changed`.
    pub status_panes: HashSet<String>,
    /// Whether any structural (non-status/focus/output) event type was requested.
    pub structure: bool,
}

impl SubscriptionFilter {
    /// Parses `request.params["subscriptions"]` matching `adapter.ts` `subscribe`.
    #[must_use]
    pub fn from_params(params: &Map<String, Value>) -> Self {
        let mut status_panes = HashSet::new();
        let mut structure = false;

        if let Some(entries) = params.get("subscriptions").and_then(Value::as_array) {
            for entry in entries {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                let Some(kind) = obj.get("type").and_then(Value::as_str) else {
                    continue;
                };
                if kind == STATUS_EVENT {
                    if let Some(pane_id) = obj.get("pane_id").and_then(Value::as_str) {
                        status_panes.insert(pane_id.to_owned());
                    }
                }
                if is_structure_event(kind) {
                    structure = true;
                }
            }
        }

        Self {
            status_panes,
            structure,
        }
    }

    /// Returns `true` when neither status panes nor structural events were requested (e.g. focus-only).
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.status_panes.is_empty() && !self.structure
    }
}

/// Callbacks bridging [`CoreModel`] into [`OpenCodeSessionTracker`] and an optional `observe_seen`.
pub(crate) struct SubscriptionModelCallbacks<'a, H, F>
where
    H: ovis_herdr_adapter_core::LabelHcClient + ?Sized,
    F: FnMut(&str, u64, &IndexMap<String, String>),
{
    pub hc: &'a H,
    pub tracker: &'a mut OpenCodeSessionTracker,
    pub observe_seen: Option<&'a mut F>,
}

impl<H, F> CoreModelCallbacks for SubscriptionModelCallbacks<'_, H, F>
where
    H: ovis_herdr_adapter_core::LabelHcClient + ?Sized,
    F: FnMut(&str, u64, &IndexMap<String, String>),
{
    fn first_turn(&mut self, address: &str, turn: u64) -> u64 {
        self.tracker.first_turn(address, Some(turn))
    }

    fn observe_seen(&mut self, address: &str, turn: u64, labels: &IndexMap<String, String>) {
        if let Some(obs) = self.observe_seen.as_deref_mut() {
            obs(address, turn, labels);
        }
    }

    fn note_session(
        &mut self,
        address: &str,
        status: Option<&HcStatus>,
        records: Option<&Value>,
        labels: Option<&IndexMap<String, String>>,
    ) {
        let _ = self
            .tracker
            .note_session(self.hc, address, status, records, labels);
    }
}

/// Active `events.subscribe` session bridging `hc`'s event stream to a client [`ConnectionState`].
#[derive(Debug)]
pub struct EventSubscription {
    request_id: String,
    filter: SubscriptionFilter,
    model: CoreModel,
    stream: EventStream,
    channel_id: Option<u64>,
    timed: bool,
    acknowledged: bool,
    queued: Vec<String>,
    ended: bool,
    hearing: bool,
    watches_layout: bool,
}

impl EventSubscription {
    /// Returns the originating `events.subscribe` request ID.
    #[must_use]
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Returns the parsed [`SubscriptionFilter`].
    #[must_use]
    pub const fn filter(&self) -> &SubscriptionFilter {
        &self.filter
    }

    /// Returns the open `hc` channel ID, if any.
    #[must_use]
    pub const fn channel_id(&self) -> Option<u64> {
        self.channel_id
    }

    /// Returns `true` if `subscription_started` has been sent.
    #[must_use]
    pub const fn is_acknowledged(&self) -> bool {
        self.acknowledged
    }

    /// Returns `true` if this subscription has ended.
    #[must_use]
    pub const fn is_ended(&self) -> bool {
        self.ended
    }

    /// Returns `true` if this subscription currently registers a layout watcher.
    #[must_use]
    pub const fn watches_layout(&self) -> bool {
        self.watches_layout
    }

    /// Returns `true` if this subscription is currently counted in `PanePlaces::hearing`.
    #[must_use]
    pub const fn is_hearing(&self) -> bool {
        self.hearing
    }

    /// Starts an `events.subscribe` session for `request`.
    ///
    /// - If the filter is a no-op (focus-only), sends `subscription_started` immediately without
    ///   opening an `hc` stream.
    /// - Otherwise checks `hc.hello()` for `core_status_time` support, opens `hc`'s event stream,
    ///   feeds any `initial_chunks` bundled with the open reply, seeds [`CoreModel`], registers
    ///   `places.hearing_changed(true)` and layout watching, sends `subscription_started` BEFORE
    ///   any queued events, and flushes queued frames in FIFO order.
    /// - If opening fails with [`HcError`], sends a `connect_failed` error frame and ends the
    ///   connection.
    #[allow(clippy::too_many_arguments)]
    pub fn start<H, F>(
        hc: &H,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        request: &Request,
        host: CoreHost,
        places: &mut PanePlaces,
        tracker: &mut OpenCodeSessionTracker,
        observe_seen: Option<&mut F>,
        acp: Option<&dyn AcpRegistry>,
        initial_chunks: &[&[u8]],
    ) -> Result<Option<Self>, AdapterEventsError>
    where
        H: ovis_herdr_adapter_core::AdapterHcClient + HcEventStreamClient + ?Sized,
        F: FnMut(&str, u64, &IndexMap<String, String>),
    {
        let filter = SubscriptionFilter::from_params(&request.params);
        if filter.is_noop() {
            let ack = Self::ack_frame(&request.id);
            conn.send(sink, &ack, false)?;
            return Ok(None);
        }

        let hello = match hc.hello() {
            Ok(h) => h,
            Err(err) => {
                Self::send_connect_failed(conn, sink, &request.id, &err)?;
                return Ok(None);
            }
        };
        let timed = status_time_supported(&hello.version);

        let (stream, opened) = match open_event_stream(hc) {
            Ok(pair) => pair,
            Err(err) => {
                Self::send_connect_failed(conn, sink, &request.id, &err)?;
                return Ok(None);
            }
        };

        let mut sub = Self {
            request_id: request.id.clone(),
            filter,
            model: CoreModel::new(host),
            stream,
            channel_id: Some(opened.channel_id),
            timed,
            acknowledged: false,
            queued: Vec::new(),
            ended: false,
            hearing: false,
            watches_layout: false,
        };

        let mut cb = SubscriptionModelCallbacks {
            hc,
            tracker,
            observe_seen,
        };

        // Feed any bytes bundled with the hc subscribe response before seed (they wait in early).
        for chunk in initial_chunks {
            sub.process_chunk(chunk, hc, conn, sink, places, &mut cb, acp)?;
        }

        let seed_changes = sub.model.seed(&opened.terminals, &mut cb);
        if !sub.ended {
            sub.deliver(&seed_changes, conn, sink, acp)?;
        }

        // If the herdr side went away, or hc's stream already ended (e.g. `missed` bundled with
        // the answer), close hc's stream and end without acknowledging.
        if sub.ended || conn.is_closed() || conn.is_ending() {
            sub.end(hc, conn, sink, places)?;
            return Ok(None);
        }

        if sub.filter.structure {
            sub.watches_layout = true;
        }
        places.hearing_changed(true);
        sub.hearing = true;

        let ack = Self::ack_frame(&sub.request_id);
        conn.send(sink, &ack, false)?;
        sub.acknowledged = true;

        let pending = std::mem::take(&mut sub.queued);
        for frame in pending {
            conn.send(sink, &frame, false)?;
        }

        Ok(Some(sub))
    }

    /// Feeds a chunk of raw bytes received on `hc`'s event stream into this subscription.
    #[allow(clippy::too_many_arguments)]
    pub fn feed_chunk<H, F>(
        &mut self,
        chunk: &[u8],
        hc: &H,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        places: &mut PanePlaces,
        tracker: &mut OpenCodeSessionTracker,
        observe_seen: Option<&mut F>,
        acp: Option<&dyn AcpRegistry>,
    ) -> Result<(), AdapterEventsError>
    where
        H: ovis_herdr_adapter_core::LabelHcClient + HcEventStreamClient + ?Sized,
        F: FnMut(&str, u64, &IndexMap<String, String>),
    {
        let mut cb = SubscriptionModelCallbacks {
            hc,
            tracker,
            observe_seen,
        };
        self.process_chunk(chunk, hc, conn, sink, places, &mut cb, acp)
    }

    /// Handles closure of `hc`'s underlying event stream (`onClose: () => on.resync()`).
    pub fn on_hc_stream_close<H>(
        &mut self,
        hc: &H,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        places: &mut PanePlaces,
    ) -> Result<(), AdapterEventsError>
    where
        H: HcEventStreamClient + ?Sized,
    {
        let _ = self.stream.on_close();
        self.end(hc, conn, sink, places)
    }

    /// Emits a `layout.updated` frame if this subscription watches structural/layout changes.
    pub fn notify_layout_changed(
        &mut self,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
    ) -> Result<(), AdapterEventsError> {
        if self.ended || !self.watches_layout {
            return Ok(());
        }
        self.emit_lifecycle(LifecycleKind::Layout, None, conn, sink)
    }

    /// Forwards an ACP child status update (`acp.onStatus` in `adapter.ts`).
    pub fn notify_acp_status(
        &mut self,
        child: &AcpChildInfo,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
    ) -> Result<(), AdapterEventsError> {
        if self.ended {
            return Ok(());
        }
        if self.filter.status_panes.contains(&child.terminal) {
            let agent = if child.agent_gone {
                Value::Null
            } else {
                Value::String(child.harness.clone())
            };
            let data = json!({
                "pane_id": child.terminal,
                "agent_status": child.status,
                "agent": agent,
            });
            self.emit(STATUS_EVENT, data, conn, sink)?;
        }
        self.emit_lifecycle(LifecycleKind::Layout, None, conn, sink)
    }

    /// Releases `PanePlaces` hearing state, layout watcher, and `hc` stream channel cleanly.
    ///
    /// Idempotent: safe to call multiple times (e.g., on `missed` followed by socket close).
    pub fn cleanup<H>(&mut self, places: &mut PanePlaces, hc: &H) -> Result<(), AdapterEventsError>
    where
        H: HcEventStreamClient + ?Sized,
    {
        self.ended = true;
        if self.hearing {
            places.hearing_changed(false);
            self.hearing = false;
        }
        self.watches_layout = false;
        if let Some(channel_id) = self.channel_id.take() {
            hc.close_event_stream(channel_id)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn process_chunk<H, C>(
        &mut self,
        chunk: &[u8],
        hc: &H,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        places: &mut PanePlaces,
        cb: &mut C,
        acp: Option<&dyn AcpRegistry>,
    ) -> Result<(), AdapterEventsError>
    where
        H: HcEventStreamClient + ?Sized,
        C: CoreModelCallbacks + ?Sized,
    {
        let signals = self.stream.feed(chunk);
        for signal in signals {
            match signal {
                EventStreamSignal::Heard => {}
                EventStreamSignal::Event { event, .. } => {
                    self.handle_event(event, conn, sink, places, cb, acp)?;
                }
                EventStreamSignal::Resync { .. } => {
                    self.end(hc, conn, sink, places)?;
                }
                EventStreamSignal::TooLong { .. } => {
                    self.cleanup(places, hc)?;
                    let err_frame = format!(
                        "{}\n",
                        json!({
                            "id": self.request_id,
                            "error": {
                                "code": "bad_frame",
                                "message": format!("hc event line exceeds {EVENT_LINE_BYTES} bytes"),
                            }
                        })
                    );
                    conn.send(sink, &err_frame, true)?;
                }
            }
        }
        Ok(())
    }

    fn handle_event<C: CoreModelCallbacks + ?Sized>(
        &mut self,
        event: HcEvent,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        places: &mut PanePlaces,
        cb: &mut C,
        acp: Option<&dyn AcpRegistry>,
    ) -> Result<(), AdapterEventsError> {
        places.hear(&event);
        if !self.ended {
            let changes = self.model.event(event, cb);
            self.deliver(&changes, conn, sink, acp)?;
        }
        Ok(())
    }

    fn end<H>(
        &mut self,
        hc: &H,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        places: &mut PanePlaces,
    ) -> Result<(), AdapterEventsError>
    where
        H: HcEventStreamClient + ?Sized,
    {
        if self.ended && self.channel_id.is_none() && !self.hearing {
            return Ok(());
        }
        let close_res = self.cleanup(places, hc);
        let flush_res = conn.end_when_drained(sink);
        close_res?;
        flush_res?;
        Ok(())
    }

    fn deliver(
        &mut self,
        changes: &[CoreChange],
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        acp: Option<&dyn AcpRegistry>,
    ) -> Result<(), AdapterEventsError> {
        for change in changes {
            match change {
                CoreChange::Status {
                    terminal,
                    shown,
                    agent,
                    core_status_time,
                    ..
                } => {
                    self.tell(
                        terminal,
                        shown,
                        agent.as_deref(),
                        core_status_time.as_ref(),
                        conn,
                        sink,
                        acp,
                    )?;
                }
                CoreChange::Created { terminal } => {
                    self.emit_lifecycle(LifecycleKind::Created, terminal.as_deref(), conn, sink)?;
                }
                CoreChange::Exited { terminal } => {
                    self.emit_lifecycle(LifecycleKind::Exited, terminal.as_deref(), conn, sink)?;
                }
                CoreChange::Closed { terminal } => {
                    self.emit_lifecycle(LifecycleKind::Closed, terminal.as_deref(), conn, sink)?;
                }
                CoreChange::Updated { terminal } => {
                    self.emit_lifecycle(LifecycleKind::Updated, terminal.as_deref(), conn, sink)?;
                }
                CoreChange::Layout => {
                    self.emit_lifecycle(LifecycleKind::Layout, None, conn, sink)?;
                }
                CoreChange::HolderLost => {
                    self.emit_lifecycle(LifecycleKind::HolderLost, None, conn, sink)?;
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn tell(
        &mut self,
        terminal: &str,
        shown: &str,
        agent: Option<&str>,
        core_status_time: Option<&CoreStatusTime>,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        acp: Option<&dyn AcpRegistry>,
    ) -> Result<(), AdapterEventsError> {
        if acp.is_some_and(|reg| reg.for_pane(terminal).is_some()) {
            return Ok(());
        }
        if !self.filter.status_panes.contains(terminal) {
            return Ok(());
        }
        let mut data = Map::new();
        data.insert("pane_id".to_owned(), Value::String(terminal.to_owned()));
        data.insert("agent_status".to_owned(), Value::String(shown.to_owned()));
        data.insert(
            "agent".to_owned(),
            agent.map_or(Value::Null, |a| Value::String(a.to_owned())),
        );
        if self.timed {
            if let Some(time) = core_status_time {
                data.insert("core_status_time".to_owned(), serde_json::to_value(time)?);
            }
        }
        self.emit(STATUS_EVENT, Value::Object(data), conn, sink)
    }

    fn emit_lifecycle(
        &mut self,
        kind: LifecycleKind,
        terminal: Option<&str>,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
    ) -> Result<(), AdapterEventsError> {
        if !self.filter.structure {
            return Ok(());
        }
        let (event, payload_type) = kind.wire_pair();
        let mut data = Map::new();
        data.insert("type".to_owned(), Value::String(payload_type.to_owned()));
        if let Some(term) = terminal.filter(|s| !s.is_empty()) {
            data.insert("pane_id".to_owned(), Value::String(term.to_owned()));
        }
        self.emit(event, Value::Object(data), conn, sink)
    }

    fn emit(
        &mut self,
        event: &str,
        data: Value,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
    ) -> Result<(), AdapterEventsError> {
        let frame = format!("{}\n", json!({ "event": event, "data": data }));
        if self.acknowledged {
            conn.send(sink, &frame, false)?;
        } else {
            self.queued.push(frame);
        }
        Ok(())
    }

    fn ack_frame(request_id: &str) -> String {
        format!(
            "{}\n",
            json!({
                "id": request_id,
                "result": { "type": "subscription_started" }
            })
        )
    }

    fn send_connect_failed(
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        request_id: &str,
        err: &HcError,
    ) -> Result<(), AdapterEventsError> {
        let frame = format!(
            "{}\n",
            json!({
                "id": request_id,
                "error": {
                    "code": "connect_failed",
                    "message": err.message,
                }
            })
        );
        conn.send(sink, &frame, true)
    }
}
