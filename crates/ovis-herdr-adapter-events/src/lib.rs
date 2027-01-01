#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! `ovis-herdr-adapter-events`: 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/core-model.ts`,
//! `server/herdr-core/event-stream.ts`, and `server/herdr-core/adapter.ts` Part 2 (event stream
//! consumption, `subscribe`, layout watchers, `ConnectionState` backpressure/cleanup, reconnect
//! lifecycle, and the [`HerdrCoreAdapterFacade`] / [`start_herdr_core_adapter`] facade).
//!
//! Pruned to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`,
//! `pi`, `zcode`).

pub mod connection;
pub mod core_model;
pub mod error;
pub mod event_stream;
pub mod facade;
pub mod subscribe;

// Re-export key public types and constants from `ovis-herdr-adapter-core` for Crate 3.
pub use ovis_herdr_adapter_core::{
    catalog_agent_name, current_node_platform, herdr_code, is_place_keeping_event,
    is_structure_event, is_turn_event, parse_request, seen_turn_of, AcpChildInfo, AcpRegistry,
    AdapterCore, AdapterCoreError, AdapterCoreInfo, AdapterDeps, AdapterError, AdapterHcClient,
    AdapterHelloInfo, AdapterOptions, Clock, DefaultIdGenerator, FsProbe, HcError, HcEvent,
    HcReplyError, HerdrCoreAdapter, IdGenerator, LabelHcClient, LayoutHcBridge, LifecycleKind,
    MachineExecResult, NoopCommandRunner, NoopOpenCodeHooks, NoopProcessProbe, OpenCodeHooks,
    OpenCodeSessionTracker, PanePlaces, ProcessProbe, Reply, ReplyError, Request, SeenHcClient,
    SeenMarker, SeenObserver, SessionLabeler, StartShell, StopOptions, StubFsProbe,
    TerminalReadResult, VirtualClock, WatchedPaint, DRAFT_HOLD_MS, LIFECYCLE, MOVE_LABEL,
    NOT_STRUCTURE, OPENCODE_SESSIONS_LABEL, SEEN_LABEL, STATUS_EVENT, SUPPORTED_ENGINES,
};
pub use ovis_herdr_client::LINE_BYTES;
pub use ovis_herdr_layout::types::{CoreHost, CoreStatusTime};

pub use connection::{BufferSink, ConnectionReadOutcome, ConnectionState, SocketSink};
pub use core_model::{
    labels_of, status_of, CoreChange, CoreModel, CoreModelCallbacks, NoopCoreModelCallbacks,
    HOLDER_LOST,
};
pub use error::AdapterEventsError;
pub use event_stream::{
    open_event_stream, EventStream, EventStreamOpenResult, EventStreamSignal, HcEventStreamClient,
    MissedSnapshot, EVENT_LINE_BYTES,
};
#[cfg(unix)]
pub use facade::UnixSocketProbe;
pub use facade::{
    start_herdr_core_adapter, AdapterRuntimeClient, HerdrCoreAdapterFacade, SocketProbe,
    StubSocketProbe,
};
pub use subscribe::{EventSubscription, SubscriptionFilter};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub mod _readme_doctest {}
