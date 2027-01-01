//! ACP keeper client JSON-RPC session state machine (`server/acp/client.ts`).
//!
//! All network/socket I/O, keeper process liveness checks, and timers are injected via
//! [`KeeperTransport`], [`KeeperLiveness`], and [`Clock`].

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::acp::messages::{
    AcpApproval, AcpTurn, AnnouncedToolCall, Message, ParsedLine, Row, build_approval, parse_line,
    record, text,
};
use crate::acp::questions::{
    CurrentQuestion, KeeperQuestions, QuestionInput, QuestionOutcome, QuestionReply,
    QuestionResponseStep,
};
use crate::clock::Clock;
use crate::error::AcpError;

/// Maximum recent tool calls remembered per session for permission-request enrichment.
pub const TOOL_CALLS_KEPT: usize = 256;

/// Reconnect backoff schedule in milliseconds.
pub const BACKOFF_MS: [i64; 6] = [100, 250, 500, 1_000, 2_000, 5_000];

/// Delivery receipt timeout for `submit` (5 s).
pub const SUBMIT_RECEIPT_TIMEOUT_MS: i64 = 5_000;

/// Answer reservation timeout (10 s).
pub const ANSWER_TIMEOUT_MS: i64 = 10_000;

/// Identifier of an in-flight JSON-RPC request or submit call.
pub type RequestId = u64;

/// Identifier of a pending `ready()` waiter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReadyHandle(pub u64);

/// Identifier of a pending permission/question answer reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AnswerHandle(pub u64);

/// Outcome of answering a permission request or elicitation question (`AnswerOutcome` in TS).
pub use ovis_acp_protocol::AnswerOutcome;

/// High-level ACP client status (`status` getter in TS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AcpStatus {
    Working,
    Blocked,
    Idle,
    Done,
    Unknown,
}

/// Active keeper mode (`mode` field in TS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AcpMode {
    Acp,
    Terminal,
    Switching,
}

/// Session-level error reported on initialize/session open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionError {
    pub code: i64,
    pub message: String,
}

/// Usage cost reported by an agent `usage_update`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageCost {
    pub amount: f64,
    pub currency: String,
}

/// Token and cost usage for the current turn.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Usage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<UsageCost>,
}

/// Opening permission selection captured when a session is first published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitialPermissions {
    pub mode: Option<String>,
    pub allow_all: Option<bool>,
}

/// Live streaming delta event emitted by [`KeeperClient`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ConversationDeltaEvent {
    Delta {
        kind: String,
        delta: String,
    },
    Reset {
        reset: bool,
        #[serde(rename = "final", skip_serializing_if = "Option::is_none")]
        final_turn: Option<bool>,
    },
}

/// A plan step tracked from `session/update` (`sessionUpdate == "plan"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub label: String,
    pub status: String,
}

/// Prompt input accepted by [`KeeperClient::start_submit`].
#[derive(Debug, Clone, PartialEq)]
pub enum PromptInput {
    Text(String),
    Blocks(Vec<Value>),
}

/// Options for constructing a [`KeeperClient`].
#[derive(Debug, Clone, Default)]
pub struct KeeperClientOptions {
    pub question_harness: Option<String>,
}

/// Injectable transport trait for ACP keeper socket communication.
pub trait KeeperTransport {
    /// Opens a new connection to `socket_path` and returns its handle ID.
    ///
    /// # Errors
    /// Returns [`AcpError::Transport`] if the connection cannot be initiated.
    fn connect(&mut self, socket_path: &str) -> Result<u64, AcpError>;

    /// Writes a single NDJSON line (already terminated with `\n`) to `conn_id`.
    ///
    /// # Errors
    /// Returns [`AcpError::Transport`] if writing fails.
    fn write_line(&mut self, conn_id: u64, line: &str) -> Result<(), AcpError>;

    /// Gracefully ends `conn_id` (flushing pending outbound writes).
    fn end(&mut self, conn_id: u64);

    /// Immediately destroys `conn_id`.
    fn destroy(&mut self, conn_id: u64);
}

/// Injectable liveness check replacing `keeperRunning(root)` filesystem/PID inspection.
pub trait KeeperLiveness {
    /// Returns `true` if the keeper process for `root` is still running.
    fn is_keeper_running(&self, root: &str) -> bool;
}

#[derive(Debug, Clone, Default)]
struct HistorySlice {
    session: Option<String>,
    plan: Option<Vec<PlanStep>>,
}

#[derive(Debug, Default)]
struct HistoryState {
    active: HistorySlice,
    loading: Option<HistorySlice>,
    incomplete: bool,
}

impl HistoryState {
    fn session(&self) -> Option<&str> {
        self.loading
            .as_ref()
            .unwrap_or(&self.active)
            .session
            .as_deref()
    }

    fn plan(&self) -> Option<&[PlanStep]> {
        self.active.plan.as_deref()
    }

    fn observe(&mut self, row: &Row, message: Option<&Message>) {
        let Some(msg) = message else {
            if self.loading.is_some() {
                self.incomplete = true;
            }
            return;
        };
        if row.dir == "keeper" && msg.method.as_deref() == Some("_keeper/oversize") {
            if self.loading.is_some() {
                self.incomplete = true;
            }
            return;
        }
        let params = msg.params.as_ref();
        if row.dir == "keeper"
            && msg.method.as_deref() == Some("_keeper/mode")
            && params.and_then(|p| text(p.get("mode"))) == Some("acp")
        {
            match params.and_then(|p| text(p.get("phase"))) {
                Some("start") => {
                    let sess = params
                        .and_then(|p| text(p.get("sessionId")))
                        .map(str::to_owned)
                        .or_else(|| self.active.session.clone());
                    self.loading = Some(HistorySlice {
                        session: sess,
                        plan: None,
                    });
                    self.incomplete = false;
                }
                Some("ready" | "failed") if self.loading.is_some() => {
                    let failed = params.and_then(|p| text(p.get("phase"))) == Some("failed");
                    if let Some(loaded) = self.loading.take()
                        && !failed
                        && !self.incomplete
                    {
                        self.active = loaded;
                    }
                }
                _ => {}
            }
            return;
        }

        let is_session_change = (row.dir == "keeper"
            && msg.method.as_deref() == Some("_keeper/session"))
            || (row.dir == "to-agent"
                && msg.method.as_deref() == Some("session/load")
                && msg
                    .id
                    .as_ref()
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.starts_with("keeper-")));
        if is_session_change {
            let sess = params
                .and_then(|p| text(p.get("sessionId")))
                .map(str::to_owned);
            let current = self
                .loading
                .as_ref()
                .unwrap_or(&self.active)
                .session
                .clone();
            if sess != current {
                let fresh = HistorySlice {
                    session: sess,
                    plan: None,
                };
                if self.loading.is_some() {
                    self.loading = Some(fresh);
                } else {
                    self.active = fresh;
                }
            }
            return;
        }

