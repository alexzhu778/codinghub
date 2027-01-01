//! In-process single source of truth for the pane delivery gate (`C1459` / `C1470` / `C1471`).
//!
//! Holds per-pane `phase` (`"" | "preview" | "locked" | "manual_clear"`),
//! `until` (epoch ms), `rotating`, `epoch`, and `last_typed_at` (epoch ms from
//! `gate.reportHumanInput`). Publishes every transition onto a broadcast channel
//! consumed by `gate.events.subscribe`.
//!
//! Cross-process timing & identity contracts:
//! - Canonical pane ID (`C1471` #3): browser reports pane `address` while the
//!   courier may pass roster terminal `name`. `alias_map` normalizes both to the
//!   canonical `address` on every read and write.
//! - Future-clock clamp (`C1471` #8): `report_human_input` clamps `at` to
//!   `<= now_ms()` so clock skew cannot defer delivery forever.
//! - Human typing pad (`C1465` #2 / `C1470` #2): `:7320` throttles typing reports
//!   to at most 1 per 200ms, so [`GateStateStore::saw_typed_input`] always adds
//!   [`HUMAN_TYPING_THROTTLE_PAD_MS`] (200ms) to the requested quiet window.
//! - Lock announce grace (`C1459` §一.4 / `C1470` #3): entering `"locked"`
//!   immediately broadcasts `gate.event` and then sleeps
//!   [`LOCK_ANNOUNCE_GRACE_MS`] (100ms) so the browser receives the lock before
//!   the courier re-checks typing and sends.

use crate::herdr_adapter::NormalizedTerminal;
use crate::now_ms;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::broadcast;

/// Extra lookback added to every quiet-window check to compensate for
/// `:7320`'s 200ms human-typing report throttle (`C1465` #2).
pub const HUMAN_TYPING_THROTTLE_PAD_MS: i64 = 200;

/// Grace period after announcing `"locked"` before the courier re-checks
/// recent human typing (`C1459` §一.4).
pub const LOCK_ANNOUNCE_GRACE_MS: u64 = 100;

/// Broadcast channel buffer for `gate.event` notifications.
const GATE_EVENT_CHANNEL_CAP: usize = 256;

#[derive(Debug, Clone, Default)]
struct PaneEntry {
    phase: String,
    until: Option<i64>,
    rotating: bool,
    epoch: i64,
    last_typed_at: Option<i64>,
}

impl PaneEntry {
    fn is_locked(&self, at_ms: i64) -> bool {
        if self.rotating {
            return true;
        }
        if self.phase != "locked" {
            return false;
        }
        match self.until {
            Some(u) => u > at_ms,
            None => true,
        }
    }

    fn lock_code(&self, at_ms: i64) -> Option<&'static str> {
        if self.phase == "locked" && self.until.is_none_or(|u| u > at_ms) {
            Some("mail_delivering")
        } else if self.rotating {
            Some("rotating")
        } else {
            None
        }
    }

    fn to_wire(&self, at_ms: i64) -> Value {
        let expired = self.phase == "locked" && self.until.is_some_and(|u| u <= at_ms);
        let phase = if expired { "" } else { self.phase.as_str() };
        let until = if expired { None } else { self.until };
        json!({
            "phase": phase,
            "until": until,
            "locked": self.is_locked(at_ms),
            "epoch": self.epoch,
            "lastTypedAt": self.last_typed_at,
            "rotating": self.rotating,
            "lockCode": self.lock_code(at_ms),
        })
    }
}

#[derive(Clone)]
pub struct GateStateStore {
    panes: Arc<Mutex<HashMap<String, PaneEntry>>>,
    /// Maps terminal `name` (and `address`) -> canonical `address` (`C1471` #3).
    aliases: Arc<RwLock<HashMap<String, String>>>,
    events: broadcast::Sender<Value>,
    lock_grace_ms: u64,
}

impl Default for GateStateStore {
    fn default() -> Self {
        Self::new()
    }
}

impl GateStateStore {
    pub fn new() -> Self {
        Self::with_lock_grace_ms(LOCK_ANNOUNCE_GRACE_MS)
    }

