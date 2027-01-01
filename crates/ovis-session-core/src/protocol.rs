//! Narrow domain protocol helpers for `ovis-session-core`.
//!
//! Connection handshakes (`hello`), keepalive (`ping`/`pong`), `features`/`snapshot` broadcast,
//! `role`/`role-ack`, `watch`/`unwatch`, `machine-events`, `presence`, PTY `attach`/`detach`/
//! `resize`/`release-size`/`pty-ack`/`conversation-watch`, and `1008`/`4008` backpressure closes
//! belong to the outer WebSocket server and are intentionally excluded from this crate.

use serde_json::{Value, json};

use crate::traits::{ClientSink, OutboundFrame};

/// Sends a JSON protocol frame to a client sink without imposing transport-layer close policies.
pub fn send_json(sink: &dyn ClientSink, frame: &Value) {
    let _ = sink.try_send(OutboundFrame::Text(frame.to_string()));
}

/// Builds a canonical read-only rejection error frame for a blocked write domain frame.
#[must_use]
pub fn read_only_domain_error(frame_type: &str, pane_id: Option<&str>) -> Value {
    let mut obj = json!({
        "type": "error",
        "code": "read_only",
        "message": format!("this connection is read-only or in observe mode and cannot send `{frame_type}`"),
    });
    if let Some(pid) = pane_id
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("pane_id".to_owned(), json!(pid));
    }
    obj
}

/// Returns `true` if a domain request frame type mutates pane, browser, or prompt state
/// and must be rejected with `read_only` for read-only / observe clients.
#[must_use]
pub fn is_write_domain_frame(frame_type: &str) -> bool {
    matches!(
        frame_type,
        "submit"
            | "pending-action"
            | "input"
            | "keys"
            | "secret"
            | "insert"
            | "notice-answer"
            | "browser-take"
            | "browser-release"
            | "browser-open"
            | "browser-close"
            | "browser-input"
            | "browser-control"
    )
}