        let state = self.loading.as_mut().unwrap_or(&mut self.active);
        let Some(active_sess) = state.session.as_deref() else {
            return;
        };
        if params.and_then(|p| text(p.get("sessionId"))) != Some(active_sess) {
            return;
        }
        if row.dir == "from-agent"
            && msg.method.as_deref() == Some("session/update")
            && let Some(update) = params.and_then(|p| record(p.get("update")))
            && text(update.get("sessionUpdate")) == Some("plan")
            && let Some(entries) = update.get("entries").and_then(Value::as_array)
        {
            let mut steps = Vec::new();
            for (i, entry) in entries.iter().enumerate() {
                if let Some(obj) = entry.as_object()
                    && let Some(content) = text(obj.get("content"))
                    && let Some(status) = text(obj.get("status"))
                    && matches!(status, "completed" | "pending" | "in_progress")
                {
                    steps.push(PlanStep {
                        id: (i + 1).to_string(),
                        label: content.to_owned(),
                        status: status.to_owned(),
                    });
                }
            }
            state.plan = Some(steps);
        }
    }
}

#[derive(Debug, Clone)]
enum ReservationKind {
    Approval {
        asked_seq: u64,
        option_id: String,
    },
    Question {
        reply: QuestionReply,
        expected_mode: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct AnswerReservation {
    handle: AnswerHandle,
    option_id: Option<String>,
    by: Option<String>,
    expires_at: i64,
    kind: ReservationKind,
}

#[derive(Debug, Clone)]
struct PendingSubmit {
    expires_at: i64,
}

fn is_valid_currency(s: &str) -> bool {
    s.len() == 3 && s.bytes().all(|b| b.is_ascii_uppercase())
}

fn as_safe_non_neg_u64(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    if let Some(u) = v.as_u64()
        && u < (1u64 << 53)
    {
        return Some(u);
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f >= 0.0
        && f.fract() == 0.0
        && f <= ((1u64 << 53) - 1) as f64
    {
        return Some(f as u64);
    }
    None
}

/// Deterministic ACP keeper client session state machine (`KeeperClient` in TS).
pub struct KeeperClient<T: KeeperTransport, L: KeeperLiveness> {
    root: String,
    options: KeeperClientOptions,
    transport: T,
    liveness: L,

    history: HistoryState,
    pub session: Option<String>,
    pub hold_generation: Option<i64>,
    pub session_error: Option<SessionError>,
    pub turn_sequence: u64,
    pub usage: Option<Usage>,
    pub model: Option<String>,
    pub config_options: Option<Vec<Value>>,
    pub available_models: Option<Vec<Value>>,
    pub session_mode: Option<String>,
    pub allow_all: Option<bool>,
    opened_in: Option<InitialPermissions>,
    opening: Option<Value>,
    initializing: Option<Value>,
    offered_prompt_content: Vec<String>,
    pub turn: Option<AcpTurn>,
    pub agent_gone: bool,
    pub malformed_rows: u64,
    mode: AcpMode,
    pub keeper_gone: bool,

    last_seq: u64,
    client_id: Option<u64>,
    active_conn: Option<u64>,
    conn_connected: bool,
    buffer: String,
    closed: bool,
    attempt: usize,
    retry_at: Option<i64>,

    approvals: IndexMap<String, AcpApproval>,
    tool_calls: IndexMap<String, AnnouncedToolCall>,
    pub questions: KeeperQuestions,
    prompts: HashSet<String>,
    config_changes: HashSet<String>,

    // Requests & submits
    next_request_id: RequestId,
    in_flight_requests: HashSet<RequestId>,
    request_results: HashMap<RequestId, Result<Value, AcpError>>,
    pending_submits: HashMap<RequestId, PendingSubmit>,
    submit_results: HashMap<RequestId, Result<(), AcpError>>,

    // Answers
    next_answer_handle: u64,
    resolved_answers: HashSet<String>,
    reservations: IndexMap<String, AnswerReservation>,
    answer_results: HashMap<AnswerHandle, AnswerOutcome>,

    // Ready waiters
    next_ready_handle: u64,
    ready_waiters: HashSet<ReadyHandle>,
    ready_results: HashMap<ReadyHandle, Result<(), AcpError>>,

    // Observability
    deltas: Vec<ConversationDeltaEvent>,
    change_count: u64,
}

impl<T: KeeperTransport, L: KeeperLiveness> KeeperClient<T, L> {
    /// Creates a new [`KeeperClient`] and immediately initiates the first transport connection.
    ///
    /// # Errors
    /// Returns [`AcpError::Transport`] if the initial transport connect call fails synchronously.
    pub fn new(
        root: impl Into<String>,
        options: KeeperClientOptions,
        transport: T,
        liveness: L,
    ) -> Result<Self, AcpError> {
        let mut client = Self {
            root: root.into(),
            options,
            transport,
            liveness,
            history: HistoryState::default(),
            session: None,
            hold_generation: None,
            session_error: None,
            turn_sequence: 0,
            usage: None,
            model: None,
            config_options: None,
            available_models: None,
            session_mode: None,
            allow_all: None,
            opened_in: None,
            opening: None,
            initializing: None,
            offered_prompt_content: Vec::new(),
            turn: None,
            agent_gone: false,
            malformed_rows: 0,
            mode: AcpMode::Acp,
            keeper_gone: false,
            last_seq: 0,
            client_id: None,
            active_conn: None,
            conn_connected: false,
            buffer: String::new(),
            closed: false,
            attempt: 0,
            retry_at: None,
            approvals: IndexMap::new(),
            tool_calls: IndexMap::new(),
            questions: KeeperQuestions::new(),
            prompts: HashSet::new(),
            config_changes: HashSet::new(),
            next_request_id: 1,
            in_flight_requests: HashSet::new(),
            request_results: HashMap::new(),
            pending_submits: HashMap::new(),
            submit_results: HashMap::new(),
            next_answer_handle: 1,
            resolved_answers: HashSet::new(),
            reservations: IndexMap::new(),
            answer_results: HashMap::new(),
            next_ready_handle: 1,
            ready_waiters: HashSet::new(),
            ready_results: HashMap::new(),
            deltas: Vec::new(),
            change_count: 0,
        };
        client.open()?;
        Ok(client)
    }

    /// Returns a reference to the injected transport.
    #[must_use]
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Returns a mutable reference to the injected transport.
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Returns a reference to the injected liveness checker.
    #[must_use]
    pub const fn liveness(&self) -> &L {
        &self.liveness
    }

    /// Returns a mutable reference to the injected liveness checker.
    pub fn liveness_mut(&mut self) -> &mut L {
        &mut self.liveness
    }

    /// Returns the keeper root path.
    #[must_use]
    pub fn root(&self) -> &str {
        &self.root
    }

    /// Returns the currently active connection handle ID, if any.
    #[must_use]
    pub const fn active_conn(&self) -> Option<u64> {
        self.active_conn
    }

    /// Whether the replay watermark has been received and live rows follow (`connected` getter).
    #[must_use]
    pub const fn connected(&self) -> bool {
        self.client_id.is_some()
    }

    /// Whether the client has been permanently closed.
    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Whether the keeper is in `terminal` mode and connected (`terminalReady` getter).
    #[must_use]
    pub const fn terminal_ready(&self) -> bool {
        self.connected() && matches!(self.mode, AcpMode::Terminal)
    }

    /// Current keeper mode.
    #[must_use]
    pub const fn mode(&self) -> AcpMode {
        self.mode
    }

    /// Opening permission selection captured when the current session was published.
    #[must_use]
    pub const fn initial_permissions(&self) -> Option<&InitialPermissions> {
        self.opened_in.as_ref()
    }

    /// Prompt content capabilities offered by the agent during `initialize`.
    #[must_use]
    pub fn prompt_content(&self) -> &[String] {
        &self.offered_prompt_content
    }

    /// Active plan steps tracked from `session/update` (`plan`).
    #[must_use]
    pub fn plan(&self) -> Option<&[PlanStep]> {
        self.history.plan()
    }

    /// Number of state-change notifications emitted.
    #[must_use]
    pub const fn change_count(&self) -> u64 {
        self.change_count
    }

    /// Drains and returns all emitted live [`ConversationDeltaEvent`]s.
    pub fn drain_deltas(&mut self) -> Vec<ConversationDeltaEvent> {
        std::mem::take(&mut self.deltas)
    }

    /// Current high-level ACP status (`status` getter in TS).
    #[must_use]
    pub fn status(&self, clock: &dyn Clock) -> AcpStatus {
        if !self.connected()
            || self.agent_gone
            || self.mode != AcpMode::Acp
            || self.session.is_none()
        {
            return AcpStatus::Unknown;
        }
        let question = self.questions.peek_current(clock.now_ms());
        if !self.approvals.is_empty() || question.as_ref().is_some_and(|q| !q.parent) {
            AcpStatus::Blocked
        } else if question.is_some() || self.turn.as_ref().is_some_and(|t| t.running) {
            AcpStatus::Working
        } else if self
            .turn
            .as_ref()
            .and_then(|t| t.stop_reason.as_ref())
            .is_some()
        {
            AcpStatus::Done
        } else {
            AcpStatus::Idle
        }
    }

    /// Current head elicitation question, expiring any elapsed parent window.
    #[must_use]
    pub fn current_question(&mut self, clock: &dyn Clock) -> Option<CurrentQuestion> {
        self.questions.current(clock.now_ms())
    }

    /// Open permission requests sorted oldest-first by `seq` (`pending()` in TS).
    #[must_use]
    pub fn pending(&self) -> Vec<AcpApproval> {
        let mut out: Vec<AcpApproval> = self.approvals.values().cloned().collect();
        out.sort_by_key(|a| a.seq);
        out
    }

    /// Registers a `ready()` waiter handle.
    pub fn start_ready(&mut self) -> ReadyHandle {
        let handle = ReadyHandle(self.next_ready_handle);
        self.next_ready_handle = self.next_ready_handle.saturating_add(1);
        if self.connected() {
            self.ready_results.insert(handle, Ok(()));
        } else if self.closed || self.keeper_gone {
            self.ready_results
                .insert(handle, Err(AcpError::Disconnected));
        } else {
            self.ready_waiters.insert(handle);
        }
        handle
    }

    /// Cancels a pending `ready()` waiter (equivalent to `AbortController.abort()`).
    pub fn cancel_ready(&mut self, handle: ReadyHandle) {
        if self.ready_waiters.remove(&handle) {
            self.ready_results
                .insert(handle, Err(AcpError::Disconnected));
        }
    }

    /// Polls a `ready()` handle for completion.
    pub fn poll_ready(&mut self, handle: ReadyHandle) -> Option<Result<(), AcpError>> {
        self.ready_results.remove(&handle)
    }

    /// Sends a JSON-RPC request through the keeper (`request` in TS).
    ///
    /// # Errors
    /// Returns [`AcpError::Disconnected`] if not connected, or [`AcpError::Transport`] on write failure.
    pub fn start_request(&mut self, method: &str, params: Value) -> Result<RequestId, AcpError> {
        if !self.connected() {
            return Err(AcpError::Disconnected);
        }
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.in_flight_requests.insert(id);
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        Ok(id)
    }

    /// Cancels an in-flight request (equivalent to `AbortSignal`).
    pub fn cancel_request(&mut self, id: RequestId) {
        if self.in_flight_requests.remove(&id) {
            self.request_results.insert(id, Err(AcpError::Disconnected));
        }
    }

    /// Polls an in-flight request for its result or error.
    pub fn poll_request(&mut self, id: RequestId) -> Option<Result<Value, AcpError>> {
        self.request_results.remove(&id)
    }

    /// Submits a prompt and tracks its delivery receipt (`submit` in TS).
    ///
    /// # Errors
    /// Returns [`AcpError::Disconnected`] if no session is open or status is neither `Idle` nor `Done`,
    /// or [`AcpError::Transport`] if writing to the transport fails.
    pub fn start_submit(
        &mut self,
        prompt: PromptInput,
        expected_mode: Option<&str>,
        clock: &dyn Clock,
    ) -> Result<RequestId, AcpError> {
        let status = self.status(clock);
        let Some(session_id) = self.session.clone() else {
            return Err(AcpError::Disconnected);
        };
        if !matches!(status, AcpStatus::Idle | AcpStatus::Done) {
            return Err(AcpError::Disconnected);
        }

        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        let prompt_blocks = match prompt {
            PromptInput::Text(t) => vec![json!({ "type": "text", "text": t })],
            PromptInput::Blocks(b) => b,
        };
        let mut msg = Map::new();
        msg.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
        msg.insert("id".to_owned(), Value::from(id));
        if let Some(em) = expected_mode {
            msg.insert(
                "method".to_owned(),
                Value::String("_keeper/tool_prompt".to_owned()),
            );
            msg.insert("expectedMode".to_owned(), Value::String(em.to_owned()));
        } else {
            msg.insert(
                "method".to_owned(),
                Value::String("session/prompt".to_owned()),
            );
        }
        msg.insert(
            "params".to_owned(),
            json!({ "sessionId": session_id, "prompt": prompt_blocks }),
        );

        self.pending_submits.insert(
            id,
            PendingSubmit {
                expires_at: clock.now_ms().saturating_add(SUBMIT_RECEIPT_TIMEOUT_MS),
            },
        );
        self.in_flight_requests.insert(id);
        if let Err(err) = self.write_json(&Value::Object(msg)) {
            self.pending_submits.remove(&id);
            self.in_flight_requests.remove(&id);
            return Err(err);
        }
        Ok(id)
    }

    /// Polls a submitted prompt's delivery receipt.
    pub fn poll_submit(&mut self, id: RequestId) -> Option<Result<(), AcpError>> {
        self.submit_results.remove(&id)
    }

    /// Parses a `_keeper/hold` response value into its safe integer generation (`hold` in TS).
    ///
    /// # Errors
    /// Returns [`AcpError::Disconnected`] if `generation` is missing or not a safe integer.
    pub fn parse_hold_generation(result: &Value) -> Result<i64, AcpError> {
        let generation = result
            .as_object()
            .and_then(|o| o.get("generation"))
            .and_then(Value::as_i64)
            .filter(|&g| g.unsigned_abs() < (1u64 << 53));
        generation.ok_or(AcpError::Disconnected)
    }

    /// Sends a JSON-RPC notification if connected (`notify` in TS).
    ///
    /// # Errors
    /// Returns [`AcpError::Transport`] if writing fails while connected.
    pub fn notify(&mut self, method: &str, params: Value) -> Result<(), AcpError> {
        if !self.connected() {
            return Ok(());
        }
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    /// Reserves and sends an answer to permission request `keeper_id` (`answer` in TS).
    pub fn start_answer(
        &mut self,
        keeper_id: &str,
        option_id: &str,
        clock: &dyn Clock,
    ) -> AnswerHandle {
        let handle = AnswerHandle(self.next_answer_handle);
        self.next_answer_handle = self.next_answer_handle.saturating_add(1);

        if self.closed || self.keeper_gone {
            self.answer_results.insert(handle, AnswerOutcome::Gone);
            return handle;
        }
        let asked = self.approvals.get(keeper_id).cloned();
        let valid_option = asked
            .as_ref()
            .is_some_and(|a| a.options.iter().any(|o| o.option_id == option_id));
        if !valid_option {
            let outcome = if self.resolved_answers.contains(keeper_id) {
                AnswerOutcome::Lost
            } else {
                AnswerOutcome::Gone
            };
            self.answer_results.insert(handle, outcome);
            return handle;
        }

        if self.resolved_answers.contains(keeper_id) || self.reservations.contains_key(keeper_id) {
            self.answer_results.insert(handle, AnswerOutcome::Lost);
            return handle;
        }

        let asked_seq = asked.as_ref().map_or(0, |a| a.seq);
        let reservation = AnswerReservation {
            handle,
            option_id: Some(option_id.to_owned()),
            by: None,
            expires_at: clock.now_ms().saturating_add(ANSWER_TIMEOUT_MS),
            kind: ReservationKind::Approval {
                asked_seq,
                option_id: option_id.to_owned(),
            },
        };
        self.reservations.insert(keeper_id.to_owned(), reservation);
        self.dispatch_pending_reservations();
        handle
    }

    /// Polls an answer reservation handle for its settled [`AnswerOutcome`].
    pub fn poll_answer(&mut self, handle: AnswerHandle) -> Option<AnswerOutcome> {
        self.answer_results.remove(&handle)
    }

    /// Responds to the current elicitation question (`questions.respond` in TS).
    ///
    /// Returns `Ok(Some(AnswerHandle))` when the final step is dispatched to the keeper,
    /// `Ok(None)` when a multi-step form advanced locally, or `Err(AcpError::InvalidParameter)` /
    /// `Err(AcpError::Protocol)` on invalid or stale receipt.
    ///
    /// # Errors
    /// Returns [`AcpError::InvalidParameter`] if input is invalid, or [`AcpError::Protocol`] if the
    /// question changed before response.
    pub fn respond_question(
        &mut self,
        receipt: &str,
        parent_mode: Option<&str>,
        input: &QuestionInput,
        clock: &dyn Clock,
    ) -> Result<Option<AnswerHandle>, AcpError> {
        match self
            .questions
            .prepare_response(receipt, parent_mode, input, clock.now_ms())
        {
            QuestionResponseStep::Changed => Err(AcpError::Protocol("question changed".to_owned())),
            QuestionResponseStep::Invalid => Err(AcpError::InvalidParameter(
                "invalid question response".to_owned(),
            )),
            QuestionResponseStep::Advanced => {
                self.on_changed();
                Ok(None)
            }
            QuestionResponseStep::Dispatch {
                keeper_id,
                reply,
                expected_mode,
            } => {
                let handle = AnswerHandle(self.next_answer_handle);
                self.next_answer_handle = self.next_answer_handle.saturating_add(1);
                if self.client_id.is_none() || self.status(clock) == AcpStatus::Unknown {
                    self.answer_results.insert(handle, AnswerOutcome::Gone);
                    return Ok(Some(handle));
                }
                if self.resolved_answers.contains(&keeper_id)
                    || self.reservations.contains_key(&keeper_id)
                {
                    self.answer_results.insert(handle, AnswerOutcome::Lost);
                    return Ok(Some(handle));
                }
                self.reservations.insert(
                    keeper_id,
                    AnswerReservation {
                        handle,
                        option_id: None,
                        by: None,
                        expires_at: clock.now_ms().saturating_add(ANSWER_TIMEOUT_MS),
                        kind: ReservationKind::Question {
                            reply,
                            expected_mode,
                        },
                    },
                );
                self.dispatch_pending_reservations();
                Ok(Some(handle))
            }
        }
    }

    /// Permanently closes the client (`close()` in TS).
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.retry_at = None;
        if let Some(conn) = self.active_conn {
            self.transport.end(conn);
        }
        self.dropped();
        self.close_all_answers();
        self.questions.clear();
        self.on_changed();
    }

    /// Delivers the transport `connect` event for `conn_id`.
    ///
    /// # Errors
    /// Returns [`AcpError::Transport`] if sending the initial replay request fails.
    pub fn on_connect(&mut self, conn_id: u64) -> Result<(), AcpError> {
        if self.active_conn != Some(conn_id) || self.closed {
            return Ok(());
        }
        self.conn_connected = true;
        self.write_json(&json!({ "replay": self.last_seq.saturating_add(1) }))
    }

    /// Delivers a UTF-8 data chunk from `conn_id` (`receive` in TS).
    pub fn on_data(&mut self, conn_id: u64, chunk: &str, clock: &dyn Clock) {
        if self.closed || self.active_conn != Some(conn_id) {
            return;
        }
        self.buffer.push_str(chunk);
        let mut changed = false;
        while !self.closed {
            let Some(end) = self.buffer.find('\n') else {
                break;
            };
            let line = self.buffer[..end].to_owned();
            self.buffer.drain(..=end);
            if self.process_line(&line, clock) {
                changed = true;
            }
        }
        if changed {
            self.on_changed();
        }
    }

    /// Delivers a transport `error` event for `conn_id`.
    pub fn on_error(&mut self, conn_id: u64) {
        self.transport.destroy(conn_id);
    }

    /// Delivers a transport `close` event for `conn_id`.
    pub fn on_close(&mut self, conn_id: u64, clock: &dyn Clock) {
        if self.active_conn != Some(conn_id) {
            return;
        }
        let was_connected = self.conn_connected;
        self.active_conn = None;
        self.conn_connected = false;
        self.dropped();
        if !self.closed {
            self.on_changed();
            self.reconnect(was_connected, clock);
        }
    }

    /// Advances deterministic timers: reconnect backoff, submit receipts, answer timeouts,
    /// and question parent-window deadlines.
    ///
    /// # Errors
    /// Returns [`AcpError::Transport`] if a scheduled reconnect fails synchronously.
    pub fn tick(&mut self, clock: &dyn Clock) -> Result<(), AcpError> {
        let now = clock.now_ms();

        // 1. Submit receipt timeouts
        let timed_out_submits: Vec<RequestId> = self
            .pending_submits
            .iter()
            .filter(|(_, s)| s.expires_at <= now)
            .map(|(&id, _)| id)
            .collect();
        for id in timed_out_submits {
            self.pending_submits.remove(&id);
            self.in_flight_requests.remove(&id);
            self.submit_results.insert(
                id,
                Err(AcpError::Timeout {
                    operation: "submit",
                    timeout_ms: SUBMIT_RECEIPT_TIMEOUT_MS as u64,
                }),
            );
        }

        // 2. Answer reservation timeouts
        let timed_out_answers: Vec<String> = self
            .reservations
            .iter()
            .filter(|(_, r)| r.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for id in timed_out_answers {
            self.settle_answer(&id, AnswerOutcome::Gone);
        }

        // 3. Question parent-window deadlines
        if self.questions.tick(now) {
            self.on_changed();
        }

        // 4. Reconnect backoff timer
        if let Some(at) = self.retry_at
            && at <= now
        {
            self.retry_at = None;
            if !self.closed {
                self.open()?;
            }
        }

        Ok(())
    }

    fn open(&mut self) -> Result<(), AcpError> {
        let socket_path = if self.root.is_empty() {
            "acp.sock".to_owned()
        } else {
            format!("{}/acp.sock", self.root.trim_end_matches('/'))
        };
        let conn_id = self.transport.connect(&socket_path)?;
        self.active_conn = Some(conn_id);
        self.conn_connected = false;
        self.buffer.clear();
        Ok(())
    }

    fn write_json(&mut self, value: &Value) -> Result<(), AcpError> {
        let Some(conn_id) = self.active_conn else {
            return Ok(());
        };
        let mut line =
            serde_json::to_string(value).map_err(|e| AcpError::Protocol(e.to_string()))?;
        line.push('\n');
        self.transport.write_line(conn_id, &line)
    }

    fn dropped(&mut self) {
        if self.client_id.is_some() {
            self.deltas.push(ConversationDeltaEvent::Reset {
                reset: true,
                final_turn: None,
            });
        }
        self.client_id = None;
        for id in self.in_flight_requests.drain() {
            if self.pending_submits.remove(&id).is_some() {
                self.submit_results.insert(id, Err(AcpError::Disconnected));
            } else {
                self.request_results.insert(id, Err(AcpError::Disconnected));
            }
        }
    }

    fn reconnect(&mut self, was_connected: bool, clock: &dyn Clock) {
        if !was_connected && !self.liveness.is_keeper_running(&self.root) {
            self.keeper_gone = true;
            self.approvals.clear();
            self.tool_calls.clear();
            self.questions.clear();
            self.close_all_answers();
            self.on_changed();
            return;
        }
        let idx = self.attempt.min(BACKOFF_MS.len() - 1);
        let delay = BACKOFF_MS[idx];
        self.attempt = self.attempt.saturating_add(1);
        self.retry_at = Some(clock.now_ms().saturating_add(delay));
    }

    fn on_changed(&mut self) {
        if self.connected() {
            for handle in self.ready_waiters.drain() {
                self.ready_results.insert(handle, Ok(()));
            }
        } else if self.closed || self.keeper_gone {
            for handle in self.ready_waiters.drain() {
                self.ready_results
                    .insert(handle, Err(AcpError::Disconnected));
            }
        }
        self.dispatch_pending_reservations();
        self.change_count = self.change_count.saturating_add(1);
    }

    fn dispatch_pending_reservations(&mut self) {
        let Some(client_num) = self.client_id else {
            return;
        };
        let keys: Vec<String> = self
            .reservations
            .iter()
            .filter(|(_, r)| r.by.is_none())
            .map(|(k, _)| k.clone())
            .collect();

        for keeper_id in keys {
            let Some(res) = self.reservations.get(&keeper_id).cloned() else {
                continue;
            };
            match res.kind {
                ReservationKind::Approval {
                    asked_seq,
                    option_id,
                } => {
                    let still_same = self
                        .approvals
                        .get(&keeper_id)
                        .is_some_and(|a| a.seq == asked_seq);
                    if !still_same {
                        self.settle_answer(&keeper_id, AnswerOutcome::Gone);
                        continue;
                    }
                    if let Some(entry) = self.reservations.get_mut(&keeper_id) {
                        entry.by = Some(format!("client-{client_num}"));
                    }
                    let _ = self.write_json(&json!({
                        "jsonrpc": "2.0",
                        "id": keeper_id,
                        "result": { "outcome": { "outcome": "selected", "optionId": option_id } },
                    }));
                }
                ReservationKind::Question {
                    reply,
                    expected_mode,
                } => {
                    if let Some(entry) = self.reservations.get_mut(&keeper_id) {
                        entry.by = Some(format!("client-{client_num}"));
                    }
                    let mut msg = Map::new();
                    msg.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
                    msg.insert("id".to_owned(), Value::String(keeper_id));
                    if let Ok(result_val) = serde_json::to_value(&reply) {
                        msg.insert("result".to_owned(), result_val);
                    }
                    if let Some(em) = expected_mode {
                        msg.insert("expectedMode".to_owned(), Value::String(em));
                    }
                    let _ = self.write_json(&Value::Object(msg));
                }
            }
        }
    }

    fn settle_answer(&mut self, keeper_id: &str, outcome: AnswerOutcome) {
        if let Some(res) = self.reservations.shift_remove(keeper_id) {
            self.answer_results.insert(res.handle, outcome);
        }
    }

    fn close_all_answers(&mut self) {
        let keys: Vec<String> = self.reservations.keys().cloned().collect();
        for key in keys {
            self.settle_answer(&key, AnswerOutcome::Gone);
        }
    }

    fn process_line(&mut self, line: &str, clock: &dyn Clock) -> bool {
        let Some(entry) = parse_line(line) else {
            return false;
        };
        match entry {
            ParsedLine::Watermark { client } => {
                self.client_id = Some(client);
                self.attempt = 0;
                true
            }
            ParsedLine::Row { row, message } => {
                if row.seq <= self.last_seq {
                    return false;
                }
                self.last_seq = row.seq;
                let previous_status = self.status(clock);
                let previous_plan = self.history.plan().map(<[PlanStep]>::to_vec);
                let previous_session = self.history.session().map(str::to_owned);

                self.history.observe(&row, message.as_deref());

                if previous_session.as_deref() != self.history.session() {
                    if self.connected() {
                        self.deltas.push(ConversationDeltaEvent::Reset {
                            reset: true,
                            final_turn: None,
                        });
                    }
                    self.approvals.clear();
                    self.tool_calls.clear();
                    self.questions.clear();
                    self.close_all_answers();
                    self.prompts.clear();
                    self.turn = None;
                }

                let Some(msg) = message else {
                    self.malformed_rows = self.malformed_rows.saturating_add(1);
                    return false;
                };

                let row_changed = self.handle_row(&row, &msg, clock);
                let plan_changed = self.history.plan() != previous_plan.as_deref();
                let changed = row_changed || plan_changed;
                if self.status(clock) != previous_status {
                    self.on_changed();
                }
                changed
            }
        }
    }

    fn handle_row(&mut self, row: &Row, message: &Message, clock: &dyn Clock) -> bool {
        let method = message.method.as_deref();
        let empty_params = Map::new();
        let params = message.params.as_ref().unwrap_or(&empty_params);

        if matches!(
            method,
            Some(
                "session/update"
                    | "session/request_permission"
                    | "session/prompt"
                    | "elicitation/create"
            )
        ) {
            let hist_session = self.history.session();
            if hist_session.is_none() || text(params.get("sessionId")) != hist_session {
                return false;
            }
        }

        match row.dir.as_str() {
            "to-client" => {
                if row.client == self.client_id && self.client_id.is_some() && method.is_none() {
                    self.handle_to_client_answer(message);
                }
                false
            }
            "to-agent" => {
                if method == Some("initialize") {
                    self.initializing = message.id.clone();
                }
                if matches!(method, Some("initialize" | "session/new" | "session/load")) {
                    self.opening = message.id.clone();
                    self.session_error = None;
                }
                if method == Some("session/set_config_option")
                    && let Some(id_val) = &message.id
                    && let Ok(key) = serde_json::to_string(id_val)
                {
                    self.config_changes.insert(key);
                }
                if method == Some("session/prompt")
                    && let Some(id_str) = message.id.as_ref().and_then(Value::as_str)
                {
                    self.turn_sequence = row.seq;
                    self.usage = None;
                    self.prompts.insert(id_str.to_owned());
                    self.turn = Some(AcpTurn {
                        running: true,
                        stop_reason: None,
                        text: String::new(),
                        error: None,
                    });
                    if self.connected() {
                        self.deltas.push(ConversationDeltaEvent::Reset {
                            reset: true,
                            final_turn: None,
                        });
                    }
                    return true;
                }
                false
            }
            "from-agent" => self.handle_from_agent(row, message, method, params, clock),
            "keeper" => self.note(method, params),
            _ => false,
        }
    }

    fn handle_to_client_answer(&mut self, message: &Message) {
        let Some(id) = message.id.as_ref().and_then(Value::as_u64) else {
            return;
        };
        if !self.in_flight_requests.contains(&id) {
            return;
        }
        let is_submit = self.pending_submits.contains_key(&id);
        if !is_submit {
            self.in_flight_requests.remove(&id);
        }
        if let Some(error) = &message.error {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
            let msg = text(error.get("message")).unwrap_or("error").to_owned();
            let err = AcpError::RequestError { code, message: msg };
            if is_submit {
                self.pending_submits.remove(&id);
                self.in_flight_requests.remove(&id);
                self.submit_results.insert(id, Err(err));
            } else {
                self.request_results.insert(id, Err(err));
            }
        } else if !is_submit {
            let res = message
                .result
                .as_ref()
                .map_or(Value::Null, |m| Value::Object(m.clone()));
            self.request_results.insert(id, Ok(res));
        }
    }

    fn announce(&mut self, id: &str, update: &Map<String, Value>) {
        let known = self.tool_calls.shift_remove(id);
        let kind = update
            .get("kind")
            .filter(|v| !v.is_null())
            .cloned()
            .or_else(|| known.as_ref().map(|k| k.kind.clone()))
            .unwrap_or(Value::Null);
        let raw_input = update
            .get("rawInput")
            .filter(|v| !v.is_null())
            .cloned()
            .or_else(|| known.as_ref().map(|k| k.raw_input.clone()))
            .unwrap_or(Value::Null);
        let content = update
            .get("content")
            .filter(|v| !v.is_null())
            .cloned()
            .or_else(|| known.as_ref().map(|k| k.content.clone()))
            .unwrap_or(Value::Null);
        self.tool_calls.insert(
            id.to_owned(),
            AnnouncedToolCall {
                kind,
                raw_input,
                content,
            },
        );
        if self.tool_calls.len() > TOOL_CALLS_KEPT {
            self.tool_calls.shift_remove_index(0);
        }
    }

    fn handle_from_agent(
        &mut self,
        row: &Row,
        message: &Message,
        method: Option<&str>,
        params: &Map<String, Value>,
        clock: &dyn Clock,
    ) -> bool {
        if method.is_none()
            && message.id.as_ref().is_some_and(Value::is_string)
            && message.id == self.initializing
        {
            self.initializing = None;
            let caps = message
                .result
                .as_ref()
                .and_then(|r| record(r.get("agentCapabilities")))
                .and_then(|ac| record(ac.get("promptCapabilities")));
            let mut offered = Vec::new();
            if caps.and_then(|c| c.get("image")).and_then(Value::as_bool) == Some(true) {
                offered.push("image".to_owned());
            }
            if caps.and_then(|c| c.get("audio")).and_then(Value::as_bool) == Some(true) {
                offered.push("audio".to_owned());
            }
            if caps
                .and_then(|c| c.get("embeddedContext"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                offered.push("resource".to_owned());
            }
            self.offered_prompt_content = offered;
        }

        if method.is_none()
            && message.id.as_ref().is_some_and(Value::is_string)
            && message.id == self.opening
        {
            self.opening = None;
            if let Some(err) = &message.error {
                self.session_error = Some(SessionError {
                    code: err.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: text(err.get("message")).unwrap_or("error").to_owned(),
                });
            }
            if let Some(res) = &message.result {
                if let Some(m) =
                    record(res.get("models")).and_then(|models| text(models.get("currentModelId")))
                {
                    self.model = Some(m.to_owned());
                }
                if let Some(mode) =
                    record(res.get("modes")).and_then(|modes| text(modes.get("currentModeId")))
                {
                    self.session_mode = Some(mode.to_owned());
                }
                self.config_options = res.get("configOptions").and_then(Value::as_array).cloned();
                self.available_models = record(res.get("models"))
                    .and_then(|models| models.get("availableModels"))
                    .and_then(Value::as_array)
                    .cloned();
            } else {
                self.config_options = None;
                self.available_models = None;
            }
            return true;
        }

        if method.is_none()
            && let Some(id_val) = &message.id
            && let Ok(key) = serde_json::to_string(id_val)
            && self.config_changes.remove(&key)
        {
            let Some(opts) = message
                .result
                .as_ref()
                .and_then(|r| r.get("configOptions"))
                .and_then(Value::as_array)
                .cloned()
            else {
                return false;
            };
            self.config_options = Some(opts);
            return true;
        }

        if method == Some("session/request_permission")
            && let Some(id_str) = message.id.as_ref().and_then(Value::as_str)
        {
            let tc_id = record(params.get("toolCall")).and_then(|tc| text(tc.get("toolCallId")));
            let announced = tc_id.and_then(|tid| self.tool_calls.get(tid));
            let appr = build_approval(row, id_str, params, announced);
            self.approvals.insert(id_str.to_owned(), appr);
            return true;
        }

        if method == Some("elicitation/create")
            && let Some(id_str) = message.id.as_ref().and_then(Value::as_str)
            && let Some(harness) = self.options.question_harness.clone()
        {
            let live = self.connected()
                && self.turn.as_ref().is_some_and(|t| t.running)
                && self.hold_generation.is_none();
            self.questions
                .add(&harness, row, id_str, params, live, clock.now_ms());
            return true;
        }

        if method == Some("session/update") {
            let Some(update) = record(params.get("update")) else {
                return false;
            };
            let kind = text(update.get("sessionUpdate"));
            if matches!(kind, Some("tool_call" | "tool_call_update"))
                && let Some(tc_id) = text(update.get("toolCallId"))
            {
                self.announce(tc_id, update);
            }
            if kind == Some("usage_update") && self.turn.as_ref().is_some_and(|t| t.running) {
                let tokens = as_safe_non_neg_u64(update.get("used"));
                let cost = record(update.get("cost")).and_then(|c| {
                    let amount = c.get("amount").and_then(Value::as_f64)?;
                    let currency = text(c.get("currency"))?;
                    if amount.is_finite() && amount >= 0.0 && is_valid_currency(currency) {
                        Some(UsageCost {
                            amount,
                            currency: currency.to_owned(),
                        })
                    } else {
                        None
                    }
                });
                self.usage = Some(Usage { tokens, cost });
                return true;
            }
            if kind == Some("config_option_update")
                && let Some(opts) = update.get("configOptions").and_then(Value::as_array)
            {
                self.config_options = Some(opts.clone());
                return true;
            }
            if kind == Some("current_mode_update")
                && let Some(mode_id) = text(update.get("currentModeId"))
            {
                self.session_mode = Some(mode_id.to_owned());
                return true;
            }

            let raw_chunk = record(update.get("content")).and_then(|c| text(c.get("text")));
            if self.connected() && self.turn.as_ref().is_some_and(|t| t.running) {
                if kind == Some("agent_message_chunk")
                    && let Some(delta) = raw_chunk
                    && !delta.is_empty()
                {
                    self.deltas.push(ConversationDeltaEvent::Delta {
                        kind: "text".to_owned(),
                        delta: delta.to_owned(),
                    });
                } else if kind == Some("agent_thought_chunk")
                    && let Some(delta) = raw_chunk
                    && !delta.is_empty()
                {
                    self.deltas.push(ConversationDeltaEvent::Delta {
                        kind: "thinking".to_owned(),
                        delta: delta.to_owned(),
                    });
                } else if kind == Some("tool_call") {
                    self.deltas.push(ConversationDeltaEvent::Reset {
                        reset: true,
                        final_turn: Some(true),
                    });
                }
            }

            if kind != Some("agent_message_chunk") {
                return false;
            }
            let Some(chunk) = raw_chunk else {
                return false;
            };
            let Some(turn) = self.turn.as_mut() else {
                return false;
            };
            if !turn.running {
                return false;
            }
            turn.text.push_str(chunk);
            return true;
        }

        if method.is_some() {
            return false;
        }
        let Some(id_str) = message.id.as_ref().and_then(Value::as_str) else {
            return false;
        };
        if !self.prompts.remove(id_str) {
            return false;
        }
        let stop_reason = message
            .result
            .as_ref()
            .and_then(|r| text(r.get("stopReason")))
            .map(str::to_owned);
        if let Some(total) = message
            .result
            .as_ref()
            .and_then(|r| record(r.get("usage")))
            .and_then(|u| as_safe_non_neg_u64(u.get("totalTokens")))
        {
            let mut next = self.usage.clone().unwrap_or_default();
            next.tokens = Some(total);
            self.usage = Some(next);
        }
        let err_msg = message
            .error
            .as_ref()
            .map(|e| text(e.get("message")).unwrap_or("error").to_owned());
        let prev_text = self
            .turn
            .as_ref()
            .map_or_else(String::new, |t| t.text.clone());
        self.turn = Some(AcpTurn {
            running: !self.prompts.is_empty(),
            stop_reason,
            text: prev_text,
            error: err_msg,
        });
        if self.connected() {
            self.deltas.push(ConversationDeltaEvent::Reset {
                reset: true,
                final_turn: Some(true),
            });
        }
        true
    }

    fn note(&mut self, method: Option<&str>, params: &Map<String, Value>) -> bool {
        let id = text(params.get("id"));
        match method {
            Some("_keeper/selections") => {
                self.model = text(params.get("model")).map(str::to_owned);
                self.session_mode = text(params.get("mode")).map(str::to_owned);
                self.allow_all = params.get("allowAll").and_then(Value::as_bool);
                true
            }
            Some("_keeper/hold_changed") => {
                self.hold_generation = params.get("generation").and_then(Value::as_i64);
                true
            }
            Some("_keeper/delivered") => {
                if let Some(client_num) = self.client_id
                    && params.get("client").and_then(Value::as_u64) == Some(client_num)
                    && let Some(req_id) = params.get("id").and_then(Value::as_u64)
                    && self.pending_submits.remove(&req_id).is_some()
                {
                    self.in_flight_requests.remove(&req_id);
                    self.submit_results.insert(req_id, Ok(()));
                }
                false
            }
            Some("_keeper/mode") => {
                let phase = text(params.get("phase"));
                let mode = text(params.get("mode"));
                self.mode = if phase != Some("ready") {
                    AcpMode::Switching
                } else if mode == Some("terminal") {
                    AcpMode::Terminal
                } else if mode == Some("acp") {
                    AcpMode::Acp
                } else {
                    AcpMode::Switching
                };
                true
            }
            Some("_keeper/session") => {
                let session = text(params.get("sessionId"))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if session != self.session {
                    self.opened_in = if session.is_some() {
                        Some(InitialPermissions {
                            mode: self.session_mode.clone(),
                            allow_all: self.allow_all,
                        })
                    } else {
                        None
                    };
                }
                self.session = session;
                self.agent_gone = false;
                true
            }
            Some("_keeper/ready" | "_keeper/agent_exit") => {
                self.agent_gone = method == Some("_keeper/agent_exit");
                self.prompts.clear();
                if let Some(turn) = self.turn.as_mut()
                    && turn.running
                {
                    turn.running = false;
                    if self.connected() {
                        self.deltas.push(ConversationDeltaEvent::Reset {
                            reset: true,
                            final_turn: None,
                        });
                    }
                }
                true
            }
            Some("_keeper/resolved") => {
                let Some(id_str) = id else {
                    return false;
                };
                self.approvals.shift_remove(id_str);
                self.questions
                    .remove(id_str, Some(QuestionOutcome::Answered));
                let by = text(params.get("by"));
                let option_id = text(params.get("optionId"));
                self.resolved_answers.insert(id_str.to_owned());
                let won = self.reservations.get(id_str).is_some_and(|w| {
                    by.is_some() && w.by.as_deref() == by && w.option_id.as_deref() == option_id
                });
                self.settle_answer(
                    id_str,
                    if won {
                        AnswerOutcome::Won
                    } else {
                        AnswerOutcome::Lost
                    },
                );
                true
            }
            Some("_keeper/dropped") => {
                if let Some(id_str) = id {
                    let by = text(params.get("by"));
                    let answering = params.get("answering").and_then(Value::as_bool) == Some(true);
                    if by.is_some()
                        && self
                            .reservations
                            .get(id_str)
                            .is_some_and(|w| w.by.as_deref() == by)
                    {
                        let outcome = if self.resolved_answers.contains(id_str) || answering {
                            AnswerOutcome::Lost
                        } else {
                            AnswerOutcome::Gone
                        };
                        self.settle_answer(id_str, outcome);
                    }
                }
                false
            }
            Some("_keeper/expired" | "_keeper/auto_answered") => {
                let Some(id_str) = id else {
                    return false;
                };
                self.approvals.shift_remove(id_str);
                self.questions
                    .remove(id_str, Some(QuestionOutcome::Cancelled));
                self.settle_answer(id_str, AnswerOutcome::Gone);
                true
            }
            _ => false,
        }
    }
}
