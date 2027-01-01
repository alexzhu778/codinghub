//! Deterministic, sans-IO state machine for a Codex app-server WebSocket JSON-RPC connection
//! (1:1 port of `class Connection` in `server/approvals/codex.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use js_blank::is_js_blank;
use ovis_approvals_ext::codex_models::{model_page, CodexModel};
use ovis_approvals_ext::codex_status::{
    ask_of, token_context, CodexAsk, ServedStatus, ServedThreadSettings,
};
use ovis_approvals_hub::{
    ApprovalDecision, ApprovalHub, ConversationDeltaEvent, DeltaKind, HeldHandle, HubClock,
    PaneContext, SystemClock, TurnEvent,
};
use ovis_conv_aux::pane_model::{
    ModelChangeTarget, PaneModelChoice, PaneModelEffort, PaneModelSelection, PaneModelState,
    PaneModelVia,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::protocol::{
    codex_answer, codex_approval_source, codex_card, is_approval_method, non_blank_str,
    outside_version_warning, parse_user_agent_version, supports_codex_server, FileChange,
    COMPLETED_KEPT, DONE_KEPT, MODEL_PAGES,
};

/// Last turn state of a pane's own thread reported by its Codex app server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnEnd {
    Running,
    Answered,
    Failed,
}

/// One answered question remembered for a pane so TUI screen cards are not answered twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneQuestion {
    pub ask: CodexAsk,
    pub at: i64,
}

/// One answer entry for `item/tool/requestUserInput`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInputAnswer {
    pub answers: Vec<String>,
}

/// One loaded main conversation reported by `Connection::conversations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServedConversation {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    pub path: Option<String>,
    pub running: bool,
}

/// Outcome of `Connection::begin_plan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanOutcome {
    Unsent,
    Applied,
    Unknown,
}

/// Outcome of `Connection::begin_change_settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeSettingsOutcome {
    Applied,
    Refused,
    Unsent,
    Unknown,
}

/// Outcome of `Connection::begin_steer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SteerOutcome {
    Accepted,
    Unsent,
    Changed,
    Unknown,
}

/// Token identifying a `ServedTurn.over` waiter inside [`CodexConnection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnWaitId(pub u64);

/// Outcome of `Connection::begin_start_turn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum StartTurnOutcome {
    Started { wait_id: TurnWaitId },
    Running { wait_id: TurnWaitId },
    Unsent,
    Unknown,
}

/// Outcome of `Connection::begin_conversations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum ConversationsOutcome {
    Threads { threads: Vec<ServedConversation> },
    Unknown,
}

/// Opaque operation ID for multi-step RPC workflows (`plan`, `model_state`, `change_settings`,
/// `steer`, `start_turn`, `conversations`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OpId(pub u64);

/// Callbacks emitted by [`CodexConnection`] and [`crate::CodexServers`].
pub trait CodexCallbacks: Send + Sync {
    /// Called when `served_status(pane_id)` changes (corresponds to `onServedStatus`).
    fn on_status_changed(&self, _pane_id: &str) {}
    /// Called when a live conversation delta or reset is emitted (corresponds to `publishConversationDelta`).
    fn on_delta(&self, _pane_id: &str, _event: &ConversationDeltaEvent) {}
    /// Called once per unmeasured Codex version (corresponds to `tellOutside`).
    fn on_outside_version(&self, _version: &str, _message: &str) {}
}

/// Default no-op [`CodexCallbacks`] implementation.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopCodexCallbacks;

