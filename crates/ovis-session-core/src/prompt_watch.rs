//! Faithful port of `server/prompt-monitor.ts` + `server/core/prompt-watch.ts`.
//!
//! - 500ms polling interval (`READ_INTERVAL_MS`), max 32 watches per connection (`PROMPT_WATCHES`),
//!   max 4 concurrent pane reads (`READS_AT_ONCE`), 10 consecutive read failures end the watch
//!   (`FAILED_READS_END`), salted SHA-256 `base64url` first-22-char signature, immediate `wake()`
//!   without concurrent double-reads on the same pane.
//! - Lock discipline: `std::sync::Mutex` is NEVER held across `.await`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use js_blank::js_trim;
use ovis_pane_state::types::{HerdrPane, SessionSnapshot};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::traits::{BoxFuture, ClientId, ClientSink, OutboundFrame};

/// Default polling interval in milliseconds (`server/prompt-monitor.ts:4`).
pub const READ_INTERVAL_MS: u64 = 500;
/// Consecutive pane read failures before ending a watch (`server/prompt-monitor.ts:5`).
pub const FAILED_READS_END: usize = 10;
/// Maximum concurrent pane prompt reads per tick (`server/prompt-monitor.ts:6`).
pub const READS_AT_ONCE: usize = 4;
/// Maximum prompt watches per WebSocket connection (`server/core/prompt-watch.ts:8`).
pub const PROMPT_WATCHES: usize = 32;

/// Async prompt reader abstraction (`PromptReader` in `server/prompt-monitor.ts:8`).
pub trait PromptReader: Send + Sync {
    fn snapshot(&self) -> BoxFuture<'_, anyhow::Result<SessionSnapshot>>;
    fn read<'a>(
        &'a self,
        pane: &'a HerdrPane,
        panes: &'a [HerdrPane],
    ) -> BoxFuture<'a, anyhow::Result<Option<Option<String>>>>;
}

/// Callback target for `PromptMonitor` change/end notifications.
pub trait PromptWatchSink: Send + Sync {
    fn on_prompt_changed(&self, pane_id: &str, signature: &str);
    fn on_prompt_ended(&self, pane_id: &str);
}

#[derive(Debug, Clone)]
struct WatchedPrompt {
    generation: u64,
    shown: Option<String>,
    signature: Option<String>,
    failures: usize,
    wakes: u64,
}

struct MonitorState {
    next_gen: u64,
    panes: HashMap<String, WatchedPrompt>,
    woken: HashSet<String>,
    in_flight_panes: HashSet<String>,
    stopped: bool,
}

/// Polling + wakeable prompt monitor (`server/prompt-monitor.ts:23`).
pub struct PromptMonitor {
    salt: String,
    reader: Arc<dyn PromptReader>,
    sink: Arc<dyn PromptWatchSink>,
    state: Mutex<MonitorState>,
    read_sem: Arc<Semaphore>,
}

impl PromptMonitor {
    /// Creates a new [`PromptMonitor`] with a random UUID salt.
    #[must_use]
    pub fn new(reader: Arc<dyn PromptReader>, sink: Arc<dyn PromptWatchSink>) -> Self {
        Self::with_salt(uuid::Uuid::new_v4().to_string(), reader, sink)
    }

    /// Creates a [`PromptMonitor`] with an explicit salt (useful for deterministic tests).
    #[must_use]
    pub fn with_salt(
        salt: String,
        reader: Arc<dyn PromptReader>,
        sink: Arc<dyn PromptWatchSink>,
    ) -> Self {
        Self {
            salt,
            reader,
            sink,
            state: Mutex::new(MonitorState {
                next_gen: 1,
                panes: HashMap::new(),
                woken: HashSet::new(),
                in_flight_panes: HashSet::new(),
                stopped: false,
            }),
            read_sem: Arc::new(Semaphore::new(READS_AT_ONCE)),
        }
    }

