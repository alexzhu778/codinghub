//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/core-model.ts`.
//!
//! Translates `hc`'s initial snapshot (`seed`) and incremental `HcEvent` stream (`event`) into
//! ordered [`CoreChange`] records, reusing snapshot and agent-identity rules from
//! `ovis-herdr-layout` and `ovis-agent-rules` (pruned to the 9 supported engines).

use std::collections::HashMap;

use indexmap::IndexMap;
use ovis_agent_rules::agent_identity::title_status;
use ovis_herdr_adapter_core::HcEvent;
use ovis_herdr_layout::layout_doc::OVIS_LAYOUT_DOC;
use ovis_herdr_layout::snapshot::{
    agent_of, agent_status_of, core_status_time, foreground_of, on_other_machine, reported_facts,
    shown_status_of, LAYOUT_DOC,
};
use ovis_herdr_layout::types::{CoreHost, CoreStatusTime, HcForeground, HcStatus, HcTerminal};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `hc`'s reason for a terminal that ended or was lost because its holder died with every program in it.
pub const HOLDER_LOST: &str = "holder_lost";

/// Comparable subset of status facts that require a fresh snapshot when changed (`shownFacts`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ShownFacts {
    agent_kind: Option<String>,
    agent_message: Option<String>,
    agent_progress: Option<u8>,
}

fn shown_facts(report: Option<&Value>) -> ShownFacts {
    let Some(obj) = report.and_then(Value::as_object) else {
        return ShownFacts::default();
    };
    let Some(state) = obj.get("state").and_then(Value::as_str) else {
        return ShownFacts::default();
    };
    let status = HcStatus {
        state: state.to_owned(),
        app: obj
            .get("app")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        title: None,
        msg: obj
            .get("msg")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        kind: obj
            .get("kind")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        progress: obj.get("progress").filter(|v| v.is_number()).cloned(),
    };
    let facts = reported_facts(Some(&status));
    ShownFacts {
        agent_kind: facts.agent_kind,
        agent_message: facts.agent_message,
        agent_progress: facts.agent_progress,
    }
}

/// Parses a status report as `hc` sends it in a record or `status` event (`statusOf`).
///
/// Preserves `state`, `app`, `kind`, and `msg` (dropping `progress`, matching `core-model.ts`).
#[must_use]
pub fn status_of(reported: Option<&Value>) -> Option<HcStatus> {
    let obj = reported?.as_object()?;
    let state = obj.get("state")?.as_str()?.to_owned();
    let app = obj
        .get("app")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let msg = obj
        .get("msg")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    Some(HcStatus {
        state,
        app,
        title: None,
        msg,
        kind,
        progress: None,
    })
}

/// Extracts string-valued labels from a JSON value (`labelsOf`).
#[must_use]
pub fn labels_of(labels: Option<&Value>) -> IndexMap<String, String> {
    let Some(obj) = labels.and_then(Value::as_object) else {
        return IndexMap::new();
    };
    let mut out = IndexMap::new();
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            out.insert(k.clone(), s.to_owned());
        }
    }
    out
}

fn json_number_as_u64(value: Option<&Value>) -> Option<u64> {
    let v = value?;
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= u64::MAX as f64 {
            return Some(f as u64);
        }
    }
    None
}

fn json_number_as_i64(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
            return Some(f as i64);
        }
    }
    None
}

/// One change derived by [`CoreModel`] from `hc`'s snapshot or event stream (`CoreChange`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoreChange {
    /// A terminal's displayed status or agent changed.
    Status {
        terminal: String,
        status: Option<Box<HcStatus>>,
        shown: String,
        agent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        core_status_time: Option<CoreStatusTime>,
    },
    /// A terminal was created.
    Created {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal: Option<String>,
    },
    /// A terminal's program exited on its own (always followed by `Closed`).
    Exited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal: Option<String>,
    },
    /// A terminal closed (exited, killed, removed, or holder lost).
    Closed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal: Option<String>,
    },
    /// A terminal's metadata changed in a way requiring a fresh snapshot.
    Updated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal: Option<String>,
    },
    /// Terminal arrangement or labels changed.
    Layout,
    /// The process holding this core's terminals died (`reason: "holder_lost"`).
    HolderLost,
}

/// Callbacks supplied to [`CoreModel`] for `firstTurn`, `observeSeen`, and `noteSession`.
pub trait CoreModelCallbacks {
    /// Records and returns the initial turn observed for `address` (`firstTurn`).
    fn first_turn(&mut self, address: &str, turn: u64) -> u64;

    /// Called whenever a terminal's turn and labels are learned (`observeSeen`).
    fn observe_seen(&mut self, _address: &str, _turn: u64, _labels: &IndexMap<String, String>) {}

