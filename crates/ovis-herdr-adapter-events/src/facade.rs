//! Public adapter facade (`startHerdrCoreAdapter` / [`HerdrCoreAdapterFacade`]) aggregating
//! `ovis-herdr-adapter-core` ([`AdapterCore`], [`PanePlaces`], [`OpenCodeSessionTracker`],
//! [`parse_request`]) with Crate 2's event stream, [`ConnectionState`], and [`EventSubscription`].

use indexmap::IndexMap;
use ovis_herdr_adapter_core::{
    parse_request, AcpChildInfo, AcpRegistry, AdapterCore, AdapterDeps, AdapterHcClient,
    AdapterOptions, HerdrCoreAdapter, Reply, StopOptions,
};
use ovis_herdr_layout::agent::core_host;
use serde_json::json;

use crate::connection::{ConnectionReadOutcome, ConnectionState, SocketSink};
use crate::error::AdapterEventsError;
use crate::event_stream::HcEventStreamClient;
use crate::subscribe::EventSubscription;

/// Combined `hc` client trait supporting both RPC methods and `events.subscribe` streams.
pub trait AdapterRuntimeClient: AdapterHcClient + HcEventStreamClient {}

impl<T: AdapterHcClient + HcEventStreamClient + ?Sized> AdapterRuntimeClient for T {}

/// Socket liveness & stale-file cleanup abstraction for [`start_herdr_core_adapter`].
pub trait SocketProbe {
    /// Returns `true` if a socket file already exists at `socket_path`.
    fn exists(&self, socket_path: &str) -> bool;

    /// Probes whether another process is actively listening on `socket_path`.
    ///
    /// Returns `Ok(true)` if connectable, `Ok(false)` if refused/missing (`ECONNREFUSED`/`ENOENT`),
    /// or `Err` on unexpected I/O failure.
    fn is_listening(&self, socket_path: &str) -> Result<bool, AdapterEventsError>;

    /// Removes a stale socket file at `socket_path` (ignoring `ENOENT`).
    fn remove_file(&self, socket_path: &str) -> Result<(), AdapterEventsError>;
}

/// Deterministic in-memory [`SocketProbe`] for offline tests.
#[derive(Debug, Default, Clone)]
pub struct StubSocketProbe {
    pub exists: bool,
    pub listening: bool,
    pub removed: bool,
}

impl StubSocketProbe {
    #[must_use]
    pub const fn new(exists: bool, listening: bool) -> Self {
        Self {
            exists,
            listening,
            removed: false,
        }
    }
}

impl SocketProbe for StubSocketProbe {
    fn exists(&self, _socket_path: &str) -> bool {
        self.exists && !self.removed
    }

    fn is_listening(&self, _socket_path: &str) -> Result<bool, AdapterEventsError> {
        Ok(self.listening)
    }

    fn remove_file(&self, _socket_path: &str) -> Result<(), AdapterEventsError> {
        Ok(())
    }
}

/// Real Unix domain socket probe using `std::os::unix::net::UnixStream` (zero `unsafe`).
#[cfg(unix)]
#[derive(Debug, Default, Clone, Copy)]
pub struct UnixSocketProbe;

#[cfg(unix)]
impl SocketProbe for UnixSocketProbe {
    fn exists(&self, socket_path: &str) -> bool {
        std::path::Path::new(socket_path).exists()
    }

    fn is_listening(&self, socket_path: &str) -> Result<bool, AdapterEventsError> {
        match std::os::unix::net::UnixStream::connect(socket_path) {
            Ok(_) => Ok(true),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                Ok(false)
            }
            Err(err) => Err(AdapterEventsError::Io(err)),
        }
    }

    fn remove_file(&self, socket_path: &str) -> Result<(), AdapterEventsError> {
        match std::fs::remove_file(socket_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(AdapterEventsError::Io(err)),
        }
    }
}

/// High-level facade aggregating [`AdapterCore`] (Crate 1) with event subscriptions,
/// layout watchers, connection framing, and lifecycle teardown (`startHerdrCoreAdapter`).
pub struct HerdrCoreAdapterFacade {
    socket_path: String,
    core: AdapterCore,
    subscriptions: IndexMap<u64, EventSubscription>,
    next_sub_id: u64,
    stopped: bool,
}

impl HerdrCoreAdapterFacade {
    /// Creates a new facade without probing the filesystem (prefer [`start_herdr_core_adapter`]
    /// when binding a real socket path).
    #[must_use]
    pub fn new(socket_path: impl Into<String>, options: AdapterOptions) -> Self {
        Self {
            socket_path: socket_path.into(),
            core: AdapterCore::new(options),
            subscriptions: IndexMap::new(),
            next_sub_id: 1,
            stopped: false,
        }
    }