    /// Computes the salted SHA-256 `base64url` 22-character signature (`server/prompt-monitor.ts:143`).
    #[must_use]
    pub fn compute_signature(&self, pane_id: &str, shown: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.salt.as_bytes());
        hasher.update([0u8]);
        hasher.update(pane_id.as_bytes());
        hasher.update([0u8]);
        hasher.update(shown.as_bytes());
        let digest = hasher.finalize();
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        encoded.chars().take(22).collect()
    }

    /// Number of currently watched panes.
    #[must_use]
    pub fn size(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .panes
            .len()
    }

    /// Returns the last published signature for `pane_id`, if already read.
    #[must_use]
    pub fn current(&self, pane_id: &str) -> Option<String> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.panes.get(pane_id)?;
        entry.shown.as_ref()?;
        entry.signature.clone()
    }

    /// Registers `pane_id` for prompt watching (`PromptMonitor::watch`).
    pub fn watch(&self, pane_id: &str) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stopped || guard.panes.contains_key(pane_id) {
            return false;
        }
        let generation = guard.next_gen;
        guard.next_gen = guard.next_gen.saturating_add(1);
        guard.panes.insert(
            pane_id.to_owned(),
            WatchedPrompt {
                generation,
                shown: None,
                signature: None,
                failures: 0,
                wakes: 0,
            },
        );
        true
    }

    /// Removes `pane_id` from prompt watching (`PromptMonitor::unwatch`).
    pub fn unwatch(&self, pane_id: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.panes.remove(pane_id);
        guard.woken.remove(pane_id);
    }

    /// Marks `pane_id` as woken so an immediate read runs without waiting for the next 500ms tick.
    pub fn mark_wake(&self, pane_id: &str) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.panes.get_mut(pane_id) else {
            return false;
        };
        entry.wakes = entry.wakes.saturating_add(1);
        guard.woken.insert(pane_id.to_owned());
        true
    }

    /// Stops the monitor and clears all watched panes.
    pub fn stop(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.stopped = true;
        guard.panes.clear();
        guard.woken.clear();
        guard.in_flight_panes.clear();
    }

    /// Runs one tick across all watched panes (or only `only` when woken), bounded by [`READS_AT_ONCE`].
    pub async fn tick(self: &Arc<Self>, only: Option<HashSet<String>>) {
        let targets: Vec<(String, u64, u64)> = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopped {
                return;
            }
            let mut list = Vec::new();
            let keys: Vec<String> = guard
                .panes
                .keys()
                .filter(|k| only.as_ref().is_none_or(|set| set.contains(*k)))
                .cloned()
                .collect();
            for pane_id in keys {
                if guard.in_flight_panes.contains(&pane_id) {
                    continue;
                }
                if let Some((generation, wakes)) = guard
                    .panes
                    .get(&pane_id)
                    .map(|entry| (entry.generation, entry.wakes))
                {
                    guard.in_flight_panes.insert(pane_id.clone());
                    list.push((pane_id, generation, wakes));
                }
            }
            list
        };

        if targets.is_empty() {
            return;
        }

        let snapshot = match self.reader.snapshot().await {
            Ok(s) => Arc::new(s),
            Err(_) => {
                // Snapshot failure skips the tick and ends no watch (`prompt-monitor.ts:20`).
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                for (pane_id, _, _) in &targets {
                    guard.in_flight_panes.remove(pane_id);
                }
                return;
            }
        };

        let counted = only.is_none();
        let mut handles = Vec::with_capacity(targets.len());
        for (pane_id, generation, wakes) in targets {
            let monitor = Arc::clone(self);
            let snap = Arc::clone(&snapshot);
            let sem = Arc::clone(&self.read_sem);
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await;
                monitor
                    .read_one(&pane_id, generation, wakes, &snap, counted)
                    .await;
            }));
        }
        for h in handles {
            let _ = h.await;
        }

        // If any pane was woken while in-flight, immediately drain woken set once.
        let pending_woken: Option<HashSet<String>> = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopped || guard.woken.is_empty() {
                None
            } else {
                Some(std::mem::take(&mut guard.woken))
            }
        };
        if let Some(woken_set) = pending_woken {
            Box::pin(self.tick(Some(woken_set))).await;
        }
    }

    async fn read_one(
        &self,
        pane_id: &str,
        generation: u64,
        wakes: u64,
        snapshot: &SessionSnapshot,
        counted: bool,
    ) {
        let maybe_pane = snapshot.panes.iter().find(|p| p.pane_id == pane_id);
        let Some(pane) = maybe_pane else {
            let ended = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.in_flight_panes.remove(pane_id);
                if guard
                    .panes
                    .get(pane_id)
                    .is_some_and(|e| e.generation == generation)
                {
                    guard.panes.remove(pane_id);
                    guard.woken.remove(pane_id);
                    true
                } else {
                    false
                }
            };
            if ended {
                self.sink.on_prompt_ended(pane_id);
            }
            return;
        };

        let read_result = self.reader.read(pane, &snapshot.panes).await;

        let (publish_sig, ended) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_flight_panes.remove(pane_id);
            match read_result {
                Err(_) => {
                    let mut should_end = false;
                    if counted {
                        if let Some(entry) = guard.panes.get_mut(pane_id)
                            && entry.generation == generation
                        {
                            entry.failures += 1;
                            if entry.failures >= FAILED_READS_END {
                                should_end = true;
                            }
                        }
                        if should_end {
                            guard.panes.remove(pane_id);
                            guard.woken.remove(pane_id);
                        }
                    }
                    (None, should_end)
                }
                Ok(maybe_shown) => {
                    let mut sig_to_emit = None;
                    if let Some(entry) = guard.panes.get_mut(pane_id)
                        && entry.generation == generation
                        && entry.wakes == wakes
                    {
                        entry.failures = 0;
                        if let Some(opt_text) = maybe_shown {
                            let shown = opt_text.unwrap_or_default();
                            if entry.shown.as_deref() != Some(shown.as_str()) {
                                let sig = self.compute_signature(pane_id, &shown);
                                entry.shown = Some(shown);
                                entry.signature = Some(sig.clone());
                                sig_to_emit = Some(sig);
                            }
                        }
                    }
                    (sig_to_emit, false)
                }
            }
        };

        if let Some(sig) = publish_sig {
            self.sink.on_prompt_changed(pane_id, &sig);
        }
        if ended {
            self.sink.on_prompt_ended(pane_id);
        }
    }
}

