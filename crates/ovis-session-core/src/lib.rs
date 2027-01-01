#![forbid(unsafe_code)]
#![deny(clippy::await_holding_lock)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod adapters;
pub mod browser_control;
mod draft_text_guard;
pub mod fap_events;
pub mod grok_queue;
pub mod http_routes;
pub mod prompt_watch;
pub mod protocol;
pub mod seen;
pub mod session_core;
pub mod traits;

pub use browser_control::{BrowserControl, BrowserInput, MAX_INSERT_BYTES, parse_browser_input};
pub use fap_events::FapEvents;
pub use grok_queue::{
    GROK_QUEUED_MESSAGE, GROK_SEND_NOW_UNCONFIRMED_MESSAGE, GROK_SEND_UNCONFIRMED_MESSAGE,
    GrokBeforeSend, GrokEcho, GrokObservedScreen, GrokQueue, grok_echo, grok_queue,
    grok_queued_behind_message, send_grok_queued_now, shows_message,
};
pub use http_routes::{HttpRequest, normalize_pane_input_text};
pub use prompt_watch::{
    FAILED_READS_END, PROMPT_WATCHES, PromptMonitor, PromptReader, PromptWatchSink,
    READ_INTERVAL_MS, READS_AT_ONCE,
};
pub use protocol::{is_write_domain_frame, send_json};
pub use seen::{
    MAX_SEEN, MAX_SEEN_BYTES, SeenError, SeenFinish, SeenPresentation, SeenStore, merge_seen,
    seen_finish_body, seen_finish_key, seen_presentation_of,
};
pub use session_core::{HubActionSink, SessionCore, SessionCoreDeps};
pub use traits::{
    AcpChildView, AcpChildrenSnapshot, AcpHost, BoxFuture, BrowserHost, BrowserInputOutcome,
    BrowserTakeOutcome, ClientId, ClientMeta, ClientSink, ConversationHost, EXCLUDED_ENGINES,
    FapCursor, FapEventsHost, HerdrEventStream, HerdrTransport, HttpReply, NullProcessProbe,
    OutboundFrame, ProcessProbe, PtyAttachOpts, PtyInbound, PtyStreamHandle, RETAINED_ENGINES,
    RealSessionFs, STRICT_HERDR_METHODS, SendOutcome, SessionClock, SessionCoreConfig, SessionFs,
    SystemClock, is_retained_engine, is_strict_herdr_method, unsupported_herdr_method_error,
};