impl CodexCallbacks for NoopCodexCallbacks {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsSource {
    Start,
    Resume,
    Update,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rerouted {
    turn_id: String,
    model: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ThreadBinding {
    token: u64,
    thread_id: String,
}

#[derive(Debug, Clone)]
struct TurnWaitEntry {
    wait_id: TurnWaitId,
    turn_id: Option<String>,
    resolved: Option<bool>,
}

enum RpcKind {
    Initialize,
    InitialLoadedList,
    Subscribe {
        thread_id: String,
        already: bool,
        before_settings: Option<ServedThreadSettings>,
        following: Option<ThreadBinding>,
    },
    ObserveLoadedList {
        following: ThreadBinding,
    },
    PlanModes {
        op: OpId,
    },
    PlanConfig {
        op: OpId,
    },
    PlanLoadedList {
        op: OpId,
    },
    PlanUpdate {
        op: OpId,
    },
    ModelListPage {
        page: usize,
    },
    ReadSettings {
        thread_id: String,
        before_settings: Option<ServedThreadSettings>,
        for_model_state: Option<OpId>,
        for_change_settings: Option<OpId>,
    },
    ChangeSettingsLoadedList {
        op: OpId,
    },
    ChangeSettingsUpdate {
        op: OpId,
    },
    SteerLoadedList {
        op: OpId,
    },
    SteerSend {
        op: OpId,
    },
    StartTurnLoadedList {
        op: OpId,
    },
    StartTurnSend {
        op: OpId,
    },
    ConversationsInitialList,
    ConversationsThreadRead {
        thread_id: String,
    },
    ConversationsVerifyList,
}

struct PlanOp {
    thread_id: String,
    may_write: Box<dyn FnMut() -> bool + Send>,
    modes_done: bool,
    config_done: bool,
    plan_effort: Option<String>,
    plan_found: bool,
    config_effort: Option<String>,
    config_ok: bool,
    outcome: Option<PlanOutcome>,
}

struct ModelStateOp {
    models_done: bool,
    read_done: bool,
    result: Option<Option<PaneModelState>>,
}

struct ChangeSettingsOp {
    thread_id: String,
    change: ModelChangeTarget,
    outcome: Option<ChangeSettingsOutcome>,
}

struct SteerOp {
    thread_id: String,
    expected_turn: String,
    input: String,
    client_id: String,
    writing: Option<Box<dyn FnOnce() + Send>>,
    outcome: Option<SteerOutcome>,
}

struct StartTurnOp {
    thread_id: String,
    input: String,
    client_id: String,
    may_write: Box<dyn FnMut() -> bool + Send>,
    output_schema: Option<Value>,
    outcome: Option<StartTurnOutcome>,
}

struct ConversationsInFlight {
    waiters: Vec<OpId>,
    ids: Vec<String>,
    next_index: usize,
    threads: Vec<ServedConversation>,
}

fn runs_turn(status: Option<&Value>) -> Option<bool> {
    let obj = status?.as_object()?;
    match obj.get("type").and_then(Value::as_str) {
        Some("active") => Some(true),
        Some("idle") => Some(false),
        _ => None,
    }
}

/// Deterministic, sans-IO state machine for one Codex app-server connection.
pub struct CodexConnection {
    pane_id: String,
    socket_path: String,
    next_rpc_id: u64,
    next_op_id: u64,
    next_wait_id: u64,
    next_follow_token: u64,
    calls: HashMap<u64, RpcKind>,
    held: HashMap<String, HeldHandle>,
    settled_keys: Arc<Mutex<Vec<String>>>,
    outbound: Arc<Mutex<Vec<Value>>>,
    subscribed: HashSet<String>,
    resumed: HashSet<String>,
    fresh: Option<String>,
    subagents: HashSet<String>,
    changes: HashMap<String, Vec<FileChange>>,
    asks: IndexMap<String, CodexAsk>,
    following: Option<ThreadBinding>,
    ready: bool,
    turn: Option<TurnEnd>,
    thread: Option<String>,
    sure: bool,
    turn_id: Option<String>,
    told_failed_turn: Option<String>,
    completed: Vec<String>,
    resumed_active: bool,
    context: Option<PaneContext>,
    rerouted: Option<Rerouted>,
    model: Option<String>,
    settings: Option<ServedThreadSettings>,
    runs: Option<bool>,
    running_turn: Option<String>,
    turn_ends: Vec<TurnWaitEntry>,
    cached_models: Option<Vec<CodexModel>>,
    models_in_flight: Option<Vec<CodexModel>>,
    model_waiters: Vec<OpId>,
    plan_ops: HashMap<OpId, PlanOp>,
    model_state_ops: HashMap<OpId, ModelStateOp>,
    change_settings_ops: HashMap<OpId, ChangeSettingsOp>,
    steer_ops: HashMap<OpId, SteerOp>,
    start_turn_ops: HashMap<OpId, StartTurnOp>,
    conversations_in_flight: Option<ConversationsInFlight>,
    conversations_outcomes: HashMap<OpId, ConversationsOutcome>,
    done: Arc<Mutex<Vec<DoneQuestion>>>,
    callbacks: Arc<dyn CodexCallbacks>,
    clock: Arc<dyn HubClock>,
    closed: bool,
}

impl CodexConnection {
    /// Creates a new connection state machine for `pane_id` on `socket_path`.
    /// Call [`Self::on_open`] once the underlying transport opens to initiate the `initialize` handshake.
    #[must_use]
    pub fn new(
        socket_path: impl Into<String>,
        pane_id: impl Into<String>,
        done: Arc<Mutex<Vec<DoneQuestion>>>,
        callbacks: Arc<dyn CodexCallbacks>,
        clock: Arc<dyn HubClock>,
    ) -> Self {
        Self {
            pane_id: pane_id.into(),
            socket_path: socket_path.into(),
            next_rpc_id: 1,
            next_op_id: 1,
            next_wait_id: 1,
            next_follow_token: 1,
            calls: HashMap::new(),
            held: HashMap::new(),
            settled_keys: Arc::new(Mutex::new(Vec::new())),
            outbound: Arc::new(Mutex::new(Vec::new())),
            subscribed: HashSet::new(),
            resumed: HashSet::new(),
            fresh: None,
            subagents: HashSet::new(),
            changes: HashMap::new(),
            asks: IndexMap::new(),
            following: None,
            ready: false,
            turn: None,
            thread: None,
            sure: false,
            turn_id: None,
            told_failed_turn: None,
            completed: Vec::new(),
            resumed_active: false,
            context: None,
            rerouted: None,
            model: None,
            settings: None,
            runs: None,
            running_turn: None,
            turn_ends: Vec::new(),
            cached_models: None,
            models_in_flight: None,
            model_waiters: Vec::new(),
            plan_ops: HashMap::new(),
            model_state_ops: HashMap::new(),
            change_settings_ops: HashMap::new(),
            steer_ops: HashMap::new(),
            start_turn_ops: HashMap::new(),
            conversations_in_flight: None,
            conversations_outcomes: HashMap::new(),
            done,
            callbacks,
            clock,
            closed: false,
        }
    }

    /// Creates a standalone connection with default system clock and no-op callbacks.
    #[must_use]
    pub fn standalone(socket_path: impl Into<String>, pane_id: impl Into<String>) -> Self {
        Self::new(
            socket_path,
            pane_id,
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(NoopCodexCallbacks),
            Arc::new(SystemClock),
        )
    }

    /// Returns the socket path this connection targets.
    #[must_use]
    pub fn socket_path(&self) -> &str {
        &self.socket_path
    }

    /// Returns the current pane ID.
    #[must_use]
    pub fn pane_id(&self) -> &str {
        &self.pane_id
    }

    /// Returns `true` if the connection has been closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns `true` if the `initialize` + `thread/loaded/list` handshake has completed.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// Returns the last turn end state for this pane's own thread.
    #[must_use]
    pub fn turn_end(&self) -> Option<TurnEnd> {
        self.turn
    }

    /// Drains all queued outbound JSON-RPC messages (in exact FIFO order).
    pub fn take_outbound(&mut self) -> Vec<Value> {
        self.reap_settled_keys();
        match self.outbound.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(_) => Vec::new(),
        }
    }

    fn reap_settled_keys(&mut self) {
        if let Ok(mut guard) = self.settled_keys.lock() {
            for key in guard.drain(..) {
                self.held.remove(&key);
            }
        }
    }

    fn send(&self, message: Value) {
        if self.closed {
            return;
        }
        if let Ok(mut guard) = self.outbound.lock() {
            guard.push(message);
        }
    }

    fn call(&mut self, method: &str, params: Value, kind: RpcKind) -> u64 {
        let id = self.next_rpc_id;
        self.next_rpc_id = self.next_rpc_id.saturating_add(1);
        self.calls.insert(id, kind);
        self.send(json!({ "id": id, "method": method, "params": params }));
        id
    }

    fn alloc_op(&mut self) -> OpId {
        let id = OpId(self.next_op_id);
        self.next_op_id = self.next_op_id.saturating_add(1);
        id
    }

    /// Initiates the `initialize` handshake when the WebSocket transport opens.
    pub fn on_open(&mut self) {
        if self.closed {
            return;
        }
        self.call(
            "initialize",
            json!({
                "clientInfo": { "name": "ovis", "title": "Ovis", "version": "0" },
                "capabilities": { "experimentalApi": true },
            }),
            RpcKind::Initialize,
        );
    }

    /// Rebinds this connection to a new pane address (`Connection.moveTo`).
    pub fn move_to(&mut self, pane_id: &str) {
        if self.pane_id != pane_id {
            self.callbacks.on_delta(
                &self.pane_id,
                &ConversationDeltaEvent::Reset {
                    reset: true,
                    kind: None,
                    is_final: None,
                },
            );
        }
        self.pane_id = pane_id.to_owned();
    }

    /// Returns what the server currently knows of the pane's own thread (`Connection.status`).
    #[must_use]
    pub fn status(&self) -> Option<ServedStatus> {
        let thread_id = self.thread.as_ref()?;
        Some(ServedStatus {
            thread_id: thread_id.clone(),
            context: self.context.clone(),
            model: self.rerouted.as_ref().map(|r| r.model.clone()),
            settings: self.settings.clone(),
        })
    }

    /// Returns open `item/tool/requestUserInput` questions for the pane's own thread, oldest first.
    #[must_use]
    pub fn questions(&self) -> Vec<CodexAsk> {
        let Some(ref thread) = self.thread else {
            return Vec::new();
        };
        self.asks
            .values()
            .filter(|ask| &ask.thread_id == thread)
            .cloned()
            .collect()
    }

    /// Returns `true` if the server is known to wait on no question of the pane's own thread.
    #[must_use]
    pub fn waits_on_none(&self) -> bool {
        let Some(ref thread) = self.thread else {
            return false;
        };
        self.resumed.contains(thread) && self.questions().is_empty()
    }

    /// Answers question `key` of the pane's own thread once, queuing the JSON-RPC response.
    pub fn answer(&mut self, key: &str, answers: &IndexMap<String, UserInputAnswer>) -> bool {
        if self.closed {
            return false;
        }
        let Some(ask) = self.asks.get(key) else {
            return false;
        };
        if self.thread.as_deref() != Some(ask.thread_id.as_str()) {
            return false;
        }
        let Ok(id_val) = serde_json::from_str::<Value>(key) else {
            return false;
        };
        let Ok(answers_val) = serde_json::to_value(answers) else {
            return false;
        };
        self.finish(key);
        self.send(json!({ "id": id_val, "result": { "answers": answers_val } }));
        true
    }

    /// Lets the connection follow an idle thread binding reported by the transcript reader (`observe`).
    pub fn observe(&mut self, thread_id: &str) {
        if !self.ready
            || self
                .following
                .as_ref()
                .is_some_and(|f| f.thread_id == thread_id)
        {
            return;
        }
        self.following = None;
        if self.thread.as_deref() == Some(thread_id) || self.subagents.contains(thread_id) {
            return;
        }
        let token = self.next_follow_token;
        self.next_follow_token = self.next_follow_token.saturating_add(1);
        let binding = ThreadBinding {
            token,
            thread_id: thread_id.to_owned(),
        };
        self.following = Some(binding.clone());
        self.call(
            "thread/loaded/list",
            json!({}),
            RpcKind::ObserveLoadedList { following: binding },
        );
    }

    /// Begins a bare `/plan` workflow for `thread_id`. Poll [`Self::take_plan_outcome`] after
    /// feeding server responses into [`Self::receive`].
    pub fn begin_plan<F>(&mut self, thread_id: &str, may_write: F) -> OpId
    where
        F: FnMut() -> bool + Send + 'static,
    {
        let op = self.alloc_op();
        if !self.plan_ready(thread_id) {
            self.plan_ops.insert(
                op,
                PlanOp {
                    thread_id: thread_id.to_owned(),
                    may_write: Box::new(may_write),
                    modes_done: true,
                    config_done: true,
                    plan_effort: None,
                    plan_found: false,
                    config_effort: None,
                    config_ok: false,
                    outcome: Some(PlanOutcome::Unsent),
                },
            );
            return op;
        }
        self.plan_ops.insert(
            op,
            PlanOp {
                thread_id: thread_id.to_owned(),
                may_write: Box::new(may_write),
                modes_done: false,
                config_done: false,
                plan_effort: None,
                plan_found: false,
                config_effort: None,
                config_ok: false,
                outcome: None,
            },
        );
        self.call(
            "collaborationMode/list",
            json!({}),
            RpcKind::PlanModes { op },
        );
        self.call("config/read", json!({}), RpcKind::PlanConfig { op });
        op
    }

    /// Returns the completed [`PlanOutcome`] for `op`, removing it once settled.
    pub fn take_plan_outcome(&mut self, op: OpId) -> Option<PlanOutcome> {
        let done = self.plan_ops.get(&op).and_then(|p| p.outcome);
        if done.is_some() {
            self.plan_ops.remove(&op);
        }
        done
    }

    /// Begins a `modelState` query (`model/list` + `thread/read`).
    /// Poll [`Self::take_model_state_outcome`] after feeding responses.
    pub fn begin_model_state(&mut self) -> OpId {
        let op = self.alloc_op();
        let Some(thread_id) = self.thread.clone() else {
            self.model_state_ops.insert(
                op,
                ModelStateOp {
                    models_done: true,
                    read_done: true,
                    result: Some(None),
                },
            );
            return op;
        };
        if !self.ready {
            self.model_state_ops.insert(
                op,
                ModelStateOp {
                    models_done: true,
                    read_done: true,
                    result: Some(None),
                },
            );
            return op;
        }
        let models_done = self.cached_models.is_some();
        self.model_state_ops.insert(
            op,
            ModelStateOp {
                models_done,
                read_done: false,
                result: None,
            },
        );
        if !models_done {
            self.model_waiters.push(op);
            if self.models_in_flight.is_none() {
                self.models_in_flight = Some(Vec::new());
                self.call("model/list", json!({}), RpcKind::ModelListPage { page: 0 });
            }
        }
        let before = self.settings.clone();
        self.call(
            "thread/read",
            json!({ "threadId": thread_id, "includeTurns": false }),
            RpcKind::ReadSettings {
                thread_id,
                before_settings: before,
                for_model_state: Some(op),
                for_change_settings: None,
            },
        );
        op
    }

    /// Returns the completed `Option<PaneModelState>` for `op`, removing it once settled.
    pub fn take_model_state_outcome(&mut self, op: OpId) -> Option<Option<PaneModelState>> {
        let ready = self
            .model_state_ops
            .get(&op)
            .is_some_and(|s| s.result.is_some());
        if ready {
            self.model_state_ops.remove(&op).and_then(|s| s.result)
        } else {
            None
        }
    }

    /// Begins a `changeSettings` (`thread/settings/update` + `thread/read`) workflow.
    pub fn begin_change_settings(&mut self, thread_id: &str, change: ModelChangeTarget) -> OpId {
        let op = self.alloc_op();
        if !self.change_settings_ready(thread_id) {
            self.change_settings_ops.insert(
                op,
                ChangeSettingsOp {
                    thread_id: thread_id.to_owned(),
                    change,
                    outcome: Some(ChangeSettingsOutcome::Unsent),
                },
            );
            return op;
        }
        self.change_settings_ops.insert(
            op,
            ChangeSettingsOp {
                thread_id: thread_id.to_owned(),
                change,
                outcome: None,
            },
        );
        self.call(
            "thread/loaded/list",
            json!({}),
            RpcKind::ChangeSettingsLoadedList { op },
        );
        op
    }

    /// Returns the completed [`ChangeSettingsOutcome`] for `op`, removing it once settled.
    pub fn take_change_settings_outcome(&mut self, op: OpId) -> Option<ChangeSettingsOutcome> {
        let done = self.change_settings_ops.get(&op).and_then(|c| c.outcome);
        if done.is_some() {
            self.change_settings_ops.remove(&op);
        }
        done
    }

    /// Begins a `steer` (`thread/loaded/list` -> `turn/steer`) workflow.
    pub fn begin_steer<W>(
        &mut self,
        thread_id: &str,
        input: &str,
        client_id: &str,
        writing: W,
    ) -> OpId
    where
        W: FnOnce() + Send + 'static,
    {
        let op = self.alloc_op();
        let Some(turn) = self.turn_id.clone() else {
            self.steer_ops.insert(
                op,
                SteerOp {
                    thread_id: thread_id.to_owned(),
                    expected_turn: String::new(),
                    input: input.to_owned(),
                    client_id: client_id.to_owned(),
                    writing: None,
                    outcome: Some(SteerOutcome::Unsent),
                },
            );
            return op;
        };
        if !self.steer_ready(thread_id, &turn) {
            self.steer_ops.insert(
                op,
                SteerOp {
                    thread_id: thread_id.to_owned(),
                    expected_turn: turn,
                    input: input.to_owned(),
                    client_id: client_id.to_owned(),
                    writing: None,
                    outcome: Some(SteerOutcome::Unsent),
                },
            );
            return op;
        }
        self.steer_ops.insert(
            op,
            SteerOp {
                thread_id: thread_id.to_owned(),
                expected_turn: turn,
                input: input.to_owned(),
                client_id: client_id.to_owned(),
                writing: Some(Box::new(writing)),
                outcome: None,
            },
        );
        self.call(
            "thread/loaded/list",
            json!({}),
            RpcKind::SteerLoadedList { op },
        );
        op
    }

    /// Returns `true` if `thread_id` currently satisfies the pre-check for `steer`.
    #[must_use]
    pub fn can_steer(&self, thread_id: &str) -> bool {
        let Some(ref turn) = self.turn_id else {
            return false;
        };
        self.steer_ready(thread_id, turn)
    }

    /// Returns the completed [`SteerOutcome`] for `op`, removing it once settled.
    pub fn take_steer_outcome(&mut self, op: OpId) -> Option<SteerOutcome> {
        let done = self.steer_ops.get(&op).and_then(|s| s.outcome);
        if done.is_some() {
            self.steer_ops.remove(&op);
        }
        done
    }

    /// Begins a `startTurn` (`thread/loaded/list` -> `turn/start`) workflow.
    pub fn begin_start_turn<F>(
        &mut self,
        thread_id: &str,
        input: &str,
        client_id: &str,
        may_write: F,
        output_schema: Option<Value>,
    ) -> OpId
    where
        F: FnMut() -> bool + Send + 'static,
    {
        let op = self.alloc_op();
        if !self.own_for_start_turn(thread_id) {
            self.start_turn_ops.insert(
                op,
                StartTurnOp {
                    thread_id: thread_id.to_owned(),
                    input: input.to_owned(),
                    client_id: client_id.to_owned(),
                    may_write: Box::new(may_write),
                    output_schema,
                    outcome: Some(StartTurnOutcome::Unsent),
                },
            );
            return op;
        }
        self.start_turn_ops.insert(
            op,
            StartTurnOp {
                thread_id: thread_id.to_owned(),
                input: input.to_owned(),
                client_id: client_id.to_owned(),
                may_write: Box::new(may_write),
                output_schema,
                outcome: None,
            },
        );
        self.call(
            "thread/loaded/list",
            json!({}),
            RpcKind::StartTurnLoadedList { op },
        );
        op
    }

    /// Returns the completed [`StartTurnOutcome`] for `op`, removing it once settled.
    pub fn take_start_turn_outcome(&mut self, op: OpId) -> Option<StartTurnOutcome> {
        let done = self.start_turn_ops.get(&op).and_then(|s| s.outcome);
        if done.is_some() {
            self.start_turn_ops.remove(&op);
        }
        done
    }

    /// Returns the current settlement state of a `ServedTurn.over` waiter:
    /// `None` while pending, `Some(true)` once ended, `Some(false)` if end can no longer be told.
    #[must_use]
    pub fn turn_wait_status(&self, wait_id: TurnWaitId) -> Option<bool> {
        self.turn_ends
            .iter()
            .find(|w| w.wait_id == wait_id)
            .and_then(|w| w.resolved)
    }

    /// Begins a `conversations` query (coalescing concurrent calls).
    pub fn begin_conversations(&mut self) -> OpId {
        let op = self.alloc_op();
        if !self.ready {
            self.conversations_outcomes
                .insert(op, ConversationsOutcome::Unknown);
            return op;
        }
        if let Some(ref mut inflight) = self.conversations_in_flight {
            inflight.waiters.push(op);
            return op;
        }
        self.conversations_in_flight = Some(ConversationsInFlight {
            waiters: vec![op],
            ids: Vec::new(),
            next_index: 0,
            threads: Vec::new(),
        });
        self.call(
            "thread/loaded/list",
            json!({}),
            RpcKind::ConversationsInitialList,
        );
        op
    }

    /// Returns the completed [`ConversationsOutcome`] for `op`, removing it once settled.
    pub fn take_conversations_outcome(&mut self, op: OpId) -> Option<ConversationsOutcome> {
        self.conversations_outcomes.remove(&op)
    }

    /// Simulates a `COMMAND_MS` timeout on a pending RPC `rpc_id` (equivalent to `within()` returning `"unknown"`).
    pub fn on_rpc_timeout(&mut self, rpc_id: u64, hub: &mut ApprovalHub) {
        if let Some(kind) = self.calls.remove(&rpc_id) {
            self.handle_rpc_response(kind, None, hub);
        }
    }

    /// Processes one inbound WebSocket text message from the Codex app server (`Connection.receive`).
    pub fn receive(&mut self, data: &str, hub: &mut ApprovalHub) {
        self.reap_settled_keys();
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return;
        };
        let Some(message) = value.as_object() else {
            return;
        };
        let method = message.get("method").and_then(Value::as_str);
        if let Some(method_str) = method {
            let empty_map = Map::new();
            let params = message
                .get("params")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            if let Some(req_id) = message.get("id") {
                self.handle_request(req_id, method_str, params, hub);
                return;
            }
            self.handle_notification(method_str, params, hub);
            return;
        }

        if let Some(id_u64) = message.get("id").and_then(Value::as_u64) {
            if let Some(kind) = self.calls.remove(&id_u64) {
                self.handle_rpc_response(kind, Some(message), hub);
            }
        }
    }