    /// Called whenever a terminal's status/records/labels report OpenCode session info (`noteSession`).
    fn note_session(
        &mut self,
        _address: &str,
        _status: Option<&HcStatus>,
        _records: Option<&Value>,
        _labels: Option<&IndexMap<String, String>>,
    ) {
    }
}

/// Standalone default callbacks tracking `first_turn` in memory with no-op observers.
#[derive(Debug, Default, Clone)]
pub struct NoopCoreModelCallbacks {
    first_turns: HashMap<String, u64>,
}

impl NoopCoreModelCallbacks {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl CoreModelCallbacks for NoopCoreModelCallbacks {
    fn first_turn(&mut self, address: &str, turn: u64) -> u64 {
        *self.first_turns.entry(address.to_owned()).or_insert(turn)
    }
}

#[derive(Debug, Clone)]
struct Known {
    status: Option<HcStatus>,
    time: Option<CoreStatusTime>,
    front: Option<HcForeground>,
    cwd: Option<String>,
    argv: Option<Vec<String>>,
    pid: Option<i64>,
    title: Option<String>,
    turn: u64,
    first: u64,
    labels: IndexMap<String, String>,
    shown: String,
}

/// Stateful event model porting `coreModel` from `server/herdr-core/core-model.ts`.
///
/// Events arriving before [`CoreModel::seed`] are buffered in `early` (after filtering out other
/// machines' events) and replayed in exact FIFO order once `seed` runs.
#[derive(Debug, Clone)]
pub struct CoreModel {
    host: CoreHost,
    known: HashMap<String, Known>,
    reported: HashMap<String, ShownFacts>,
    early: Option<Vec<HcEvent>>,
}

impl CoreModel {
    /// Creates a new unseeded [`CoreModel`] for `host`.
    #[must_use]
    pub fn new(host: CoreHost) -> Self {
        Self {
            host,
            known: HashMap::new(),
            reported: HashMap::new(),
            early: Some(Vec::new()),
        }
    }

    /// Returns whether [`CoreModel::seed`] has been called.
    #[must_use]
    pub const fn is_seeded(&self) -> bool {
        self.early.is_none()
    }

    /// Returns the number of events currently buffered awaiting [`CoreModel::seed`].
    #[must_use]
    pub fn early_len(&self) -> usize {
        self.early.as_ref().map_or(0, Vec::len)
    }

    /// Returns the number of terminals currently tracked by the model.
    #[must_use]
    pub fn known_len(&self) -> usize {
        self.known.len()
    }

    /// Seeds the model from `hc`'s `events.subscribe` terminal snapshot and replays any buffered
    /// early events in FIFO order.
    pub fn seed<C: CoreModelCallbacks + ?Sized>(
        &mut self,
        terminals: &[Value],
        cb: &mut C,
    ) -> Vec<CoreChange> {
        let here: Vec<&Value> = terminals
            .iter()
            .filter(|terminal| {
                let Some(obj) = terminal.as_object() else {
                    return true;
                };
                let Some(addr) = obj.get("address").and_then(Value::as_str) else {
                    return true;
                };
                !on_other_machine(addr)
            })
            .collect();

        for terminal in &here {
            let Some(obj) = terminal.as_object() else {
                continue;
            };
            let Some(addr) = obj.get("address").and_then(Value::as_str) else {
                continue;
            };
            if !self.reported.contains_key(addr) {
                self.reported
                    .insert(addr.to_owned(), shown_facts(obj.get("status")));
            }
        }

        for record in &here {
            self.remember(record, cb);
        }

        let waiting = self.early.take().unwrap_or_default();
        let mut out = Vec::new();
        for next in waiting {
            out.extend(self.event(next, cb));
        }
        out
    }