    pub fn with_lock_grace_ms(lock_grace_ms: u64) -> Self {
        let (events, _) = broadcast::channel(GATE_EVENT_CHANNEL_CAP);
        Self {
            panes: Arc::new(Mutex::new(HashMap::new())),
            aliases: Arc::new(RwLock::new(HashMap::new())),
            events,
            lock_grace_ms,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    /// Refresh `name -> address` alias mappings from live herdr terminals.
    pub fn update_aliases_from_terminals(&self, terminals: &[NormalizedTerminal]) {
        let mut next: HashMap<String, String> = HashMap::new();
        for t in terminals {
            if let Some(ref addr) = t.address {
                let a = addr.trim();
                if a.is_empty() {
                    continue;
                }
                next.insert(a.to_string(), a.to_string());
                if let Some(ref name) = t.name {
                    let n = name.trim();
                    if !n.is_empty() {
                        next.insert(n.to_string(), a.to_string());
                    }
                }
            }
        }
        if !next.is_empty()
            && let Ok(mut guard) = self.aliases.write()
        {
            for (k, v) in next {
                guard.insert(k, v);
            }
        }
    }

    /// Register a single explicit `alias -> canonical` mapping (for tests/manual).
    pub fn register_alias(&self, alias: &str, canonical: &str) {
        let a = alias.trim();
        let c = canonical.trim();
        if a.is_empty() || c.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.aliases.write() {
            guard.insert(a.to_string(), c.to_string());
            guard.insert(c.to_string(), c.to_string());
        }
    }

    /// Resolve a pane identifier (terminal `name` or `address`) to canonical form.
    pub fn canonical_id(&self, pane_id: &str) -> String {
        let id = pane_id.trim();
        if id.is_empty() {
            return String::new();
        }
        if let Ok(guard) = self.aliases.read()
            && let Some(canon) = guard.get(id)
        {
            return canon.clone();
        }
        id.to_string()
    }

    /// Record human typing evidence from `gate.reportHumanInput`.
    /// Clamps future timestamps to `now_ms()` (`C1471` #8) and never regresses
    /// `last_typed_at` backwards on out-of-order frames.
    pub fn report_human_input(&self, pane_id: &str, at_ms: Option<i64>) -> i64 {
        let id = self.canonical_id(pane_id);
        let now = now_ms();
        let ts = at_ms.unwrap_or(now).min(now);
        let mut guard = self.panes.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(id).or_default();
        let next = match entry.last_typed_at {
            Some(prev) => prev.max(ts),
            None => ts,
        };
        entry.last_typed_at = Some(next);
        next
    }

    /// Check whether a human typed into `pane_id` within `since_ms` +
    /// [`HUMAN_TYPING_THROTTLE_PAD_MS`] (200ms).
    /// Returns `false` when no typing evidence exists (matches legacy `ws-gate.mjs`).
    pub fn saw_typed_input(&self, pane_id: &str, since_ms: i64) -> bool {
        let id = self.canonical_id(pane_id);
        if id.is_empty() || since_ms < 0 {
            return false;
        }
        let guard = self.panes.lock().unwrap_or_else(|e| e.into_inner());
        let Some(last) = guard.get(&id).and_then(|e| e.last_typed_at) else {
            return false;
        };
        let window_ms = since_ms.saturating_add(HUMAN_TYPING_THROTTLE_PAD_MS);
        last >= now_ms().saturating_sub(window_ms)
    }

    /// Update gate phase for `pane_id` and broadcast `gate.event`.
    /// When transitioning into `"locked"`, sleeps [`Self::lock_grace_ms`] (100ms
    /// by default) AFTER broadcasting so the browser lock lands before delivery
    /// re-checks typing (`C1459` §一.4 / `C1470` #3).
    pub fn set_phase(&self, pane_id: &str, phase: &str, until_ms: i64) {
        let id = self.canonical_id(pane_id);
        if id.is_empty() {
            return;
        }
        let next_phase = match phase {
            "preview" | "locked" | "manual_clear" => phase,
            _ => "",
        };
        let next_until = if until_ms > 0 { Some(until_ms) } else { None };
        let at_ms = now_ms();
        let (event_params, entered_lock) = {
            let mut guard = self.panes.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(id.clone()).or_default();
            let was_locked = entry.is_locked(at_ms);
            entry.phase = next_phase.to_string();
            entry.until = next_until;
            let now_locked = entry.is_locked(at_ms);
            if !was_locked && now_locked {
                entry.epoch += 1;
            }
            let ev = json!({
                "pane_id": id,
                "phase": entry.phase,
                "until": entry.until,
                "rotating": entry.rotating,
                "epoch": entry.epoch,
                "locked": now_locked,
            });
            (ev, !was_locked && now_locked)
        };
        let _ = self.events.send(event_params);
        if entered_lock && self.lock_grace_ms > 0 {
            std::thread::sleep(Duration::from_millis(self.lock_grace_ms));
        }
    }

    /// Set the orthogonal `rotating` flag and broadcast `gate.event` when changed.
    pub fn set_rotating(&self, pane_id: &str, rotating: bool) {
        let id = self.canonical_id(pane_id);
        if id.is_empty() {
            return;
        }
        let at_ms = now_ms();
        let ev = {
            let mut guard = self.panes.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(id.clone()).or_default();
            if entry.rotating == rotating {
                return;
            }
            let was_locked = entry.is_locked(at_ms);
            entry.rotating = rotating;
            let now_locked = entry.is_locked(at_ms);
            if !was_locked && now_locked {
                entry.epoch += 1;
            }
            json!({
                "pane_id": id,
                "phase": entry.phase,
                "until": entry.until,
                "rotating": entry.rotating,
                "epoch": entry.epoch,
                "locked": now_locked,
            })
        };
        let _ = self.events.send(ev);
    }

    /// Atomically reconcile the active `rotating` pane set (`C1471` #1).
    /// Panes entering or leaving `active_rotating` emit `gate.event`; unchanged
    /// panes emit nothing.
    pub fn sync_rotating_set(&self, active_rotating: &HashSet<String>) {
        let canonical_active: HashSet<String> = active_rotating
            .iter()
            .map(|p| self.canonical_id(p))
            .filter(|p| !p.is_empty())
            .collect();
        let at_ms = now_ms();
        let mut events_to_send = Vec::new();
        {
            let mut guard = self.panes.lock().unwrap_or_else(|e| e.into_inner());
            for id in &canonical_active {
                let entry = guard.entry(id.clone()).or_default();
                if entry.rotating {
                    continue;
                }
                let was_locked = entry.is_locked(at_ms);
                entry.rotating = true;
                let now_locked = entry.is_locked(at_ms);
                if !was_locked && now_locked {
                    entry.epoch += 1;
                }
                events_to_send.push(json!({
                    "pane_id": id,
                    "phase": entry.phase,
                    "until": entry.until,
                    "rotating": true,
                    "epoch": entry.epoch,
                    "locked": now_locked,
                }));
            }
            for (id, entry) in guard.iter_mut() {
                if !entry.rotating || canonical_active.contains(id) {
                    continue;
                }
                entry.rotating = false;
                let now_locked = entry.is_locked(at_ms);
                events_to_send.push(json!({
                    "pane_id": id,
                    "phase": entry.phase,
                    "until": entry.until,
                    "rotating": false,
                    "epoch": entry.epoch,
                    "locked": now_locked,
                }));
            }
        }
        for ev in events_to_send {
            let _ = self.events.send(ev);
        }
    }

    /// Return full `GateSnapshot` for `gate.list` and initial subscription sync.
    pub fn list_snapshot(&self) -> Value {
        let at_ms = now_ms();
        let guard = self.panes.lock().unwrap_or_else(|e| e.into_inner());
        let mut panes = Map::new();
        for (id, entry) in guard.iter() {
            panes.insert(id.clone(), entry.to_wire(at_ms));
        }
        json!({
            "now": at_ms,
            "panes": Value::Object(panes),
            "connections": [],
        })
    }

    /// Check whether `pane_id` is currently locked (resolving aliases).
    pub fn is_locked(&self, pane_id: &str) -> bool {
        let id = self.canonical_id(pane_id);
        let at_ms = now_ms();
        let guard = self.panes.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&id).is_some_and(|e| e.is_locked(at_ms))
    }

    /// Return the `lock_grace_ms` configured for this store.
    pub fn lock_grace_ms(&self) -> u64 {
        self.lock_grace_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saw_typed_input_adds_200ms_throttle_pad_and_clamps_future_timestamps() {
        let gate = GateStateStore::with_lock_grace_ms(0);
        // Unknown pane -> false (legacy ws-gate.mjs semantics)
        assert!(!gate.saw_typed_input("p1", 500));
        // Typed 150ms before window of 0ms -> still within 200ms throttle pad!
        let ts = now_ms() - 150;
        gate.report_human_input("p1", Some(ts));
        assert!(gate.saw_typed_input("p1", 0));
        // Typed 350ms before window of 0ms -> outside 200ms pad
        let gate2 = GateStateStore::with_lock_grace_ms(0);
        gate2.report_human_input("p1", Some(now_ms() - 350));
        assert!(!gate2.saw_typed_input("p1", 0));
        // Future timestamp is clamped to now_ms() (C1471 #8)
        let gate3 = GateStateStore::with_lock_grace_ms(0);
        let recorded = gate3.report_human_input("p1", Some(now_ms() + 60_000));
        assert!(recorded <= now_ms() + 50, "future ts must be clamped: {recorded}");
    }

    #[test]
    fn alias_resolution_unifies_roster_name_and_pane_address() {
        let gate = GateStateStore::with_lock_grace_ms(0);
        gate.register_alias("main:sup", "p-42");
        // Browser reports by address; courier checks by roster terminal name
        gate.report_human_input("p-42", Some(now_ms()));
        assert!(gate.saw_typed_input("main:sup", 500));
        // Courier locks by roster name; browser sees locked on address
        gate.set_phase("main:sup", "locked", now_ms() + 2_000);
        assert!(gate.is_locked("p-42"));
        assert_eq!(gate.list_snapshot()["panes"]["p-42"]["locked"], json!(true));
    }

    #[test]
    fn sync_rotating_set_emits_transitions_only_and_clears_removed() {
        let gate = GateStateStore::with_lock_grace_ms(0);
        gate.register_alias("main:ldr", "p-1");
        let mut rx = gate.subscribe();

        let mut set = HashSet::new();
        set.insert("main:ldr".to_string());
        gate.sync_rotating_set(&set);
        assert!(gate.is_locked("p-1"));
        let ev1 = rx.try_recv().expect("rotating entered event");
        assert_eq!(ev1["pane_id"], json!("p-1"));
        assert_eq!(ev1["rotating"], json!(true));

        // Re-sync with same set -> no duplicate event
        gate.sync_rotating_set(&set);
        assert!(rx.try_recv().is_err());

        // Clear rotating set -> unlocks and emits rotating:false
        gate.sync_rotating_set(&HashSet::new());
        assert!(!gate.is_locked("p-1"));
        let ev2 = rx.try_recv().expect("rotating cleared event");
        assert_eq!(ev2["pane_id"], json!("p-1"));
        assert_eq!(ev2["rotating"], json!(false));
    }

    #[test]
    fn lock_transition_emits_event_waits_grace_and_expires_at_until() {
        let gate = GateStateStore::with_lock_grace_ms(25);
        let mut rx = gate.subscribe();
        let start = std::time::Instant::now();
        gate.set_phase("p1", "locked", now_ms() + 50);
        assert!(start.elapsed() >= Duration::from_millis(20));
        assert!(gate.is_locked("p1"));
        let ev = rx.try_recv().expect("gate.event emitted");
        assert_eq!(ev["pane_id"], json!("p1"));
        assert_eq!(ev["phase"], json!("locked"));
        assert_eq!(ev["epoch"], json!(1));
        std::thread::sleep(Duration::from_millis(65));
        assert!(!gate.is_locked("p1"));
        let snap = gate.list_snapshot();
        assert_eq!(snap["panes"]["p1"]["phase"], json!(""));
        assert_eq!(snap["panes"]["p1"]["locked"], json!(false));
    }
}
