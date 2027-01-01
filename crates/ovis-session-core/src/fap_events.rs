//! Faithful port of `server/core/fap-events.ts` (`fap-events` WS frame validation & per-client stream).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::traits::{ClientId, ClientSink, FapCursor, FapEventsHost, OutboundFrame};

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
const MIN_SAFE_INTEGER: i64 = -9_007_199_254_740_991;

/// Per-connection cancellable FAP event subscription manager (`server/core/fap-events.ts:9`).
pub struct FapEvents {
    host: Option<Arc<dyn FapEventsHost>>,
    streams: Arc<Mutex<HashMap<ClientId, JoinHandle<()>>>>,
}

impl FapEvents {
    #[must_use]
    pub fn new(host: Option<Arc<dyn FapEventsHost>>) -> Self {
        Self {
            host,
            streams: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Validates and processes a `fap-events` WS frame.
    pub async fn handle_frame(
        &self,
        client_id: ClientId,
        device_id: Option<&str>,
        sink: Arc<dyn ClientSink>,
        message: &Value,
    ) {
        let Some(enabled) = message.get("enabled").and_then(Value::as_bool) else {
            Self::send_invalid(sink.as_ref());
            return;
        };

        let after = match message.get("after") {
            None | Some(Value::Null) => None,
            Some(val) => {
                let Some(obj) = val.as_object() else {
                    Self::send_invalid(sink.as_ref());
                    return;
                };
                let Some(epoch) = obj.get("epoch").and_then(Value::as_str) else {
                    Self::send_invalid(sink.as_ref());
                    return;
                };
                let Some(seq) = obj.get("seq").and_then(Value::as_i64) else {
                    Self::send_invalid(sink.as_ref());
                    return;
                };
                if !(MIN_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&seq) {
                    Self::send_invalid(sink.as_ref());
                    return;
                }
                Some(FapCursor {
                    epoch: epoch.to_owned(),
                    seq,
                })
            }
        };

        self.drop_client(client_id);
        if !enabled {
            return;
        }

        let Some(host) = &self.host else {
            let err = json!({
                "type": "error",
                "code": "fap_events_unavailable",
                "message": "FAP event stream is not enabled on this server",
            });
            let _ = sink.try_send(OutboundFrame::Text(err.to_string()));
            return;
        };

        let dev = device_id.unwrap_or("window");
        let Ok(mut rx) = host.subscribe(dev, after).await else {
            return;
        };

        let streams = Arc::clone(&self.streams);
        let handle = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                let frame = json!({
                    "type": "fap",
                    "line": line,
                });
                let _ = sink.try_send(OutboundFrame::Text(frame.to_string()));
            }
            let mut guard = streams.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&client_id);
        });

        let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.insert(client_id, handle) {
            prev.abort();
        }
    }

    /// Cancels any active FAP stream for `client_id` (`fapEvents.drop(client)`).
    pub fn drop_client(&self, client_id: ClientId) {
        let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = guard.remove(&client_id) {
            handle.abort();
        }
    }

    /// Cancels all active FAP streams.
    pub fn stop(&self) {
        let mut guard = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        for (_, handle) in guard.drain() {
            handle.abort();
        }
    }

    fn send_invalid(sink: &dyn ClientSink) {
        let err = json!({
            "type": "error",
            "code": "invalid_fap_events",
            "message": "enabled must be a boolean, and after {epoch: string, seq: integer}",
        });
        let _ = sink.try_send(OutboundFrame::Text(err.to_string()));
    }
}