    /// Returns a reference to the underlying [`AdapterCore`].
    #[must_use]
    pub const fn core(&self) -> &AdapterCore {
        &self.core
    }

    /// Returns a mutable reference to the underlying [`AdapterCore`].
    pub fn core_mut(&mut self) -> &mut AdapterCore {
        &mut self.core
    }

    /// Returns whether the adapter has been stopped.
    #[must_use]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Returns the number of currently active `events.subscribe` sessions.
    #[must_use]
    pub fn active_subscription_count(&self) -> usize {
        self.subscriptions.len()
    }

    /// Returns the number of active subscriptions watching structural/layout changes.
    #[must_use]
    pub fn layout_watcher_count(&self) -> usize {
        self.subscriptions
            .values()
            .filter(|sub| sub.watches_layout())
            .count()
    }

    /// Handles an incoming byte chunk from a client socket connection.
    ///
    /// - Parses the single request line per connection via [`parse_request`].
    /// - Rejects malformed frames with `bad_frame` and ends the connection.
    /// - Routes `events.subscribe` to [`EventSubscription::start`], returning `Some(sub_id)` when
    ///   an active `hc` stream subscription is registered.
    /// - Routes all other methods to [`AdapterCore::answer`] and writes the JSON reply with
    ///   `end = true`.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_connection_data<H, F>(
        &mut self,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        chunk: &[u8],
        hc: &H,
        deps: &AdapterDeps<'_>,
        observe_seen: Option<&mut F>,
        initial_hc_chunks: &[&[u8]],
    ) -> Result<Option<u64>, AdapterEventsError>
    where
        H: AdapterRuntimeClient + ?Sized,
        F: FnMut(&str, u64, &IndexMap<String, String>),
    {
        match conn.feed_chunk(chunk) {
            ConnectionReadOutcome::None => Ok(None),
            ConnectionReadOutcome::Oversize { .. } => {
                conn.end_when_drained(sink)?;
                Ok(None)
            }
            ConnectionReadOutcome::RequestLine(line) => {
                let Some(request) = parse_request(&line) else {
                    let err = format!(
                        "{}\n",
                        json!({
                            "id": "",
                            "error": {
                                "code": "bad_frame",
                                "message": "not a herdr request",
                            }
                        })
                    );
                    conn.send(sink, &err, true)?;
                    return Ok(None);
                };

                if request.method == "events.subscribe" {
                    let host = core_host(
                        self.core.options().other_machine,
                        &self.core.options().platform,
                    );
                    let mut places = self.core.places().clone();
                    let mut tracker = self.core.tracker().clone();
                    let started = EventSubscription::start(
                        hc,
                        conn,
                        sink,
                        &request,
                        host,
                        &mut places,
                        &mut tracker,
                        observe_seen,
                        deps.acp,
                        initial_hc_chunks,
                    );
                    *self.core.places_mut() = places;
                    *self.core.tracker_mut() = tracker;
                    let sub_opt = started?;
                    if let Some(sub) = sub_opt {
                        let sub_id = self.next_sub_id;
                        self.next_sub_id = self.next_sub_id.saturating_add(1);
                        conn.set_subscription_id(Some(sub_id));
                        self.subscriptions.insert(sub_id, sub);
                        return Ok(Some(sub_id));
                    }
                    return Ok(None);
                }

                let reply = self.core.answer(hc, deps, &request);
                let frame = encode_reply_frame(&request.id, &reply)?;
                conn.send(sink, &frame, true)?;
                Ok(None)
            }
        }
    }

    /// Feeds raw bytes from `hc`'s event stream into an active subscription `sub_id`.
    ///
    /// Automatically removes `sub_id` from the active registry if the subscription ends (e.g.
    /// `missed`, invalid JSON, or oversize line).
    #[allow(clippy::too_many_arguments)]
    pub fn feed_hc_event_chunk<H, F>(
        &mut self,
        sub_id: u64,
        chunk: &[u8],
        hc: &H,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
        observe_seen: Option<&mut F>,
        acp: Option<&dyn AcpRegistry>,
    ) -> Result<(), AdapterEventsError>
    where
        H: AdapterRuntimeClient + ?Sized,
        F: FnMut(&str, u64, &IndexMap<String, String>),
    {
        let Some(mut sub) = self.subscriptions.shift_remove(&sub_id) else {
            return Ok(());
        };
        let mut places = self.core.places().clone();
        let mut tracker = self.core.tracker().clone();
        let result = sub.feed_chunk(
            chunk,
            hc,
            conn,
            sink,
            &mut places,
            &mut tracker,
            observe_seen,
            acp,
        );
        *self.core.places_mut() = places;
        *self.core.tracker_mut() = tracker;
        if sub.is_ended() {
            conn.set_subscription_id(None);
        } else {
            self.subscriptions.insert(sub_id, sub);
        }
        result
    }

    /// Signals that `hc`'s event stream closed for subscription `sub_id`.
    pub fn close_hc_event_stream<H>(
        &mut self,
        sub_id: u64,
        hc: &H,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
    ) -> Result<(), AdapterEventsError>
    where
        H: HcEventStreamClient + ?Sized,
    {
        let Some(mut sub) = self.subscriptions.shift_remove(&sub_id) else {
            return Ok(());
        };
        let mut places = self.core.places().clone();
        let result = sub.on_hc_stream_close(hc, conn, sink, &mut places);
        *self.core.places_mut() = places;
        conn.set_subscription_id(None);
        result
    }

    /// Handles a client socket disconnect or error, cleaning up any attached subscription so no
    /// `hc` channels, layout watchers, or `PanePlaces` hearing counts leak.
    pub fn disconnect_connection<H>(
        &mut self,
        conn: &mut ConnectionState,
        hc: &H,
    ) -> Result<(), AdapterEventsError>
    where
        H: HcEventStreamClient + ?Sized,
    {
        let Some(sub_id) = conn.on_close() else {
            return Ok(());
        };
        let Some(mut sub) = self.subscriptions.shift_remove(&sub_id) else {
            return Ok(());
        };
        let mut places = self.core.places().clone();
        let result = sub.cleanup(&mut places, hc);
        *self.core.places_mut() = places;
        result
    }

    /// Notifies a specific subscription that the layout changed outside `hc`'s event stream
    /// (e.g. a late git checkout answer).
    pub fn notify_layout_changed(
        &mut self,
        sub_id: u64,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
    ) -> Result<(), AdapterEventsError> {
        let Some(sub) = self.subscriptions.get_mut(&sub_id) else {
            return Ok(());
        };
        sub.notify_layout_changed(conn, sink)
    }

    /// Forwards an ACP child status update to a specific subscription.
    pub fn notify_acp_status(
        &mut self,
        sub_id: u64,
        child: &AcpChildInfo,
        conn: &mut ConnectionState,
        sink: &mut dyn SocketSink,
    ) -> Result<(), AdapterEventsError> {
        let Some(sub) = self.subscriptions.get_mut(&sub_id) else {
            return Ok(());
        };
        sub.notify_acp_status(child, conn, sink)
    }

    /// Stops the adapter, closing all active `hc` event subscriptions, removing the socket file,
    /// and stopping the OpenCode [`ovis_herdr_adapter_core::SessionLabeler`].
    pub fn stop_with_cleanup<H, P>(
        &mut self,
        options: StopOptions,
        hc: &H,
        probe: &P,
    ) -> Result<(), AdapterEventsError>
    where
        H: HcEventStreamClient + ?Sized,
        P: SocketProbe + ?Sized,
    {
        self.stopped = true;
        let mut first_err: Option<AdapterEventsError> = None;
        let subs: Vec<EventSubscription> = self.subscriptions.drain(..).map(|(_, s)| s).collect();
        let mut places = self.core.places().clone();
        for mut sub in subs {
            if let Err(err) = sub.cleanup(&mut places, hc) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        *self.core.places_mut() = places;
        self.core.tracker_mut().labeler_mut().stop(options.drain);
        if let Err(err) = probe.remove_file(&self.socket_path) {
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl HerdrCoreAdapter for HerdrCoreAdapterFacade {
    fn socket_path(&self) -> &str {
        &self.socket_path
    }

    fn stop(&mut self, options: StopOptions) {
        self.stopped = true;
        self.core.tracker_mut().labeler_mut().stop(options.drain);
    }
}

/// Starts a [`HerdrCoreAdapterFacade`] at `socket_path` (`startHerdrCoreAdapter` in `adapter.ts`).
///
/// Probes any existing socket file at `socket_path`: if another Ovis adapter is still listening,
/// returns [`AdapterEventsError::SocketAlreadyListening`]; if stale, removes it first.
pub fn start_herdr_core_adapter<P: SocketProbe + ?Sized>(
    socket_path: impl Into<String>,
    options: AdapterOptions,
    probe: &P,
) -> Result<HerdrCoreAdapterFacade, AdapterEventsError> {
    let path = socket_path.into();
    if probe.exists(&path) {
        if probe.is_listening(&path)? {
            return Err(AdapterEventsError::SocketAlreadyListening { socket_path: path });
        }
        probe.remove_file(&path)?;
    }
    Ok(HerdrCoreAdapterFacade::new(path, options))
}

fn encode_reply_frame(request_id: &str, reply: &Reply) -> Result<String, AdapterEventsError> {
    let value = match reply {
        Reply::Result { result } => json!({ "id": request_id, "result": result }),
        Reply::Error { error } => json!({ "id": request_id, "error": error }),
    };
    let mut text = serde_json::to_string(&value)?;
    text.push('\n');
    Ok(text)
}