/// Validates and applies a `prompt-watch` WS frame (`server/core/prompt-watch.ts:35`).
pub async fn handle_prompt_watch_frame(
    client_id: ClientId,
    sink: &dyn ClientSink,
    client_watches: &mut HashSet<String>,
    all_watchers: &HashMap<ClientId, HashSet<String>>,
    monitor: &Arc<PromptMonitor>,
    message: &Value,
) {
    let pane_id = message.get("pane_id").and_then(Value::as_str);
    let enabled = message.get("enabled").and_then(Value::as_bool);
    let (Some(pane_id), Some(enabled)) = (pane_id, enabled) else {
        let err = json!({
            "type": "error",
            "code": "invalid_prompt_watch",
            "message": "pane_id must be a nonempty string and enabled must be a boolean",
        });
        let _ = sink.try_send(OutboundFrame::Text(err.to_string()));
        return;
    };
    if js_trim(pane_id).is_empty() {
        let err = json!({
            "type": "error",
            "code": "invalid_prompt_watch",
            "message": "pane_id must be a nonempty string and enabled must be a boolean",
        });
        let _ = sink.try_send(OutboundFrame::Text(err.to_string()));
        return;
    }

    if !enabled {
        client_watches.remove(pane_id);
        let still_watched = all_watchers
            .iter()
            .any(|(&cid, set)| cid != client_id && set.contains(pane_id));
        if !still_watched {
            monitor.unwatch(pane_id);
        }
        return;
    }

    if !client_watches.contains(pane_id) && client_watches.len() >= PROMPT_WATCHES {
        let err = json!({
            "type": "error",
            "code": "too_many_prompt_watches",
            "message": format!("at most {PROMPT_WATCHES} prompt watches per connection"),
            "pane_id": pane_id,
        });
        let _ = sink.try_send(OutboundFrame::Text(err.to_string()));
        return;
    }

    client_watches.insert(pane_id.to_owned());
    if let Some(current_sig) = monitor.current(pane_id) {
        let frame = json!({
            "type": "prompt-changed",
            "pane_id": pane_id,
            "signature": current_sig,
        });
        let _ = sink.try_send(OutboundFrame::Text(frame.to_string()));
    } else {
        monitor.watch(pane_id);
    }
}