    /// Closes the connection, releasing all held approvals and failing all pending RPCs/waiters.
    pub fn close(&mut self, hub: &mut ApprovalHub) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.reap_settled_keys();
        for (_, handle) in self.held.drain() {
            hub.release_hold(&handle);
        }
        self.asks.clear();
        self.tell_turn_ends(false, |_| true);
        self.callbacks.on_delta(
            &self.pane_id,
            &ConversationDeltaEvent::Reset {
                reset: true,
                kind: None,
                is_final: None,
            },
        );
        if self.thread.is_some() {
            self.callbacks.on_status_changed(&self.pane_id);
        }
        let pending: Vec<RpcKind> = self.calls.drain().map(|(_, k)| k).collect();
        for kind in pending {
            self.handle_rpc_response(kind, None, hub);
        }
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    fn plan_ready(&self, thread_id: &str) -> bool {
        !self.closed
            && self.thread.as_deref() == Some(thread_id)
            && self.runs == Some(false)
            && self.model.is_some()
    }

    fn change_settings_ready(&self, thread_id: &str) -> bool {
        !self.closed && self.sure && self.thread.as_deref() == Some(thread_id)
    }

    fn steer_ready(&self, thread_id: &str, expected_turn: &str) -> bool {
        !self.closed
            && self.sure
            && self.thread.as_deref() == Some(thread_id)
            && self.turn_id.as_deref() == Some(expected_turn)
            && self.turn == Some(TurnEnd::Running)
            && self.runs != Some(false)
            && self.waits_on_none()
            && self.held.is_empty()
    }

