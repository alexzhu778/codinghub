use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// Coalescing window for live conversation-delta WebSocket frames (~25 Hz).
pub const CONVERSATION_DELTA_COALESCE_MS: i64 = 40;

/// Flush immediately if a single pending delta buffer reaches this UTF-8 byte ceiling.
pub const CONVERSATION_DELTA_MAX_BYTES: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeltaKind {
    Text,
    Thinking,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationDeltaMessage {
    #[serde(rename = "type")]
    pub frame_type: String,
    pub pane_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<DeltaKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset: Option<bool>,
    #[serde(rename = "final", skip_serializing_if = "Option::is_none")]
    pub is_final: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resync: Option<bool>,
}

impl ConversationDeltaMessage {
    pub fn delta(pane_id: String, kind: DeltaKind, delta: String, item_id: Option<String>) -> Self {
        Self {
            frame_type: "conversation-delta".to_owned(),
            pane_id,
            kind: Some(kind),
            delta: Some(delta),
            item_id,
            reset: None,
            is_final: None,
            resync: None,
        }
    }

    pub fn reset(pane_id: String, kind: Option<DeltaKind>, is_final: bool) -> Self {
        Self {
            frame_type: "conversation-delta".to_owned(),
            pane_id,
            kind,
            delta: None,
            item_id: None,
            reset: Some(true),
            is_final: if is_final { Some(true) } else { None },
            resync: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationDeltaEvent {
    Delta {
        kind: DeltaKind,
        delta: String,
        item_id: Option<String>,
    },
    Reset {
        kind: Option<DeltaKind>,
        is_final: bool,
    },
}

struct PendingDelta {
    kind: DeltaKind,
    item_id: Option<String>,
    delta: String,
    bytes: usize,
    flush_at: i64,
    timer_seq: u64,
}

/// Coalesces high-frequency agent streaming tokens into WebSocket frames while preserving
/// strict ordering across kind/item boundaries and turn lifecycle resets.
///
/// Time is supplied externally via `now_ms` and `tick(now_ms)` (no system clock or timers).
pub struct ConversationDeltaCoalescer<F> {
    emit: F,
    delay_ms: i64,
    max_bytes: usize,
    pending: IndexMap<String, PendingDelta>,
    stopped: bool,
    next_timer_seq: u64,
}

impl<F> ConversationDeltaCoalescer<F>
where
    F: FnMut(ConversationDeltaMessage),
{
    pub fn new(emit: F) -> Self {
        Self::with_options(
            emit,
            CONVERSATION_DELTA_COALESCE_MS,
            CONVERSATION_DELTA_MAX_BYTES,
        )
    }

    pub fn with_options(emit: F, delay_ms: i64, max_bytes: usize) -> Self {
        Self {
            emit,
            delay_ms,
            max_bytes,
            pending: IndexMap::new(),
            stopped: false,
            next_timer_seq: 0,
        }
    }

    pub fn push(&mut self, pane_id: &str, event: ConversationDeltaEvent, now_ms: i64) {
        if self.stopped || pane_id.is_empty() {
            return;
        }
        match event {
            ConversationDeltaEvent::Reset { kind, is_final } => {
                let matches_existing = self
                    .pending
                    .get(pane_id)
                    .is_some_and(|existing| kind.is_none() || Some(existing.kind) == kind);
                if matches_existing {
                    if is_final {
                        self.flush_pane(pane_id);
                    } else {
                        self.drop_pane(pane_id);
                    }
                }
                (self.emit)(ConversationDeltaMessage::reset(
                    pane_id.to_owned(),
                    kind,
                    is_final,
                ));
            }
            ConversationDeltaEvent::Delta {
                kind,
                delta,
                item_id,
            } => {
                if delta.is_empty() {
                    return;
                }
                let boundary_changed = self
                    .pending
                    .get(pane_id)
                    .is_some_and(|existing| existing.kind != kind || existing.item_id != item_id);
                if boundary_changed {
                    self.flush_pane(pane_id);
                }

                let added_bytes = delta.len();
                if let Some(current) = self.pending.get_mut(pane_id) {
                    current.delta.push_str(&delta);
                    current.bytes = current.bytes.saturating_add(added_bytes);
                    if current.bytes >= self.max_bytes {
                        self.flush_pane(pane_id);
                    }
                    return;
                }

                let seq = self.next_timer_seq;
                self.next_timer_seq = self.next_timer_seq.wrapping_add(1);
                self.pending.insert(
                    pane_id.to_owned(),
                    PendingDelta {
                        kind,
                        item_id,
                        delta,
                        bytes: added_bytes,
                        flush_at: now_ms.saturating_add(self.delay_ms),
                        timer_seq: seq,
                    },
                );
                if added_bytes >= self.max_bytes || self.delay_ms <= 0 {
                    self.flush_pane(pane_id);
                }
            }
        }
    }

    /// Fires any pending coalesce timers whose deadline `<= now_ms` in chronological/FIFO order.
    pub fn tick(&mut self, now_ms: i64) {
        if self.stopped {
            return;
        }
        let mut due: Vec<(i64, u64, String)> = self
            .pending
            .iter()
            .filter_map(|(pane_id, entry)| {
                if entry.flush_at <= now_ms {
                    Some((entry.flush_at, entry.timer_seq, pane_id.clone()))
                } else {
                    None
                }
            })
            .collect();
        due.sort_by_key(|(flush_at, seq, _)| (*flush_at, *seq));
        for (_, _, pane_id) in due {
            self.flush_pane(&pane_id);
        }
    }

    pub fn stop(&mut self) {
        self.stopped = true;
        self.pending.clear();
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn next_flush_at(&self) -> Option<i64> {
        self.pending.values().map(|e| e.flush_at).min()
    }

    fn drop_pane(&mut self, pane_id: &str) {
        self.pending.shift_remove(pane_id);
    }

    fn flush_pane(&mut self, pane_id: &str) {
        let Some(entry) = self.pending.shift_remove(pane_id) else {
            return;
        };
        if entry.delta.is_empty() {
            return;
        }
        (self.emit)(ConversationDeltaMessage::delta(
            pane_id.to_owned(),
            entry.kind,
            entry.delta,
            entry.item_id,
        ));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ListenerId(u64);

type BoxedListener = Box<dyn FnMut(&ConversationDeltaMessage)>;

/// Non-global pub/sub wrapper mirroring `publishConversationDelta` / `onConversationDelta` /
/// `resetConversationDeltasForTest` without global mutable state.
pub struct ConversationDeltaHub {
    next_listener_id: u64,
    listeners: IndexMap<ListenerId, BoxedListener>,
    delay_ms: i64,
    max_bytes: usize,
    pending: IndexMap<String, PendingDelta>,
    stopped: bool,
    next_timer_seq: u64,
}

impl Default for ConversationDeltaHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ConversationDeltaHub {
    pub fn new() -> Self {
        Self::with_options(CONVERSATION_DELTA_COALESCE_MS, CONVERSATION_DELTA_MAX_BYTES)
    }

    pub fn with_options(delay_ms: i64, max_bytes: usize) -> Self {
        Self {
            next_listener_id: 0,
            listeners: IndexMap::new(),
            delay_ms,
            max_bytes,
            pending: IndexMap::new(),
            stopped: false,
            next_timer_seq: 0,
        }
    }

    pub fn on_conversation_delta(
        &mut self,
        listener: impl FnMut(&ConversationDeltaMessage) + 'static,
    ) -> ListenerId {
        let id = ListenerId(self.next_listener_id);
        self.next_listener_id = self.next_listener_id.wrapping_add(1);
        self.listeners.insert(id, Box::new(listener));
        id
    }

    pub fn off(&mut self, id: ListenerId) -> bool {
        self.listeners.shift_remove(&id).is_some()
    }

    pub fn listener_count(&self) -> usize {
        self.listeners.len()
    }

    pub fn publish_conversation_delta(
        &mut self,
        pane_id: &str,
        event: ConversationDeltaEvent,
        now_ms: i64,
    ) {
        if self.listeners.is_empty() || self.stopped || pane_id.is_empty() {
            return;
        }
        let mut emitted = Vec::new();
        match event {
            ConversationDeltaEvent::Reset { kind, is_final } => {
                let matches_existing = self
                    .pending
                    .get(pane_id)
                    .is_some_and(|existing| kind.is_none() || Some(existing.kind) == kind);
                if matches_existing {
                    if is_final {
                        if let Some(frame) = self.take_flush(pane_id) {
                            emitted.push(frame);
                        }
                    } else {
                        self.pending.shift_remove(pane_id);
                    }
                }
                emitted.push(ConversationDeltaMessage::reset(
                    pane_id.to_owned(),
                    kind,
                    is_final,
                ));
            }
            ConversationDeltaEvent::Delta {
                kind,
                delta,
                item_id,
            } => {
                if delta.is_empty() {
                    return;
                }
                let boundary_changed = self
                    .pending
                    .get(pane_id)
                    .is_some_and(|existing| existing.kind != kind || existing.item_id != item_id);
                if boundary_changed {
                    if let Some(frame) = self.take_flush(pane_id) {
                        emitted.push(frame);
                    }
                }

                let added_bytes = delta.len();
                if let Some(current) = self.pending.get_mut(pane_id) {
                    current.delta.push_str(&delta);
                    current.bytes = current.bytes.saturating_add(added_bytes);
                    if current.bytes >= self.max_bytes {
                        if let Some(frame) = self.take_flush(pane_id) {
                            emitted.push(frame);
                        }
                    }
                } else {
                    let seq = self.next_timer_seq;
                    self.next_timer_seq = self.next_timer_seq.wrapping_add(1);
                    self.pending.insert(
                        pane_id.to_owned(),
                        PendingDelta {
                            kind,
                            item_id,
                            delta,
                            bytes: added_bytes,
                            flush_at: now_ms.saturating_add(self.delay_ms),
                            timer_seq: seq,
                        },
                    );
                    if added_bytes >= self.max_bytes || self.delay_ms <= 0 {
                        if let Some(frame) = self.take_flush(pane_id) {
                            emitted.push(frame);
                        }
                    }
                }
            }
        }
        self.broadcast(&emitted);
    }

    pub fn tick(&mut self, now_ms: i64) {
        if self.stopped {
            return;
        }
        let mut due: Vec<(i64, u64, String)> = self
            .pending
            .iter()
            .filter_map(|(pane_id, entry)| {
                if entry.flush_at <= now_ms {
                    Some((entry.flush_at, entry.timer_seq, pane_id.clone()))
                } else {
                    None
                }
            })
            .collect();
        due.sort_by_key(|(flush_at, seq, _)| (*flush_at, *seq));
        let mut emitted = Vec::new();
        for (_, _, pane_id) in due {
            if let Some(frame) = self.take_flush(&pane_id) {
                emitted.push(frame);
            }
        }
        self.broadcast(&emitted);
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.listeners.clear();
        self.stopped = false;
    }

    fn take_flush(&mut self, pane_id: &str) -> Option<ConversationDeltaMessage> {
        let entry = self.pending.shift_remove(pane_id)?;
        if entry.delta.is_empty() {
            return None;
        }
        Some(ConversationDeltaMessage::delta(
            pane_id.to_owned(),
            entry.kind,
            entry.delta,
            entry.item_id,
        ))
    }

    fn broadcast(&mut self, frames: &[ConversationDeltaMessage]) {
        for frame in frames {
            for listener in self.listeners.values_mut() {
                listener(frame);
            }
        }
    }
}