    /// Processes a single `hc` event and returns the ordered [`CoreChange`] records produced.
    pub fn event<C: CoreModelCallbacks + ?Sized>(
        &mut self,
        event: HcEvent,
        cb: &mut C,
    ) -> Vec<CoreChange> {
        if event.machine.is_some() || event.terminal.as_deref().is_some_and(on_other_machine) {
            return Vec::new();
        }
        if let Some(early) = &mut self.early {
            early.push(event);
            return Vec::new();
        }

        let pane_id = event.terminal.as_deref().filter(|s| !s.is_empty());
        let data = event.data.as_ref();

        match event.event_type.as_str() {
            "status" => {
                let Some(pane_id) = pane_id else {
                    return Vec::new();
                };
                let report = data.and_then(|d| d.get("status"));
                let facts = shown_facts(report);
                let before = self.reported.get(pane_id).cloned().unwrap_or_default();
                self.reported.insert(pane_id.to_owned(), facts.clone());
                let mut changes = if facts != before {
                    vec![CoreChange::Updated {
                        terminal: Some(pane_id.to_owned()),
                    }]
                } else {
                    Vec::new()
                };
                let status = status_of(report);
                let records = data.and_then(|d| d.get("records"));
                let existing_labels = self.known.get(pane_id).map(|e| e.labels.clone());
                cb.note_session(pane_id, status.as_ref(), records, existing_labels.as_ref());
                let time = core_status_time(status.as_ref(), data.and_then(|d| d.get("status_ms")));

                if !self.known.contains_key(pane_id) {
                    let shown = agent_status_of(status.as_ref()).to_owned();
                    changes.push(self.told(pane_id, status, shown, time));
                    return changes;
                }

                let (was_working, shown) = {
                    let Some(entry) = self.known.get_mut(pane_id) else {
                        return changes;
                    };
                    let was_working =
                        entry.status.as_ref().map(|s| s.state.as_str()) == Some("working");
                    entry.status = status.clone();
                    entry.time = time.clone();
                    let shown = shown_status_of(
                        status.as_ref(),
                        Some(entry.turn),
                        Some(&entry.labels),
                        Some(entry.first),
                    );
                    if was_working && (shown == "idle" || shown == "done") {
                        return changes;
                    }
                    entry.shown = shown.clone();
                    (was_working, shown)
                };
                let _ = was_working;
                let current_time = self.known.get(pane_id).and_then(|e| e.time.clone());
                changes.push(self.told(pane_id, status, shown, current_time));
                changes
            }
            "turn" => {
                let Some(pane_id) = pane_id else {
                    return Vec::new();
                };
                let Some(turn) = json_number_as_u64(data.and_then(|d| d.get("turn"))) else {
                    return Vec::new();
                };
                let labels = {
                    let Some(entry) = self.known.get_mut(pane_id) else {
                        return Vec::new();
                    };
                    entry.turn = turn;
                    entry.labels.clone()
                };
                cb.observe_seen(pane_id, turn, &labels);
                self.retell(pane_id)
            }
            "created" => {
                if let Some(d) = data {
                    let val = Value::Object(d.clone());
                    self.remember(&val, cb);
                }
                vec![CoreChange::Created {
                    terminal: pane_id.map(ToOwned::to_owned),
                }]
            }
            "finished" => {
                let reason = data.and_then(|d| d.get("reason")).and_then(Value::as_str);
                let term = pane_id.map(ToOwned::to_owned);
                if reason == Some(HOLDER_LOST) {
                    vec![
                        CoreChange::Closed { terminal: term },
                        CoreChange::HolderLost,
                    ]
                } else if reason != Some("killed") {
                    vec![
                        CoreChange::Exited {
                            terminal: term.clone(),
                        },
                        CoreChange::Closed { terminal: term },
                    ]
                } else {
                    vec![CoreChange::Closed { terminal: term }]
                }
            }
            "removed" => {
                if let Some(id) = pane_id {
                    self.known.remove(id);
                    self.reported.remove(id);
                }
                vec![CoreChange::Closed {
                    terminal: pane_id.map(ToOwned::to_owned),
                }]
            }
            "lost" => {
                let reason = data.and_then(|d| d.get("reason")).and_then(Value::as_str);
                let term = pane_id.map(ToOwned::to_owned);
                if reason == Some(HOLDER_LOST) {
                    vec![
                        CoreChange::Updated { terminal: term },
                        CoreChange::HolderLost,
                    ]
                } else {
                    vec![CoreChange::Updated { terminal: term }]
                }
            }
            "restarted" => vec![CoreChange::Updated {
                terminal: pane_id.map(ToOwned::to_owned),
            }],
            "labels" => {
                let Some(pane_id) = pane_id else {
                    return vec![CoreChange::Layout];
                };
                let updated_labels = labels_of(data.and_then(|d| d.get("labels")));
                let turn = {
                    let Some(entry) = self.known.get_mut(pane_id) else {
                        return vec![CoreChange::Layout];
                    };
                    entry.labels = updated_labels.clone();
                    entry.turn
                };
                cb.observe_seen(pane_id, turn, &updated_labels);
                let mut changes = self.retell(pane_id);
                changes.push(CoreChange::Layout);
                changes
            }
            "foreground" => {
                let Some(pane_id) = pane_id else {
                    return Vec::new();
                };
                let before = {
                    let Some(entry) = self.known.get(pane_id) else {
                        return Vec::new();
                    };
                    self.agent_now(entry.status.as_ref(), Some(entry))
                };
                let new_front = data.and_then(|d| foreground_of(&Value::Object(d.clone())));
                if let Some(entry) = self.known.get_mut(pane_id) {
                    entry.front = new_front;
                }
                let Some(entry) = self.known.get(pane_id) else {
                    return Vec::new();
                };
                let after = self.agent_now(entry.status.as_ref(), Some(entry));
                if after == before {
                    return Vec::new();
                }
                let status = entry.status.clone();
                let shown = entry.shown.clone();
                let time = entry.time.clone();
                vec![
                    CoreChange::Updated {
                        terminal: Some(pane_id.to_owned()),
                    },
                    self.told(pane_id, status, shown, time),
                ]
            }
            "title" => {
                let Some(pane_id) = pane_id else {
                    return Vec::new();
                };
                let Some(entry) = self.known.get(pane_id) else {
                    return Vec::new();
                };
                let title = data
                    .and_then(|d| d.get("title"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let agent = if agent_status_of(entry.status.as_ref()) == "unknown" {
                    self.agent_now(entry.status.as_ref(), Some(entry))
                } else {
                    None
                };
                let before = title_status(agent.as_deref(), entry.title.as_deref());
                if let Some(entry_mut) = self.known.get_mut(pane_id) {
                    entry_mut.title = title.clone();
                }
                let after = title_status(agent.as_deref(), title.as_deref());
                if after != before {
                    vec![CoreChange::Updated {
                        terminal: Some(pane_id.to_owned()),
                    }]
                } else {
                    Vec::new()
                }
            }
            "doc" => {
                let name = data.and_then(|d| d.get("name")).and_then(Value::as_str);
                if name == Some(LAYOUT_DOC) || name == Some(OVIS_LAYOUT_DOC) {
                    vec![CoreChange::Layout]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    fn remember<C: CoreModelCallbacks + ?Sized>(&mut self, record: &Value, cb: &mut C) {
        let Some(obj) = record.as_object() else {
            return;
        };
        let Some(address) = obj.get("address").and_then(Value::as_str) else {
            return;
        };
        let status = status_of(obj.get("status"));
        let turn = json_number_as_u64(obj.get("turn")).unwrap_or(0);
        let labels = labels_of(obj.get("labels"));
        let first = cb.first_turn(address, turn);
        cb.note_session(address, status.as_ref(), obj.get("records"), Some(&labels));
        let time = core_status_time(status.as_ref(), obj.get("status_ms"));
        let front = obj.get("foreground").and_then(foreground_of);
        let cwd = obj
            .get("cwd")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let argv = obj.get("argv").and_then(Value::as_array).and_then(|arr| {
            if arr.iter().all(Value::is_string) {
                Some(
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect(),
                )
            } else {
                None
            }
        });
        let pid = json_number_as_i64(obj.get("pid"));
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let shown = shown_status_of(status.as_ref(), Some(turn), Some(&labels), Some(first));
        self.known.insert(
            address.to_owned(),
            Known {
                status,
                time,
                front,
                cwd,
                argv,
                pid,
                title,
                turn,
                first,
                labels: labels.clone(),
                shown,
            },
        );
        cb.observe_seen(address, turn, &labels);
    }

    fn agent_now(&self, status: Option<&HcStatus>, entry: Option<&Known>) -> Option<String> {
        let mut synthetic =
            HcTerminal::live("", entry.and_then(|e| e.cwd.as_deref()).unwrap_or(""));
        synthetic.status = status.cloned();
        synthetic.foreground = entry.and_then(|e| e.front.clone());
        synthetic.argv = entry.and_then(|e| e.argv.clone());
        synthetic.pid = entry.and_then(|e| e.pid);
        agent_of(&synthetic, self.host)
    }

    fn told(
        &self,
        pane_id: &str,
        status: Option<HcStatus>,
        shown: String,
        time: Option<CoreStatusTime>,
    ) -> CoreChange {
        let agent = self.agent_now(status.as_ref(), self.known.get(pane_id));
        CoreChange::Status {
            terminal: pane_id.to_owned(),
            status: status.map(Box::new),
            shown,
            agent,
            core_status_time: time,
        }
    }

    fn retell(&mut self, pane_id: &str) -> Vec<CoreChange> {
        let updated = {
            let Some(entry) = self.known.get_mut(pane_id) else {
                return Vec::new();
            };
            let shown = shown_status_of(
                entry.status.as_ref(),
                Some(entry.turn),
                Some(&entry.labels),
                Some(entry.first),
            );
            if shown == entry.shown {
                return Vec::new();
            }
            entry.shown = shown.clone();
            (entry.status.clone(), shown, entry.time.clone())
        };
        vec![self.told(pane_id, updated.0, updated.1, updated.2)]
    }
}