    fn own_for_start_turn(&self, thread_id: &str) -> bool {
        !self.closed && self.sure && self.thread.as_deref() == Some(thread_id)
    }

    fn quiet_for_start_turn(&self, thread_id: &str) -> bool {
        self.waits_on_none()
            || (self.fresh.as_deref() == Some(thread_id) && self.questions().is_empty())
    }

    fn start_turn_ready(&self, thread_id: &str) -> bool {
        self.own_for_start_turn(thread_id)
            && self.runs == Some(false)
            && self.quiet_for_start_turn(thread_id)
            && self.held.is_empty()
    }

    fn is_alone_in_loaded(&self, thread_id: &str, ids: &[Value]) -> bool {
        let has_thread = ids.iter().any(|id| id.as_str() == Some(thread_id));
        if !has_thread {
            return false;
        }
        ids.iter().all(|id| {
            id.as_str() == Some(thread_id)
                || id.as_str().is_some_and(|s| self.subagents.contains(s))
        })
    }

    fn clear_following_if_matches(&mut self, following: &Option<ThreadBinding>) {
        if let Some(f) = following {
            if self.following.as_ref() == Some(f) {
                self.following = None;
            }
        }
    }

    fn subscribe(&mut self, thread_id: &str, following: Option<ThreadBinding>) {
        let already = self.subscribed.contains(thread_id);
        if already && following.is_none() {
            return;
        }
        self.subscribed.insert(thread_id.to_owned());
        let before_settings = self.settings.clone();
        self.call(
            "thread/resume",
            json!({ "threadId": thread_id, "excludeTurns": true }),
            RpcKind::Subscribe {
                thread_id: thread_id.to_owned(),
                already,
                before_settings,
                following,
            },
        );
    }

    fn tell_settings(&mut self, value: &Map<String, Value>, source: SettingsSource) {
        let model = non_blank_str(value.get("model")).or_else(|| self.model.clone());
        let effort_key = match source {
            SettingsSource::Update => "effort",
            SettingsSource::Start | SettingsSource::Resume => "reasoningEffort",
        };
        let effort = non_blank_str(value.get(effort_key));
        let kind = value
            .get("collaborationMode")
            .and_then(Value::as_object)
            .and_then(|m| m.get("mode"))
            .and_then(Value::as_str);
        let plan = match kind {
            Some("plan") => Some(true),
            Some("default") => Some(false),
            _ => None,
        };
        let initial = match source {
            SettingsSource::Start => Some(true),
            SettingsSource::Resume | SettingsSource::Update => None,
        };
        if source == SettingsSource::Update && self.runs == Some(false) && model != self.model {
            self.rerouted = None;
        }
        self.model = model.clone();

        let prev_model = self.settings.as_ref().and_then(|s| s.model.clone());
        let prev_effort = self.settings.as_ref().and_then(|s| s.effort.clone());
        let prev_plan = self.settings.as_ref().and_then(|s| s.plan);
        let prev_initial = self.settings.as_ref().and_then(|s| s.initial);
        if model == prev_model
            && effort == prev_effort
            && plan == prev_plan
            && initial == prev_initial
        {
            return;
        }
        self.settings = if model.is_none() && effort.is_none() && plan.is_none() {
            None
        } else {
            Some(ServedThreadSettings {
                model,
                effort,
                plan,
                initial,
            })
        };
        self.callbacks.on_status_changed(&self.pane_id);
    }

    fn started(&mut self, thread: &Map<String, Value>, announced: bool) {
        let Some(id) = thread.get("id").and_then(Value::as_str) else {
            return;
        };
        let is_subagent = thread
            .get("parentThreadId")
            .and_then(Value::as_str)
            .is_some()
            || thread.get("ephemeral") == Some(&Value::Bool(true));
        if is_subagent {
            self.subagents.insert(id.to_owned());
        } else if announced {
            self.own(id, true);
        } else if self.thread.is_none()
            || (!self.sure
                && thread
                    .get("status")
                    .and_then(Value::as_object)
                    .and_then(|s| s.get("type"))
                    .and_then(Value::as_str)
                    == Some("active"))
        {
            self.own(id, false);
        }
    }

    fn own(&mut self, thread_id: &str, sure: bool) {
        if self.subagents.contains(thread_id) {
            return;
        }
        if self.thread.as_deref() == Some(thread_id) {
            self.sure = self.sure || sure;
            return;
        }
        self.following = None;
        self.thread = Some(thread_id.to_owned());
        self.sure = sure;
        self.turn = None;
        self.turn_id = None;
        self.told_failed_turn = None;
        self.resumed_active = false;
        self.context = None;
        self.rerouted = None;
        self.model = None;
        self.settings = None;
        self.runs = None;
        self.running_turn = None;
        self.tell_turn_ends(false, |_| true);
        self.callbacks.on_delta(
            &self.pane_id,
            &ConversationDeltaEvent::Reset {
                reset: true,
                kind: None,
                is_final: None,
            },
        );
        self.callbacks.on_status_changed(&self.pane_id);
    }

    fn own_turn(&self, thread_id: Option<&str>) -> bool {
        let Some(tid) = thread_id else {
            return false;
        };
        !self.subagents.contains(tid)
            && (self.thread.is_none() || self.thread.as_deref() == Some(tid))
    }

    fn tell_failure(&mut self, turn_id: &str, hub: &ApprovalHub) {
        if self.told_failed_turn.as_deref() == Some(turn_id) {
            return;
        }
        self.told_failed_turn = Some(turn_id.to_owned());
        hub.tell_turn(
            &self.pane_id,
            "codex",
            &TurnEvent::Ended {
                prompt: Some(turn_id.to_owned()),
                failed: Some(true),
                transcript: None,
            },
        );
    }

    fn alloc_turn_wait(&mut self, turn_id: Option<String>, resolved: Option<bool>) -> TurnWaitId {
        if resolved.is_none() {
            if let Some(existing) = self
                .turn_ends
                .iter()
                .find(|w| w.resolved.is_none() && w.turn_id == turn_id)
            {
                return existing.wait_id;
            }
        }
        let wait_id = TurnWaitId(self.next_wait_id);
        self.next_wait_id = self.next_wait_id.saturating_add(1);
        self.turn_ends.push(TurnWaitEntry {
            wait_id,
            turn_id,
            resolved,
        });
        wait_id
    }

    fn tell_turn_ends<F>(&mut self, told: bool, mut predicate: F)
    where
        F: FnMut(Option<&str>) -> bool,
    {
        for wait in &mut self.turn_ends {
            if wait.resolved.is_none() && predicate(wait.turn_id.as_deref()) {
                wait.resolved = Some(told);
            }
        }
    }

    fn thread_runs(&mut self, runs: Option<bool>) {
        self.runs = runs;
        if runs == Some(true) {
            return;
        }
        self.running_turn = None;
        self.tell_turn_ends(true, |id| id.is_none());
    }

    fn finish(&mut self, key: &str) {
        let Some(ask) = self.asks.shift_remove(key) else {
            return;
        };
        let at = self.clock.now_ms();
        if let Ok(mut guard) = self.done.lock() {
            guard.push(DoneQuestion { ask, at });
            if guard.len() > DONE_KEPT {
                let excess = guard.len() - DONE_KEPT;
                guard.drain(0..excess);
            }
        }
    }

    fn handle_request(
        &mut self,
        id: &Value,
        method: &str,
        params: &Map<String, Value>,
        hub: &mut ApprovalHub,
    ) {
        let Ok(key) = serde_json::to_string(id) else {
            return;
        };
        let params_val = Value::Object(params.clone());
        if method == "item/tool/requestUserInput" {
            let matches_thread = params.get("threadId").and_then(Value::as_str)
                == self.thread.as_deref()
                && self.thread.is_some();
            if matches_thread {
                if let Some(ask) = ask_of(&key, &params_val) {
                    self.asks.insert(key, ask);
                }
            }
            return;
        }
        if !is_approval_method(method) || self.held.contains_key(&key) {
            return;
        }
        let Some(card) = codex_card(method, &params_val, Some(&self.changes)) else {
            return;
        };
        let method_owned = method.to_owned();
        let id_owned = id.clone();
        let key_owned = key.clone();
        let outbound = Arc::clone(&self.outbound);
        let settled_keys = Arc::clone(&self.settled_keys);
        let handle = hub.hold(
            &self.pane_id,
            codex_approval_source(),
            card,
            move |decision: Option<ApprovalDecision>| {
                if let Ok(mut guard) = settled_keys.lock() {
                    guard.push(key_owned);
                }
                if let Some(dec) = decision {
                    if let Some(result) = codex_answer(&method_owned, &params_val, dec) {
                        if let Ok(mut out) = outbound.lock() {
                            out.push(json!({ "id": id_owned, "result": Value::Object(result) }));
                        }
                    }
                }
            },
        );
        if let Some(h) = handle {
            self.held.insert(key, h);
        }
    }

    fn handle_notification(
        &mut self,
        method: &str,
        params: &Map<String, Value>,
        hub: &mut ApprovalHub,
    ) {
        let thread_id = params.get("threadId").and_then(Value::as_str);
        match method {
            "thread/started" => {
                let Some(thread) = params.get("thread").and_then(Value::as_object) else {
                    return;
                };
                self.started(thread, true);
                let tid = thread.get("id").and_then(Value::as_str);
                if self.thread.is_some() && tid == self.thread.as_deref() && self.settings.is_none()
                {
                    self.tell_settings(thread, SettingsSource::Start);
                }
                if self.thread.is_some()
                    && tid == self.thread.as_deref()
                    && runs_turn(thread.get("status")) == Some(false)
                    && self.runs.is_none()
                    && self.turn_id.is_none()
                {
                    self.fresh = self.thread.clone();
                    self.thread_runs(Some(false));
                }
            }
            "thread/status/changed" => {
                let status_val = params.get("status");
                if let Some(tid) = thread_id {
                    if self.thread.as_deref() == Some(tid) {
                        self.thread_runs(runs_turn(status_val));
                        if self.runs == Some(false) && !self.resumed.contains(tid) {
                            self.tell_turn_ends(true, |_| true);
                        }
                    }
                }
                let is_active = status_val
                    .and_then(Value::as_object)
                    .and_then(|s| s.get("type"))
                    .and_then(Value::as_str)
                    == Some("active");
                let Some(tid) = thread_id else {
                    return;
                };
                if !is_active {
                    return;
                }
                if self.fresh.as_deref() == Some(tid) {
                    self.fresh = None;
                }
                if self.own_turn(Some(tid)) && self.turn != Some(TurnEnd::Running) {
                    self.turn = Some(TurnEnd::Running);
                }
                self.subscribe(tid, None);
            }
            "turn/started" => {
                let empty = Map::new();
                let turn = params
                    .get("turn")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty);
                if let Some(tid) = thread_id {
                    if let Some(root_turn) = turn.get("rootTurnId").and_then(Value::as_str) {
                        if Some(root_turn) != turn.get("id").and_then(Value::as_str) {
                            self.subagents.insert(tid.to_owned());
                        }
                    }
                }
                let Some(tid) = thread_id else {
                    return;
                };
                if self.subagents.contains(tid) {
                    return;
                }
                self.own(tid, true);
                if self.fresh.as_deref() == Some(tid) {
                    self.fresh = None;
                }
                let before = self.turn_id.clone();
                self.turn = Some(TurnEnd::Running);
                self.runs = Some(true);
                self.turn_id = turn.get("id").and_then(Value::as_str).map(str::to_owned);
                self.running_turn = self.turn_id.clone();
                if let Some(rt) = self.running_turn.clone() {
                    self.tell_turn_ends(true, |wanted| wanted != Some(rt.as_str()));
                }
                if self.turn_id.is_none()
                    || (self.turn_id != before && self.turn_id != self.told_failed_turn)
                {
                    self.told_failed_turn = None;
                    hub.tell_turn(
                        &self.pane_id,
                        "codex",
                        &TurnEvent::Began {
                            prompt: self.turn_id.clone(),
                        },
                    );
                }
                if self
                    .rerouted
                    .as_ref()
                    .is_some_and(|r| Some(r.turn_id.as_str()) != self.turn_id.as_deref())
                {
                    self.rerouted = None;
                    self.callbacks.on_status_changed(&self.pane_id);
                }
                self.callbacks.on_delta(
                    &self.pane_id,
                    &ConversationDeltaEvent::Reset {
                        reset: true,
                        kind: None,
                        is_final: None,
                    },
                );
            }
            "item/agentMessage/delta" => {
                let Some(tid) = thread_id else {
                    return;
                };
                if self.thread.as_deref() != Some(tid) || self.subagents.contains(tid) {
                    return;
                }
                let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
                if delta.is_empty() {
                    return;
                }
                let item_id = params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.callbacks.on_delta(
                    &self.pane_id,
                    &ConversationDeltaEvent::Delta {
                        kind: DeltaKind::Text,
                        delta: delta.to_owned(),
                        item_id,
                    },
                );
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                let Some(tid) = thread_id else {
                    return;
                };
                if self.thread.as_deref() != Some(tid) || self.subagents.contains(tid) {
                    return;
                }
                let delta = params.get("delta").and_then(Value::as_str).unwrap_or("");
                if delta.is_empty() {
                    return;
                }
                let item_id = params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.callbacks.on_delta(
                    &self.pane_id,
                    &ConversationDeltaEvent::Delta {
                        kind: DeltaKind::Thinking,
                        delta: delta.to_owned(),
                        item_id,
                    },
                );
            }
            "thread/settings/updated" => {
                let Some(tid) = thread_id else {
                    return;
                };
                let Some(settings) = params.get("threadSettings").and_then(Value::as_object) else {
                    return;
                };
                if self.thread.as_deref() != Some(tid) {
                    return;
                }
                self.tell_settings(settings, SettingsSource::Update);
            }
            "thread/tokenUsage/updated" => {
                if thread_id != self.thread.as_deref() || self.thread.is_none() {
                    return;
                }
                let params_val = Value::Object(params.clone());
                let Some(ctx) = token_context(&params_val) else {
                    return;
                };
                if self.context.as_ref() == Some(&ctx) {
                    return;
                }
                self.context = Some(ctx);
                self.callbacks.on_status_changed(&self.pane_id);
            }
            "model/rerouted" => {
                if thread_id != self.thread.as_deref() || self.thread.is_none() {
                    return;
                }
                let Some(tid_turn) = params.get("turnId").and_then(Value::as_str) else {
                    return;
                };
                if let Some(ref current_turn) = self.turn_id {
                    if current_turn != tid_turn {
                        return;
                    }
                }
                let Some(to_model) = params.get("toModel").and_then(Value::as_str) else {
                    return;
                };
                if is_js_blank(to_model) {
                    return;
                }
                self.rerouted = Some(Rerouted {
                    turn_id: tid_turn.to_owned(),
                    model: to_model.to_owned(),
                });
                self.callbacks.on_status_changed(&self.pane_id);
            }
            "error" => {
                let Some(tid) = thread_id else {
                    return;
                };
                let has_msg = params
                    .get("error")
                    .and_then(Value::as_object)
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .is_some();
                if self.thread.as_deref() == Some(tid)
                    && self.own_turn(Some(tid))
                    && (self.turn == Some(TurnEnd::Running)
                        || (self.turn.is_none() && self.resumed_active))
                    && params.get("willRetry") == Some(&Value::Bool(false))
                    && has_msg
                {
                    if let Some(err_turn_id) = params.get("turnId").and_then(Value::as_str) {
                        if self.turn_id.is_none() || self.turn_id.as_deref() == Some(err_turn_id) {
                            self.tell_failure(err_turn_id, hub);
                        }
                    }
                }
            }
            "turn/completed" => {
                let empty = Map::new();
                let turn = params
                    .get("turn")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty);
                let id = turn.get("id").and_then(Value::as_str);
                if self.own_turn(thread_id) {
                    self.turn = Some(
                        if turn.get("status").and_then(Value::as_str) == Some("failed") {
                            TurnEnd::Failed
                        } else {
                            TurnEnd::Answered
                        },
                    );
                    if thread_id == self.thread.as_deref() && self.turn == Some(TurnEnd::Failed) {
                        if let Some(id_str) = id {
                            if self.turn_id.is_none() || self.turn_id.as_deref() == Some(id_str) {
                                self.tell_failure(id_str, hub);
                            }
                        }
                    }
                }
                if thread_id.is_some() && thread_id == self.thread.as_deref() {
                    if id.is_none()
                        || self.running_turn.is_none()
                        || self.running_turn.as_deref() == id
                    {
                        self.thread_runs(Some(false));
                    }
                    if let Some(id_str) = id {
                        self.completed.push(id_str.to_owned());
                        if self.completed.len() > COMPLETED_KEPT {
                            let excess = self.completed.len() - COMPLETED_KEPT;
                            self.completed.drain(0..excess);
                        }
                        self.tell_turn_ends(true, |wanted| wanted == Some(id_str));
                    } else {
                        self.tell_turn_ends(false, |_| true);
                    }
                    self.callbacks.on_delta(
                        &self.pane_id,
                        &ConversationDeltaEvent::Reset {
                            reset: true,
                            kind: None,
                            is_final: Some(true),
                        },
                    );
                }
            }
            "item/started" => {
                let empty = Map::new();
                let item = params
                    .get("item")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty);
                if item.get("type").and_then(Value::as_str) == Some("subAgentActivity") {
                    if let Some(agent_tid) = item.get("agentThreadId").and_then(Value::as_str) {
                        if Some(agent_tid) != thread_id {
                            self.subagents.insert(agent_tid.to_owned());
                            if self.thread.as_deref() == Some(agent_tid) {
                                if let Some(parent_tid) = thread_id {
                                    self.own(parent_tid, true);
                                    self.turn = Some(TurnEnd::Running);
                                }
                            }
                        }
                    }
                }
                if item.get("type").and_then(Value::as_str) != Some("fileChange") {
                    return;
                }
                let Some(item_id) = item.get("id").and_then(Value::as_str) else {
                    return;
                };
                let Some(changes_arr) = item.get("changes").and_then(Value::as_array) else {
                    return;
                };
                let mut edits = Vec::new();
                for change in changes_arr {
                    let Some(obj) = change.as_object() else {
                        continue;
                    };
                    let Some(path) = obj.get("path").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(diff) = obj.get("diff").and_then(Value::as_str) else {
                        continue;
                    };
                    let kind_obj = obj.get("kind").and_then(Value::as_object);
                    let kind = kind_obj
                        .and_then(|k| k.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or("update")
                        .to_owned();
                    let move_path = kind_obj
                        .and_then(|k| k.get("move_path"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    edits.push(FileChange {
                        path: path.to_owned(),
                        kind,
                        diff: diff.to_owned(),
                        move_path,
                    });
                }
                self.changes.insert(item_id.to_owned(), edits);
            }
            "item/completed" => {
                if let Some(item_id) = params
                    .get("item")
                    .and_then(Value::as_object)
                    .and_then(|i| i.get("id"))
                    .and_then(Value::as_str)
                {
                    self.changes.remove(item_id);
                }
            }
            "serverRequest/resolved" => {
                let req_id = params.get("requestId").unwrap_or(&Value::Null);
                if let Ok(key) = serde_json::to_string(req_id) {
                    if let Some(handle) = self.held.remove(&key) {
                        hub.release_hold(&handle);
                    }
                    self.finish(&key);
                }
            }
            _ => {}
        }
    }

    fn handle_rpc_response(
        &mut self,
        kind: RpcKind,
        message: Option<&Map<String, Value>>,
        hub: &mut ApprovalHub,
    ) {
        match kind {
            RpcKind::Initialize => {
                let Some(msg) = message else {
                    self.close(hub);
                    return;
                };
                let agent = msg
                    .get("result")
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("userAgent"))
                    .and_then(Value::as_str);
                let version = agent.and_then(parse_user_agent_version);
                let supported = version.as_deref().is_some_and(supports_codex_server);
                if !supported {
                    if let Some(ref ver) = version {
                        let warning = outside_version_warning(ver);
                        self.callbacks.on_outside_version(ver, &warning);
                    }
                    self.close(hub);
                    return;
                }
                self.send(json!({ "method": "initialized" }));
                self.call("thread/loaded/list", json!({}), RpcKind::InitialLoadedList);
            }
            RpcKind::InitialLoadedList => {
                let Some(msg) = message else {
                    return;
                };
                let ids: Vec<String> = msg
                    .get("result")
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("data"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                for id in ids {
                    self.subscribe(&id, None);
                }
                self.ready = true;
            }
            RpcKind::Subscribe {
                thread_id,
                already,
                before_settings,
                following,
            } => {
                let failed = message.is_none_or(|m| m.contains_key("error"));
                if failed {
                    if !already && !self.resumed.contains(&thread_id) {
                        self.subscribed.remove(&thread_id);
                    }
                    self.clear_following_if_matches(&following);
                    return;
                }
                self.subscribed.insert(thread_id.clone());
                let followed = self.resumed.contains(&thread_id);
                self.resumed.insert(thread_id.clone());
                let result = message
                    .and_then(|m| m.get("result"))
                    .and_then(Value::as_object);
                let thread = result
                    .and_then(|r| r.get("thread"))
                    .and_then(Value::as_object);
                let Some(result_obj) = result else {
                    self.clear_following_if_matches(&following);
                    return;
                };
                let Some(thread_obj) = thread else {
                    self.clear_following_if_matches(&following);
                    return;
                };
                if thread_obj.get("id").and_then(Value::as_str) != Some(thread_id.as_str()) {
                    self.clear_following_if_matches(&following);
                    return;
                }
                if let Some(ref f) = following {
                    if self.following.as_ref() != Some(f)
                        && self.thread.as_deref() != Some(thread_id.as_str())
                    {
                        return;
                    }
                }
                self.started(thread_obj, following.is_some());
                if self.thread.as_deref() == Some(thread_id.as_str()) {
                    self.thread_runs(runs_turn(thread_obj.get("status")));
                    if !followed && self.runs == Some(false) {
                        self.tell_turn_ends(true, |_| true);
                    }
                    self.resumed_active = self.runs == Some(true);
                    let should_seed = self.settings == before_settings
                        || self.settings.is_none()
                        || self
                            .settings
                            .as_ref()
                            .is_some_and(|s| s.initial == Some(true));
                    if should_seed {
                        self.tell_settings(result_obj, SettingsSource::Resume);
                    }
                }
                self.clear_following_if_matches(&following);
            }
            RpcKind::ObserveLoadedList { following } => {
                if self.following.as_ref() != Some(&following) {
                    return;
                }
                let included = message
                    .and_then(|m| m.get("result"))
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("data"))
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|v| v.as_str() == Some(following.thread_id.as_str()))
                    });
                if included {
                    let tid = following.thread_id.clone();
                    self.subscribe(&tid, Some(following));
                } else {
                    self.following = None;
                }
            }
            RpcKind::PlanModes { op } => {
                if let Some(p) = self.plan_ops.get_mut(&op) {
                    p.modes_done = true;
                    if let Some(plan) = message
                        .and_then(|m| m.get("result"))
                        .and_then(Value::as_object)
                        .and_then(|r| r.get("data"))
                        .and_then(Value::as_array)
                        .and_then(|arr| {
                            arr.iter().find(|entry| {
                                entry
                                    .as_object()
                                    .and_then(|o| o.get("mode"))
                                    .and_then(Value::as_str)
                                    == Some("plan")
                            })
                        })
                        .and_then(Value::as_object)
                    {
                        p.plan_found = true;
                        p.plan_effort = non_blank_str(plan.get("reasoning_effort"));
                    }
                }
                self.advance_plan_after_lookups(op);
            }
            RpcKind::PlanConfig { op } => {
                if let Some(p) = self.plan_ops.get_mut(&op) {
                    p.config_done = true;
                    if let Some(cfg) = message
                        .and_then(|m| m.get("result"))
                        .and_then(Value::as_object)
                        .and_then(|r| r.get("config"))
                        .and_then(Value::as_object)
                    {
                        p.config_ok = true;
                        p.config_effort = non_blank_str(cfg.get("plan_mode_reasoning_effort"));
                    }
                }
                self.advance_plan_after_lookups(op);
            }
            RpcKind::PlanLoadedList { op } => {
                let ids = message
                    .and_then(|m| m.get("result"))
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("data"))
                    .and_then(Value::as_array);
                let Some(thread_id) = self.plan_ops.get(&op).map(|p| p.thread_id.clone()) else {
                    return;
                };
                let alone = ids.is_some_and(|arr| self.is_alone_in_loaded(&thread_id, arr));
                let ready = self.plan_ready(&thread_id);
                let may_write = self.plan_ops.get_mut(&op).is_some_and(|p| (p.may_write)());
                if !alone || !ready || !may_write {
                    if let Some(p) = self.plan_ops.get_mut(&op) {
                        p.outcome = Some(PlanOutcome::Unsent);
                    }
                    return;
                }
                let effort = self
                    .plan_ops
                    .get(&op)
                    .and_then(|p| p.config_effort.clone().or_else(|| p.plan_effort.clone()));
                let model = self.model.clone();
                self.call(
                    "thread/settings/update",
                    json!({
                        "threadId": thread_id,
                        "collaborationMode": {
                            "mode": "plan",
                            "settings": {
                                "model": model,
                                "reasoning_effort": effort,
                                "developer_instructions": Value::Null,
                            }
                        }
                    }),
                    RpcKind::PlanUpdate { op },
                );
            }
            RpcKind::PlanUpdate { op } => {
                if let Some(p) = self.plan_ops.get_mut(&op) {
                    p.outcome = Some(match message {
                        None => PlanOutcome::Unknown,
                        Some(msg) if msg.contains_key("error") => PlanOutcome::Unsent,
                        Some(_) => PlanOutcome::Applied,
                    });
                }
            }
            RpcKind::ModelListPage { page } => {
                let parsed = message.and_then(|m| m.get("result")).and_then(model_page);
                let Some(read) = parsed else {
                    self.models_in_flight = None;
                    let waiters = std::mem::take(&mut self.model_waiters);
                    for op in waiters {
                        if let Some(ms) = self.model_state_ops.get_mut(&op) {
                            ms.models_done = true;
                        }
                        self.try_finish_model_state(op);
                    }
                    return;
                };
                if let Some(ref mut acc) = self.models_in_flight {
                    acc.extend(read.models);
                }
                if let Some(cursor) = read.next {
                    if page + 1 < MODEL_PAGES {
                        self.call(
                            "model/list",
                            json!({ "cursor": cursor }),
                            RpcKind::ModelListPage { page: page + 1 },
                        );
                    } else {
                        self.models_in_flight = None;
                        let waiters = std::mem::take(&mut self.model_waiters);
                        for op in waiters {
                            if let Some(ms) = self.model_state_ops.get_mut(&op) {
                                ms.models_done = true;
                            }
                            self.try_finish_model_state(op);
                        }
                    }
                } else {
                    self.cached_models = self.models_in_flight.take();
                    let waiters = std::mem::take(&mut self.model_waiters);
                    for op in waiters {
                        if let Some(ms) = self.model_state_ops.get_mut(&op) {
                            ms.models_done = true;
                        }
                        self.try_finish_model_state(op);
                    }
                }
            }
            RpcKind::ReadSettings {
                thread_id,
                before_settings,
                for_model_state,
                for_change_settings,
            } => {
                if let Some(thread) = message
                    .and_then(|m| m.get("result"))
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("thread"))
                    .and_then(Value::as_object)
                {
                    if thread.get("id").and_then(Value::as_str) == Some(thread_id.as_str())
                        && self.thread.as_deref() == Some(thread_id.as_str())
                        && self.settings == before_settings
                    {
                        let plan = self.settings.as_ref().and_then(|s| s.plan);
                        let mut snap = Map::new();
                        if let Some(m) = thread.get("model") {
                            snap.insert("model".to_owned(), m.clone());
                        }
                        if let Some(e) = thread.get("reasoningEffort") {
                            snap.insert("effort".to_owned(), e.clone());
                        }
                        if let Some(is_plan) = plan {
                            snap.insert(
                                "collaborationMode".to_owned(),
                                json!({ "mode": if is_plan { "plan" } else { "default" } }),
                            );
                        }
                        self.tell_settings(&snap, SettingsSource::Update);
                    }
                }
                if let Some(op) = for_model_state {
                    if let Some(ms) = self.model_state_ops.get_mut(&op) {
                        ms.read_done = true;
                    }
                    self.try_finish_model_state(op);
                }
                if let Some(op) = for_change_settings {
                    if let Some(cs) = self.change_settings_ops.get_mut(&op) {
                        cs.outcome = Some(ChangeSettingsOutcome::Applied);
                    }
                }
            }
            RpcKind::ChangeSettingsLoadedList { op } => {
                let Some((thread_id, change)) = self
                    .change_settings_ops
                    .get(&op)
                    .map(|c| (c.thread_id.clone(), c.change.clone()))
                else {
                    return;
                };
                let result = message
                    .and_then(|m| m.get("result"))
                    .and_then(Value::as_object);
                let next_is_null = result
                    .and_then(|r| r.get("nextCursor"))
                    .is_none_or(Value::is_null);
                let ids = result.and_then(|r| r.get("data")).and_then(Value::as_array);
                let alone =
                    next_is_null && ids.is_some_and(|arr| self.is_alone_in_loaded(&thread_id, arr));
                if !alone || !self.change_settings_ready(&thread_id) {
                    if let Some(cs) = self.change_settings_ops.get_mut(&op) {
                        cs.outcome = Some(ChangeSettingsOutcome::Unsent);
                    }
                    return;
                }
                let mut params = Map::new();
                params.insert("threadId".to_owned(), json!(thread_id));
                match change {
                    ModelChangeTarget::Model { model } => {
                        params.insert("model".to_owned(), json!(model));
                    }
                    ModelChangeTarget::Effort { effort } => {
                        params.insert("effort".to_owned(), json!(effort));
                    }
                }
                self.call(
                    "thread/settings/update",
                    Value::Object(params),
                    RpcKind::ChangeSettingsUpdate { op },
                );
            }
            RpcKind::ChangeSettingsUpdate { op } => {
                let Some(thread_id) = self
                    .change_settings_ops
                    .get(&op)
                    .map(|c| c.thread_id.clone())
                else {
                    return;
                };
                match message {
                    None => {
                        if let Some(cs) = self.change_settings_ops.get_mut(&op) {
                            cs.outcome = Some(ChangeSettingsOutcome::Unknown);
                        }
                    }
                    Some(msg) if msg.contains_key("error") => {
                        if let Some(cs) = self.change_settings_ops.get_mut(&op) {
                            cs.outcome = Some(ChangeSettingsOutcome::Refused);
                        }
                    }
                    Some(_) => {
                        let before = self.settings.clone();
                        self.call(
                            "thread/read",
                            json!({ "threadId": thread_id, "includeTurns": false }),
                            RpcKind::ReadSettings {
                                thread_id,
                                before_settings: before,
                                for_model_state: None,
                                for_change_settings: Some(op),
                            },
                        );
                    }
                }
            }
            RpcKind::SteerLoadedList { op } => {
                let Some((thread_id, expected_turn, input, client_id)) =
                    self.steer_ops.get(&op).map(|s| {
                        (
                            s.thread_id.clone(),
                            s.expected_turn.clone(),
                            s.input.clone(),
                            s.client_id.clone(),
                        )
                    })
                else {
                    return;
                };
                let result = message
                    .and_then(|m| m.get("result"))
                    .and_then(Value::as_object);
                let next_is_strict_null =
                    result.and_then(|r| r.get("nextCursor")) == Some(&Value::Null);
                let ids = result.and_then(|r| r.get("data")).and_then(Value::as_array);
                let alone = next_is_strict_null
                    && ids.is_some_and(|arr| self.is_alone_in_loaded(&thread_id, arr));
                if !alone || self.thread.as_deref() != Some(thread_id.as_str()) || self.closed {
                    if let Some(s) = self.steer_ops.get_mut(&op) {
                        s.outcome = Some(SteerOutcome::Changed);
                    }
                    return;
                }
                if !self.steer_ready(&thread_id, &expected_turn) {
                    if let Some(s) = self.steer_ops.get_mut(&op) {
                        s.outcome = Some(SteerOutcome::Unsent);
                    }
                    return;
                }
                if let Some(s) = self.steer_ops.get_mut(&op) {
                    if let Some(writing) = s.writing.take() {
                        writing();
                    }
                }
                self.call(
                    "turn/steer",
                    json!({
                        "threadId": thread_id,
                        "expectedTurnId": expected_turn,
                        "clientUserMessageId": client_id,
                        "input": [{ "type": "text", "text": input, "text_elements": [] }],
                    }),
                    RpcKind::SteerSend { op },
                );
            }
            RpcKind::SteerSend { op } => {
                let Some(expected_turn) = self.steer_ops.get(&op).map(|s| s.expected_turn.clone())
                else {
                    return;
                };
                let accepted = message.is_some_and(|m| {
                    !m.contains_key("error")
                        && m.get("result")
                            .and_then(Value::as_object)
                            .and_then(|r| r.get("turnId"))
                            .and_then(Value::as_str)
                            == Some(expected_turn.as_str())
                });
                if let Some(s) = self.steer_ops.get_mut(&op) {
                    s.outcome = Some(if accepted {
                        SteerOutcome::Accepted
                    } else {
                        SteerOutcome::Unknown
                    });
                }
            }
            RpcKind::StartTurnLoadedList { op } => {
                let Some((thread_id, input, client_id, output_schema)) =
                    self.start_turn_ops.get(&op).map(|s| {
                        (
                            s.thread_id.clone(),
                            s.input.clone(),
                            s.client_id.clone(),
                            s.output_schema.clone(),
                        )
                    })
                else {
                    return;
                };
                let result = message
                    .and_then(|m| m.get("result"))
                    .and_then(Value::as_object);
                let next_is_strict_null =
                    result.and_then(|r| r.get("nextCursor")) == Some(&Value::Null);
                let ids = result.and_then(|r| r.get("data")).and_then(Value::as_array);
                let alone = next_is_strict_null
                    && ids.is_some_and(|arr| self.is_alone_in_loaded(&thread_id, arr));
                if !alone {
                    if let Some(s) = self.start_turn_ops.get_mut(&op) {
                        s.outcome = Some(StartTurnOutcome::Unsent);
                    }
                    return;
                }
                if !self.start_turn_ready(&thread_id) {
                    let outcome = if self.own_for_start_turn(&thread_id) && self.runs == Some(true)
                    {
                        let wait_id = self.alloc_turn_wait(self.running_turn.clone(), None);
                        StartTurnOutcome::Running { wait_id }
                    } else {
                        StartTurnOutcome::Unsent
                    };
                    if let Some(s) = self.start_turn_ops.get_mut(&op) {
                        s.outcome = Some(outcome);
                    }
                    return;
                }
                let may_write = self
                    .start_turn_ops
                    .get_mut(&op)
                    .is_some_and(|s| (s.may_write)());
                if !may_write {
                    if let Some(s) = self.start_turn_ops.get_mut(&op) {
                        s.outcome = Some(StartTurnOutcome::Unsent);
                    }
                    return;
                }
                self.fresh = None;
                let mut params = Map::new();
                params.insert("threadId".to_owned(), json!(thread_id));
                params.insert("clientUserMessageId".to_owned(), json!(client_id));
                params.insert(
                    "input".to_owned(),
                    json!([{ "type": "text", "text": input, "text_elements": [] }]),
                );
                if let Some(schema) = output_schema {
                    params.insert("outputSchema".to_owned(), schema);
                }
                self.call(
                    "turn/start",
                    Value::Object(params),
                    RpcKind::StartTurnSend { op },
                );
            }
            RpcKind::StartTurnSend { op } => {
                let Some(thread_id) = self.start_turn_ops.get(&op).map(|s| s.thread_id.clone())
                else {
                    return;
                };
                let turn_id = message
                    .and_then(|m| m.get("result"))
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("turn"))
                    .and_then(Value::as_object)
                    .and_then(|t| t.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let Some(tid) = turn_id else {
                    if let Some(s) = self.start_turn_ops.get_mut(&op) {
                        s.outcome = Some(StartTurnOutcome::Unknown);
                    }
                    return;
                };
                let outcome = if self.closed || self.thread.as_deref() != Some(thread_id.as_str()) {
                    let wait_id = self.alloc_turn_wait(Some(tid), Some(false));
                    StartTurnOutcome::Started { wait_id }
                } else if self.completed.iter().any(|c| c == &tid)
                    || self
                        .running_turn
                        .as_deref()
                        .is_some_and(|rt| rt != tid.as_str())
                {
                    let wait_id = self.alloc_turn_wait(Some(tid), Some(true));
                    StartTurnOutcome::Started { wait_id }
                } else {
                    self.runs = Some(true);
                    self.running_turn = Some(tid.clone());
                    let wait_id = self.alloc_turn_wait(Some(tid), None);
                    StartTurnOutcome::Started { wait_id }
                };
                if let Some(s) = self.start_turn_ops.get_mut(&op) {
                    s.outcome = Some(outcome);
                }
            }
            RpcKind::ConversationsInitialList => {
                let Some(ids) = parse_strict_loaded_ids(message) else {
                    self.finish_conversations(ConversationsOutcome::Unknown);
                    return;
                };
                if let Some(ref mut inflight) = self.conversations_in_flight {
                    inflight.ids = ids;
                    inflight.next_index = 0;
                }
                self.advance_conversations_reads();
            }
            RpcKind::ConversationsThreadRead { thread_id } => {
                let thread = message
                    .and_then(|m| m.get("result"))
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("thread"))
                    .and_then(Value::as_object);
                let Some(thread_obj) = thread else {
                    self.finish_conversations(ConversationsOutcome::Unknown);
                    return;
                };
                if thread_obj.get("id").and_then(Value::as_str) != Some(thread_id.as_str()) {
                    self.finish_conversations(ConversationsOutcome::Unknown);
                    return;
                }
                let is_subagent = thread_obj
                    .get("parentThreadId")
                    .and_then(Value::as_str)
                    .is_some()
                    || thread_obj.get("ephemeral") == Some(&Value::Bool(true));
                if is_subagent {
                    self.subagents.insert(thread_id);
                } else {
                    let path = non_blank_str(thread_obj.get("path"));
                    let running = thread_obj
                        .get("status")
                        .and_then(Value::as_object)
                        .and_then(|s| s.get("type"))
                        .and_then(Value::as_str)
                        == Some("active");
                    if let Some(ref mut inflight) = self.conversations_in_flight {
                        inflight.threads.push(ServedConversation {
                            thread_id,
                            path,
                            running,
                        });
                    }
                }
                self.advance_conversations_reads();
            }
            RpcKind::ConversationsVerifyList => {
                let Some(again) = parse_strict_loaded_ids(message) else {
                    self.finish_conversations(ConversationsOutcome::Unknown);
                    return;
                };
                let matches = !self.closed
                    && self
                        .conversations_in_flight
                        .as_ref()
                        .is_some_and(|inf| inf.ids == again);
                if matches {
                    let threads = self
                        .conversations_in_flight
                        .as_mut()
                        .map(|inf| std::mem::take(&mut inf.threads))
                        .unwrap_or_default();
                    self.finish_conversations(ConversationsOutcome::Threads { threads });
                } else {
                    self.finish_conversations(ConversationsOutcome::Unknown);
                }
            }
        }
    }

    fn advance_plan_after_lookups(&mut self, op: OpId) {
        let ready_to_check = self
            .plan_ops
            .get(&op)
            .is_some_and(|p| p.modes_done && p.config_done && p.outcome.is_none());
        if !ready_to_check {
            return;
        }
        let Some((thread_id, ok)) = self
            .plan_ops
            .get(&op)
            .map(|p| (p.thread_id.clone(), p.plan_found && p.config_ok))
        else {
            return;
        };
        if !ok || !self.plan_ready(&thread_id) {
            if let Some(p) = self.plan_ops.get_mut(&op) {
                p.outcome = Some(PlanOutcome::Unsent);
            }
            return;
        }
        self.call(
            "thread/loaded/list",
            json!({}),
            RpcKind::PlanLoadedList { op },
        );
    }

    fn try_finish_model_state(&mut self, op: OpId) {
        let both_done = self
            .model_state_ops
            .get(&op)
            .is_some_and(|ms| ms.models_done && ms.read_done && ms.result.is_none());
        if !both_done {
            return;
        }
        let state = if self.closed || self.thread.is_none() {
            None
        } else if let Some(ref models) = self.cached_models {
            let current_model = self
                .settings
                .as_ref()
                .and_then(|s| s.model.clone())
                .or_else(|| self.model.clone());
            let efforts = models
                .iter()
                .find(|entry| Some(entry.id.as_str()) == current_model.as_deref())
                .map(|entry| {
                    entry
                        .efforts
                        .iter()
                        .map(|e| PaneModelEffort {
                            id: e.id.clone(),
                            label: e.label.clone(),
                            default: e.default,
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(PaneModelState {
                via: PaneModelVia::Codex,
                models: models
                    .iter()
                    .map(|m| PaneModelChoice {
                        id: m.id.clone(),
                        label: m.label.clone(),
                    })
                    .collect(),
                efforts,
                current: PaneModelSelection {
                    model: current_model,
                    effort: self.settings.as_ref().and_then(|s| s.effort.clone()),
                },
            })
        } else {
            None
        };
        if let Some(ms) = self.model_state_ops.get_mut(&op) {
            ms.result = Some(state);
        }
    }

    fn advance_conversations_reads(&mut self) {
        let next_tid = {
            let Some(ref mut inflight) = self.conversations_in_flight else {
                return;
            };
            let mut found = None;
            while inflight.next_index < inflight.ids.len() {
                let tid = inflight.ids[inflight.next_index].clone();
                inflight.next_index += 1;
                if !self.subagents.contains(&tid) {
                    found = Some(tid);
                    break;
                }
            }
            found
        };
        if let Some(tid) = next_tid {
            self.call(
                "thread/read",
                json!({ "threadId": tid, "includeTurns": false }),
                RpcKind::ConversationsThreadRead { thread_id: tid },
            );
        } else {
            self.call(
                "thread/loaded/list",
                json!({}),
                RpcKind::ConversationsVerifyList,
            );
        }
    }

    fn finish_conversations(&mut self, outcome: ConversationsOutcome) {
        if let Some(inflight) = self.conversations_in_flight.take() {
            for op in inflight.waiters {
                self.conversations_outcomes.insert(op, outcome.clone());
            }
        }
    }
}

fn parse_strict_loaded_ids(message: Option<&Map<String, Value>>) -> Option<Vec<String>> {
    let result = message?.get("result")?.as_object()?;
    if result.get("nextCursor") != Some(&Value::Null) {
        return None;
    }
    let arr = result.get("data")?.as_array()?;
    let mut ids = Vec::with_capacity(arr.len());
    for item in arr {
        ids.push(item.as_str()?.to_owned());
    }
    Some(ids)
}
