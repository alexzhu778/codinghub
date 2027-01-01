//! Terminal input lane: per-pane serialization, typing/keys/secret/insert frames,
//! key coalescing, and person-typed LRU tracking (`server/core/input.ts`).
//!
//! All clock, terminal I/O, connection state, ACP child handles, and Herdr RPC calls
//! are injectable via [`InputLaneHost`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

use indexmap::IndexMap;
use ovis_core_connections::connections::ClientRole;
use ovis_core_terminals::terminal_process::ATTACH_HELD_MESSAGE;
use ovis_herdr_client::HerdrError;
use ovis_pane_state::input_guard::{
    SightingFacts, is_mouse_report, is_terminal_reply, typing_guards,
};
use ovis_pane_state::mirror_input::{mirror_input, needs_mirror_paste};
use ovis_terminal_flow::attach_session::{cursor_key_name, parse_cursor_key};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::text_rules::{PromptSet, insert_text_problem, secret_prompt, valid_secret};

/// Maximum keys coalesced into one waiting `pane.send_keys` batch (`MAX_WAITING_KEYS`).
pub const MAX_WAITING_KEYS: usize = 256;

/// Deadline for queued `insert` frames in milliseconds (`INSERT_DEADLINE_MS`).
pub const INSERT_DEADLINE_MS: u64 = 45_000;

/// Maximum pane entries retained in `typed_into` LRU map.
pub const TYPED_INTO_CAP: usize = 256;

/// Maximum pane entries in `last_typed` before stale entries are pruned.
pub const LAST_TYPED_PRUNE_THRESHOLD: usize = 64;

/// Matches a single terminal reply (CSI report, OSC reply, or DCS string) (`REPLY_RE`).
#[must_use]
pub fn is_single_terminal_reply(text: &str) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\x1b(?:\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\][^\x07\x1b]*(?:\x07|\x1b\\)|P[^\x1b]*\x1b\\)$",
        )
        .ok()
    })
    .as_ref()
    .is_some_and(|re| re.is_match(text))
}

/// Stable identifier for a connected client.
pub type ClientId = u64;

/// Stable identifier for a captured sighting handle.
pub type SightingId = u64;

/// Connection state view inspected by [`InputLane`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientSnapshot {
    pub connected: bool,
    pub closing: bool,
    pub mode: ClientRole,
    pub roles: u64,
}

/// Kind of PTY backing a terminal sighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyKind {
    /// Standard attach PTY.
    Generic,
    /// `herdr-core` attach session (`CoreAttachSession`).
    CoreAttach { mode_current: bool },
    /// Windows control attach (`WindowsControl`).
    WindowsControl,
}

/// Snapshot of a captured terminal sighting (`TerminalSighting`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedSighting {
    pub id: SightingId,
    pub origin_id: Option<u64>,
    pub pty_id: Option<u64>,
    pub claim_id: Option<u64>,
    pub pty_kind: PtyKind,
}

/// Snapshot of an ACP child registered for a pane (`AcpChildren.forPane`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpChildView {
    pub child_id: u64,
    pub session: Option<String>,
    pub terminal_ready: bool,
    pub connected: bool,
}

/// Client `input` frame (`Frame<"input">`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputFrame {
    pub pane_id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(default)]
    pub stop: bool,
    #[serde(default)]
    pub automatic: bool,
}

/// Client `keys` frame (`Frame<"keys">`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeysFrame {
    pub pane_id: String,
    pub keys: Vec<String>,
}

/// Client `secret` frame (`Frame<"secret">`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretFrame {
    pub id: Option<i64>,
    pub pane_id: String,
    pub prompt: String,
    pub secret: String,
}

/// Client `insert` frame (`Frame<"insert">`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsertFrame {
    pub id: Option<i64>,
    pub pane_id: String,
    pub text: String,
}

/// Outgoing server frame emitted to a client by [`InputLane`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum OutgoingFrame {
    #[serde(rename = "error")]
    Error {
        code: String,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pane_id: Option<String>,
    },
    #[serde(rename = "input-result")]
    InputResult {
        id: i64,
        pane_id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    #[serde(rename = "secret-result")]
    SecretResult {
        id: Option<i64>,
        pane_id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    #[serde(rename = "insert-result")]
    InsertResult {
        id: i64,
        pane_id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

/// Configuration for [`create_input_lane`] / [`InputLane`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputLaneConfig {
    pub typed_settle_ms: u64,
    pub key_settle_ms: u64,
}

impl Default for InputLaneConfig {
    fn default() -> Self {
        Self {
            typed_settle_ms: 200,
            key_settle_ms: 50,
        }
    }
}

/// Injectable I/O, connection, terminal, and Herdr boundary for [`InputLane`].
pub trait InputLaneHost {
    /// Current wall-clock timestamp in milliseconds.
    fn now_ms(&self) -> u64;

    /// Sleeps for `ms` milliseconds.
    fn sleep_ms(&mut self, ms: u64);

    /// Returns the client's current connection snapshot.
    fn client_snapshot(&self, client: ClientId) -> ClientSnapshot;

    /// Sends a server frame to `client`.
    fn send(&mut self, client: ClientId, frame: OutgoingFrame);

    /// Captures a terminal sighting for `(client, pane_id)`.
    fn sight(&mut self, client: ClientId, pane_id: &str) -> CapturedSighting;

    /// Reads the live [`SightingFacts`] for a previously captured sighting.
    fn sighting_facts(&self, sighting_id: SightingId) -> SightingFacts;

    /// Returns the live [`PtyKind`] (e.g. updated `mode_current` for `CoreAttachSession`).
    fn sighting_pty_kind(&self, sighting_id: SightingId) -> PtyKind;

    /// Writes directly to the sighting's PTY. Returns `true` on success.
    fn sighting_write(&mut self, sighting_id: SightingId, data: &str, automatic: bool) -> bool;

    /// Notifies the bridge that input landed in `pane_id`.
    fn poke(&mut self, pane_id: &str);

    /// Notifies agent-tool launch tracking that a person typed into `pane_id`.
    fn person_typed_into(&mut self, pane_id: &str) {
        let _ = pane_id;
    }

    /// Checks whether terminal attach is supported (async in TS).
    fn terminal_attach(&mut self) -> bool;

    /// Returns cached terminal attach support (`Some(true/false)` or `None` if unknown).
    fn terminal_attach_known(&self) -> Option<bool>;

    /// Looks up the pane's agent name for `mirrorInput`.
    fn pane_agent_of(&mut self, pane_id: &str) -> Option<String> {
        let _ = pane_id;
        None
    }

    /// Checks whether `client` currently has typing authority.
    fn may_type(&self, client: ClientId) -> bool;

    /// Authorizes `client`'s socket; returns `Err` if revoked.
    ///
    /// # Errors
    /// Returns an error if the socket is no longer authorized to type.
    fn authorize_socket(&mut self, client: ClientId) -> Result<(), HerdrError>;

    /// Reads the pane's live screen (`pane.read`, source: detection, format: text).
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the read fails.
    fn pane_read_detection(&mut self, pane_id: &str) -> Result<String, HerdrError>;

    /// Sends text via `pane.send_text` with an optional authorization guard.
    ///
    /// # Errors
    /// Returns [`HerdrError`] on failure or guard cancellation (`code == "cancelled"`).
    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<(), HerdrError>;

    /// Sends keys via `pane.send_keys` with an optional authorization guard.
    ///
    /// # Errors
    /// Returns [`HerdrError`] on failure or guard cancellation (`code == "cancelled"`).
    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<(), HerdrError>;

    /// Returns the ACP child registered for `pane_id`, if any.
    fn acp_for_pane(&self, pane_id: &str) -> Option<AcpChildView> {
        let _ = pane_id;
        None
    }

    /// Sends a hold/cancel to the ACP child's session.
    ///
    /// # Errors
    /// Returns [`HerdrError`] if the hold fails.
    fn acp_hold(&mut self, child_id: u64, session_id: &str) -> Result<(), HerdrError> {
        let _ = (child_id, session_id);
        Ok(())
    }
}

/// Internal queued task serialized per pane.
#[derive(Debug, Clone)]
enum PaneTask {
    AcpHold {
        client: ClientId,
        pane_id: String,
        id: Option<i64>,
        sighting: CapturedSighting,
        child_id: u64,
        session_id: String,
        roles: u64,
    },
    HerdrText {
        client: ClientId,
        pane_id: String,
        id: Option<i64>,
        text: String,
        sighting: CapturedSighting,
        roles: u64,
    },
    QueuedPtyInput {
        client: ClientId,
        pane_id: String,
        id: Option<i64>,
        text: String,
        stop: bool,
        automatic: bool,
        cursor_key: Option<char>,
        via_attach: bool,
        windows_control: bool,
        shape_paste: bool,
        sighting: CapturedSighting,
        roles: u64,
    },
    KeysBatch {
        batch_id: u64,
    },
    Secret {
        client: ClientId,
        id: Option<i64>,
        pane_id: String,
        prompt: String,
        secret: String,
        sighting: CapturedSighting,
        roles: u64,
    },
    Insert {
        client: ClientId,
        id: i64,
        pane_id: String,
        text: String,
        sighting: CapturedSighting,
        seen_mirror: bool,
        roles: u64,
        arrived_at: u64,
    },
}

#[derive(Debug, Clone)]
struct WaitingKeyBatch {
    batch_id: u64,
    pane_id: String,
    keys: Vec<String>,
    client: ClientId,
    sighting: CapturedSighting,
    seen_origin: bool,
    seen_mirror: bool,
    roles: u64,
    sent: bool,
}

/// Per-pane serialized terminal input lane (`createInputLane`).
#[derive(Debug, Default)]
pub struct InputLane {
    config: InputLaneConfig,
    pane_queues: HashMap<String, VecDeque<PaneTask>>,
    pane_barriers: HashMap<String, usize>,
    last_typed: HashMap<String, u64>,
    typed_into: IndexMap<String, usize>,
    typed_escape: HashSet<String>,
    waiting_keys: HashMap<String, WaitingKeyBatch>,
    key_batches: HashMap<u64, WaitingKeyBatch>,
    next_batch_id: u64,
}

/// Creates an [`InputLane`] (`createInputLane`).
#[must_use]
pub fn create_input_lane(config: InputLaneConfig) -> InputLane {
    InputLane {
        config,
        ..InputLane::default()
    }
}

fn is_safe_int(value: Option<i64>) -> Option<i64> {
    const MAX_SAFE: i64 = 9_007_199_254_740_991;
    value.filter(|&v| (-MAX_SAFE..=MAX_SAFE).contains(&v))
}

impl InputLane {
    /// Returns `true` if `pane_id` currently has a barrier held or queued tasks (`paneQueues.has`).
    #[must_use]
    pub fn is_pane_busy(&self, pane_id: &str) -> bool {
        self.pane_barriers.get(pane_id).copied().unwrap_or(0) > 0
            || self.pane_queues.get(pane_id).is_some_and(|q| !q.is_empty())
    }

    /// Acquires a serialization barrier on `pane_id` so subsequent frames queue behind it until
    /// [`Self::release_barrier`] + [`Self::drain_pane`] are called.
    pub fn hold_barrier(&mut self, pane_id: &str) {
        *self.pane_barriers.entry(pane_id.to_owned()).or_insert(0) += 1;
    }

    /// Releases one serialization barrier on `pane_id` and drains queued tasks if no barrier remains.
    pub fn release_barrier(&mut self, pane_id: &str, host: &mut dyn InputLaneHost) {
        if let Some(count) = self.pane_barriers.get_mut(pane_id) {
            if *count > 1 {
                *count -= 1;
                return;
            }
            self.pane_barriers.remove(pane_id);
        }
        self.drain_pane(pane_id, host);
    }

    /// Runs the next queued task for `pane_id` (returns `true` if a task ran).
    pub fn step_pane(&mut self, pane_id: &str, host: &mut dyn InputLaneHost) -> bool {
        let task = self
            .pane_queues
            .get_mut(pane_id)
            .and_then(VecDeque::pop_front);
        let Some(task) = task else {
            self.pane_queues.remove(pane_id);
            return false;
        };
        self.execute_task(task, host);
        if self
            .pane_queues
            .get(pane_id)
            .is_some_and(VecDeque::is_empty)
        {
            self.pane_queues.remove(pane_id);
        }
        true
    }

    /// Runs all queued tasks for `pane_id` in FIFO order (when no barrier is held).
    pub fn drain_pane(&mut self, pane_id: &str, host: &mut dyn InputLaneHost) {
        if self.pane_barriers.get(pane_id).copied().unwrap_or(0) > 0 {
            return;
        }
        while self.step_pane(pane_id, host) {
            if self.pane_barriers.get(pane_id).copied().unwrap_or(0) > 0 {
                break;
            }
        }
    }

    /// Records that a person typed into `pane_id` (updates LRU count capped at 256) (`personTyped`).
    pub fn person_typed(&mut self, pane_id: &str, host: &mut dyn InputLaneHost) {
        host.person_typed_into(pane_id);
        let count = self.typed_into.get(pane_id).copied().unwrap_or(0) + 1;
        self.typed_into.shift_remove(pane_id);
        self.typed_into.insert(pane_id.to_owned(), count);
        if self.typed_into.len() > TYPED_INTO_CAP {
            self.typed_into.shift_remove_index(0);
        }
    }

    /// Returns the number of person-typed inputs recorded for `pane_id` (`typedInto`).
    #[must_use]
    pub fn typed_into(&self, pane_id: &str) -> usize {
        self.typed_into.get(pane_id).copied().unwrap_or(0)
    }

    /// Returns the last PTY typing timestamp for `pane_id`, if any (`lastTyped`).
    #[must_use]
    pub fn last_typed(&self, pane_id: &str) -> Option<u64> {
        self.last_typed.get(pane_id).copied()
    }

    /// Sleeps for the remaining settle window after direct PTY typing (`settleAfterTyping`).
    pub fn settle_after_typing(&self, pane_id: &str, host: &mut dyn InputLaneHost) {
        let settle = if self.typed_escape.contains(pane_id) {
            self.config.typed_settle_ms
        } else {
            self.config.key_settle_ms
        };
        let typed = host
            .now_ms()
            .saturating_sub(self.last_typed.get(pane_id).copied().unwrap_or(0));
        if typed < settle {
            host.sleep_ms(settle - typed);
        }
    }

    fn record_typed_into_pty(&mut self, pane_id: &str, text: &str, now_ms: u64) {
        self.last_typed.insert(pane_id.to_owned(), now_ms);
        if text.ends_with('\x1b') {
            self.typed_escape.insert(pane_id.to_owned());
        } else {
            self.typed_escape.remove(pane_id);
        }
        if self.last_typed.len() > LAST_TYPED_PRUNE_THRESHOLD {
            let settle = self.config.typed_settle_ms;
            let stale: Vec<String> = self
                .last_typed
                .iter()
                .filter(|&(_, &at)| now_ms.saturating_sub(at) > settle)
                .map(|(pane, _)| pane.clone())
                .collect();
            for pane in stale {
                self.last_typed.remove(&pane);
                self.typed_escape.remove(&pane);
            }
        }
    }

    fn enqueue(&mut self, pane_id: &str, task: PaneTask, host: &mut dyn InputLaneHost) {
        self.pane_queues
            .entry(pane_id.to_owned())
            .or_default()
            .push_back(task);
        self.drain_pane(pane_id, host);
    }

    fn send_input_receipt(
        host: &mut dyn InputLaneHost,
        client: ClientId,
        pane_id: &str,
        id: Option<i64>,
        ok: bool,
        code: Option<&str>,
    ) {
        if let Some(id) = id
            && host.client_snapshot(client).connected
        {
            host.send(
                client,
                OutgoingFrame::InputResult {
                    id,
                    pane_id: pane_id.to_owned(),
                    ok,
                    code: code.map(ToOwned::to_owned),
                },
            );
        }
    }

    fn send_input_failed(
        host: &mut dyn InputLaneHost,
        client: ClientId,
        pane_id: &str,
        id: Option<i64>,
    ) {
        if host.client_snapshot(client).connected {
            host.send(
                client,
                OutgoingFrame::Error {
                    code: "input_failed".to_owned(),
                    message: "Terminal input could not be confirmed. Check the terminal before typing again.".to_owned(),
                    pane_id: Some(pane_id.to_owned()),
                },
            );
        }
        Self::send_input_receipt(host, client, pane_id, id, false, Some("input_failed"));
    }

    /// Handles a client `input` frame (`inputFrames.input`).
    pub fn handle_input(
        &mut self,
        client: ClientId,
        message: InputFrame,
        host: &mut dyn InputLaneHost,
    ) {
        let id = is_safe_int(message.id);
        let conn = host.client_snapshot(client);
        if conn.mode == ClientRole::Observe {
            host.send(
                client,
                OutgoingFrame::Error {
                    code: "read_only".to_owned(),
                    message: "this connection is in observe mode".to_owned(),
                    pane_id: None,
                },
            );
            Self::send_input_receipt(host, client, &message.pane_id, id, false, Some("read_only"));
            return;
        }

        let sighting = host.sight(client, &message.pane_id);
        let seen = host.sighting_facts(sighting.id);

        if message.stop
            && (message.text == "\x1b" || message.text == "\x03")
            && let Some(child) = host.acp_for_pane(&message.pane_id)
            && !child.terminal_ready
        {
            let Some(session_id) = child.session else {
                // Match TS: queued task checks `!sessionId` and calls inputFailed().
                let pane_id = message.pane_id.clone();
                self.enqueue(
                    &pane_id,
                    PaneTask::AcpHold {
                        client,
                        pane_id: message.pane_id,
                        id,
                        sighting,
                        child_id: child.child_id,
                        session_id: String::new(),
                        roles: conn.roles,
                    },
                    host,
                );
                return;
            };
            let pane_id = message.pane_id.clone();
            self.enqueue(
                &pane_id,
                PaneTask::AcpHold {
                    client,
                    pane_id: message.pane_id,
                    id,
                    sighting,
                    child_id: child.child_id,
                    session_id,
                    roles: conn.roles,
                },
                host,
            );
            return;
        }

        let attach_known = host.terminal_attach_known();
        if (!seen.attached || seen.mirror)
            && (attach_known == Some(false) || (!seen.attached && attach_known.is_none()))
        {
            if seen.attached && !seen.member {
                host.send(
                    client,
                    OutgoingFrame::Error {
                        code: "input_not_ready".to_owned(),
                        message: "Terminal input is not ready. Nothing was sent.".to_owned(),
                        pane_id: Some(message.pane_id.clone()),
                    },
                );
                Self::send_input_receipt(
                    host,
                    client,
                    &message.pane_id,
                    id,
                    false,
                    Some("input_not_ready"),
                );
                return;
            }
            let pane_id = message.pane_id.clone();
            self.enqueue(
                &pane_id,
                PaneTask::HerdrText {
                    client,
                    pane_id: message.pane_id,
                    id,
                    text: message.text,
                    sighting,
                    roles: conn.roles,
                },
                host,
            );
            return;
        }

        if !seen.member || !seen.ready || seen.held {
            host.send(
                client,
                OutgoingFrame::Error {
                    code: "input_not_ready".to_owned(),
                    message: "Terminal input is not ready. Nothing was sent.".to_owned(),
                    pane_id: Some(message.pane_id.clone()),
                },
            );
            Self::send_input_receipt(
                host,
                client,
                &message.pane_id,
                id,
                false,
                Some("input_not_ready"),
            );
            return;
        }

        let stop = message.stop && message.text == "\x1b";
        let reply = !stop && message.automatic && is_single_terminal_reply(&message.text);
        let core_attach = if !message.automatic {
            matches!(sighting.pty_kind, PtyKind::CoreAttach { .. })
        } else {
            false
        };
        let cursor_key = if core_attach {
            parse_cursor_key(&message.text)
        } else {
            None
        };
        let named_now = match (cursor_key, sighting.pty_kind) {
            (
                Some(k),
                PtyKind::CoreAttach {
                    mode_current: false,
                },
            ) => cursor_key_name(k),
            _ => None,
        };
        let windows_control = sighting.pty_kind == PtyKind::WindowsControl;
        let shape_paste =
            windows_control && !message.automatic && needs_mirror_paste(&message.text);

        if (self.is_pane_busy(&message.pane_id) && !reply)
            || stop
            || named_now.is_some()
            || shape_paste
        {
            let via_attach = windows_control
                || cursor_key.is_some()
                || is_mouse_report(&message.text)
                || (message.automatic && is_terminal_reply(&message.text));
            let pane_id = message.pane_id.clone();
            self.enqueue(
                &pane_id,
                PaneTask::QueuedPtyInput {
                    client,
                    pane_id: message.pane_id,
                    id,
                    text: message.text,
                    stop,
                    automatic: message.automatic,
                    cursor_key,
                    via_attach,
                    windows_control,
                    shape_paste,
                    sighting,
                    roles: conn.roles,
                },
                host,
            );
        } else {
            if !host.sighting_write(sighting.id, &message.text, message.automatic) {
                Self::send_input_failed(host, client, &message.pane_id, id);
                return;
            }
            let now = host.now_ms();
            self.record_typed_into_pty(&message.pane_id, &message.text, now);
            if !message.automatic && !is_mouse_report(&message.text) {
                self.person_typed(&message.pane_id, host);
            }
            Self::send_input_receipt(host, client, &message.pane_id, id, true, None);
        }
    }

    /// Handles a client `keys` frame (`inputFrames.keys`).
    pub fn handle_keys(
        &mut self,
        client: ClientId,
        message: KeysFrame,
        host: &mut dyn InputLaneHost,
    ) {
        let conn = host.client_snapshot(client);
        if conn.mode == ClientRole::Observe {
            host.send(
                client,
                OutgoingFrame::Error {
                    code: "read_only".to_owned(),
                    message: "this connection is in observe mode".to_owned(),
                    pane_id: None,
                },
            );
            return;
        }
        let sighting = host.sight(client, &message.pane_id);
        let seen = host.sighting_facts(sighting.id);
        let roles = conn.roles;
        if seen.current_held {
            host.send(
                client,
                OutgoingFrame::Error {
                    code: "attach_held".to_owned(),
                    message: ATTACH_HELD_MESSAGE.to_owned(),
                    pane_id: Some(message.pane_id),
                },
            );
            return;
        }
        if !seen.origin && seen.claimed {
            host.send(
                client,
                OutgoingFrame::Error {
                    code: "input_not_ready".to_owned(),
                    message: "Terminal input is not ready. Nothing was sent.".to_owned(),
                    pane_id: Some(message.pane_id),
                },
            );
            return;
        }

        if let Some(waiting) = self.waiting_keys.get_mut(&message.pane_id)
            && !waiting.sent
            && waiting.client == client
            && waiting.sighting.origin_id == sighting.origin_id
            && waiting.sighting.pty_id == sighting.pty_id
            && waiting.sighting.claim_id == sighting.claim_id
            && waiting.roles == roles
        {
            let is_tail = self
                .pane_queues
                .get(&message.pane_id)
                .and_then(VecDeque::back)
                .is_some_and(|t| matches!(t, PaneTask::KeysBatch { batch_id } if *batch_id == waiting.batch_id));
            if is_tail {
                if waiting.keys.len() + message.keys.len() > MAX_WAITING_KEYS {
                    host.send(
                        client,
                        OutgoingFrame::Error {
                            code: "input_failed".to_owned(),
                            message: "Terminal input could not be confirmed. Check the terminal before typing again.".to_owned(),
                            pane_id: Some(message.pane_id),
                        },
                    );
                    return;
                }
                waiting.keys.extend(message.keys.iter().cloned());
                if let Some(stored) = self.key_batches.get_mut(&waiting.batch_id) {
                    stored.keys.extend(message.keys);
                }
                return;
            }
        }

        self.next_batch_id += 1;
        let batch_id = self.next_batch_id;
        let batch = WaitingKeyBatch {
            batch_id,
            pane_id: message.pane_id.clone(),
            keys: message.keys,
            client,
            sighting,
            seen_origin: seen.origin,
            seen_mirror: seen.mirror,
            roles,
            sent: false,
        };
        self.waiting_keys
            .insert(message.pane_id.clone(), batch.clone());
        self.key_batches.insert(batch_id, batch);
        self.enqueue(&message.pane_id, PaneTask::KeysBatch { batch_id }, host);
    }

    /// Handles a client `secret` frame (`inputFrames.secret`).
    pub fn handle_secret(
        &mut self,
        client: ClientId,
        mut message: SecretFrame,
        host: &mut dyn InputLaneHost,
    ) {
        let send_result = |host: &mut dyn InputLaneHost,
                           id: Option<i64>,
                           pane_id: &str,
                           ok: bool,
                           code: Option<&str>| {
            host.send(
                client,
                OutgoingFrame::SecretResult {
                    id,
                    pane_id: pane_id.to_owned(),
                    ok,
                    code: code.map(ToOwned::to_owned),
                },
            );
        };
        let secret_val = std::mem::take(&mut message.secret);
        if is_safe_int(message.id).is_none()
            || secret_prompt(&message.prompt, None, PromptSet::V3).as_deref()
                != Some(message.prompt.as_str())
            || !valid_secret(&secret_val, Some(&message.prompt))
        {
            send_result(
                host,
                message.id,
                &message.pane_id,
                false,
                Some("invalid_secret"),
            );
            return;
        }
        let conn = host.client_snapshot(client);
        if conn.mode == ClientRole::Observe {
            send_result(host, message.id, &message.pane_id, false, Some("read_only"));
            return;
        }
        let sighting = host.sight(client, &message.pane_id);
        let seen = host.sighting_facts(sighting.id);
        if !seen.member {
            send_result(
                host,
                message.id,
                &message.pane_id,
                false,
                Some("not_attached"),
            );
            return;
        }
        if seen.mirror
            && secret_val
                .chars()
                .any(|c| !(0x20..=0x7e).contains(&(c as u32)))
        {
            send_result(
                host,
                message.id,
                &message.pane_id,
                false,
                Some("invalid_secret"),
            );
            return;
        }
        if !seen.ready || seen.held {
            send_result(
                host,
                message.id,
                &message.pane_id,
                false,
                Some("input_not_ready"),
            );
            return;
        }
        if self.is_pane_busy(&message.pane_id) {
            send_result(host, message.id, &message.pane_id, false, Some("pane_busy"));
            return;
        }
        let pane_id = message.pane_id.clone();
        self.enqueue(
            &pane_id,
            PaneTask::Secret {
                client,
                id: message.id,
                pane_id: message.pane_id,
                prompt: message.prompt,
                secret: secret_val,
                sighting,
                roles: conn.roles,
            },
            host,
        );
    }

    /// Handles a client `insert` frame (`inputFrames.insert`).
    pub fn handle_insert(
        &mut self,
        client: ClientId,
        message: InsertFrame,
        host: &mut dyn InputLaneHost,
    ) {
        let Some(id) = is_safe_int(message.id) else {
            host.send(
                client,
                OutgoingFrame::Error {
                    code: "invalid_insert".to_owned(),
                    message: "id must be an integer and pane_id a string".to_owned(),
                    pane_id: None,
                },
            );
            return;
        };
        if message.pane_id.is_empty() {
            host.send(
                client,
                OutgoingFrame::Error {
                    code: "invalid_insert".to_owned(),
                    message: "id must be an integer and pane_id a string".to_owned(),
                    pane_id: None,
                },
            );
            return;
        }
        let send_res =
            |host: &mut dyn InputLaneHost, ok: bool, code: Option<&str>, msg: Option<&str>| {
                if host.client_snapshot(client).connected {
                    host.send(
                        client,
                        OutgoingFrame::InsertResult {
                            id,
                            pane_id: message.pane_id.clone(),
                            ok,
                            code: code.map(ToOwned::to_owned),
                            message: msg.map(ToOwned::to_owned),
                        },
                    );
                }
            };
        if let Some(problem) = insert_text_problem(&message.text) {
            send_res(host, false, Some(&problem.code), Some(&problem.message));
            return;
        }
        let conn = host.client_snapshot(client);
        if conn.mode == ClientRole::Observe {
            send_res(
                host,
                false,
                Some("read_only"),
                Some("this connection is in observe mode"),
            );
            return;
        }
        let sighting = host.sight(client, &message.pane_id);
        let seen = host.sighting_facts(sighting.id);
        if !seen.member {
            send_res(
                host,
                false,
                Some("not_attached"),
                Some("This connection has no terminal attached for the pane; nothing was typed"),
            );
            return;
        }
        if seen.held {
            send_res(host, false, Some("attach_held"), Some(ATTACH_HELD_MESSAGE));
            return;
        }
        if !seen.ready {
            send_res(
                host,
                false,
                Some("input_not_ready"),
                Some("Terminal input is not ready. Nothing was sent."),
            );
            return;
        }
        let arrived_at = host.now_ms();
        let pane_id = message.pane_id.clone();
        self.enqueue(
            &pane_id,
            PaneTask::Insert {
                client,
                id,
                pane_id: message.pane_id,
                text: message.text,
                sighting,
                seen_mirror: seen.mirror,
                roles: conn.roles,
                arrived_at,
            },
            host,
        );
    }

    #[allow(clippy::too_many_lines)]
    fn execute_task(&mut self, task: PaneTask, host: &mut dyn InputLaneHost) {
        match task {
            PaneTask::AcpHold {
                client,
                pane_id,
                id,
                sighting,
                child_id,
                session_id,
                roles,
            } => {
                let conn = host.client_snapshot(client);
                if !conn.connected {
                    return;
                }
                if host.authorize_socket(client).is_err() {
                    Self::send_input_failed(host, client, &pane_id, id);
                    return;
                }
                let current_child = host.acp_for_pane(&pane_id);
                let ok_child = current_child.as_ref().is_some_and(|c| {
                    c.child_id == child_id
                        && !session_id.is_empty()
                        && c.session.as_deref() == Some(session_id.as_str())
                        && c.connected
                });
                if !host.may_type(client)
                    || conn.roles != roles
                    || !typing_guards::queued_typing(&host.sighting_facts(sighting.id))
                    || !ok_child
                {
                    Self::send_input_failed(host, client, &pane_id, id);
                    return;
                }
                if host.acp_hold(child_id, &session_id).is_err() {
                    Self::send_input_failed(host, client, &pane_id, id);
                    return;
                }
                Self::send_input_receipt(host, client, &pane_id, id, true, None);
            }
            PaneTask::HerdrText {
                client,
                pane_id,
                id,
                text,
                sighting,
                roles,
            } => {
                if host.terminal_attach() {
                    Self::send_input_failed(host, client, &pane_id, id);
                    return;
                }
                let shaped = mirror_input(&text, || -> Result<Option<String>, ()> {
                    Ok(host.pane_agent_of(&pane_id))
                });
                if !typing_guards::herdr_typing(&host.sighting_facts(sighting.id)) {
                    Self::send_input_failed(host, client, &pane_id, id);
                    return;
                }
                if !host.client_snapshot(client).connected {
                    return;
                }
                if host.authorize_socket(client).is_err() {
                    Self::send_input_failed(host, client, &pane_id, id);
                    return;
                }
                let allowed_now = host.may_type(client)
                    && host.client_snapshot(client).roles == roles
                    && typing_guards::herdr_typing(&host.sighting_facts(sighting.id));
                let mut guard = || allowed_now;
                if host
                    .pane_send_text(&pane_id, &shaped, Some(&mut guard))
                    .is_err()
                {
                    Self::send_input_failed(host, client, &pane_id, id);
                    return;
                }
                self.person_typed(&pane_id, host);
                Self::send_input_receipt(host, client, &pane_id, id, true, None);
                host.poke(&pane_id);
            }
            PaneTask::QueuedPtyInput {
                client,
                pane_id,
                id,
                text,
                stop,
                automatic,
                cursor_key,
                via_attach,
                windows_control,
                shape_paste,
                sighting,
                roles,
            } => {
                let named_key_for = |h: &dyn InputLaneHost| -> Option<&'static str> {
                    match (cursor_key, h.sighting_pty_kind(sighting.id)) {
                        (
                            Some(k),
                            PtyKind::CoreAttach {
                                mode_current: false,
                            },
                        ) => cursor_key_name(k),
                        _ => None,
                    }
                };
                if stop || named_key_for(host).is_some() {
                    self.settle_after_typing(&pane_id, host);
                }
                let shaped = if shape_paste {
                    mirror_input(&text, || -> Result<Option<String>, ()> {
                        Ok(host.pane_agent_of(&pane_id))
                    })
                } else {
                    text.clone()
                };
                if !typing_guards::queued_typing(&host.sighting_facts(sighting.id)) {
                    Self::send_input_failed(host, client, &pane_id, id);
                    return;
                }
                if !host.client_snapshot(client).connected {
                    return;
                }
                if host.authorize_socket(client).is_err() {
                    Self::send_input_failed(host, client, &pane_id, id);
                    return;
                }
                let allowed_now = host.may_type(client)
                    && host.client_snapshot(client).roles == roles
                    && typing_guards::queued_typing(&host.sighting_facts(sighting.id));
                if let Some(named) = named_key_for(host) {
                    let keys = vec![named.to_owned()];
                    let mut guard = || allowed_now;
                    if host
                        .pane_send_keys(&pane_id, &keys, Some(&mut guard))
                        .is_err()
                    {
                        Self::send_input_failed(host, client, &pane_id, id);
                        return;
                    }
                    self.person_typed(&pane_id, host);
                    Self::send_input_receipt(host, client, &pane_id, id, true, None);
                    host.poke(&pane_id);
                    return;
                }
                if via_attach {
                    if !allowed_now || !host.sighting_write(sighting.id, &shaped, automatic) {
                        Self::send_input_failed(host, client, &pane_id, id);
                        return;
                    }
                    let now = host.now_ms();
                    self.record_typed_into_pty(&pane_id, &text, now);
                    if cursor_key.is_some()
                        || (windows_control && !automatic && !is_mouse_report(&text))
                    {
                        self.person_typed(&pane_id, host);
                    }
                    Self::send_input_receipt(host, client, &pane_id, id, true, None);
                    return;
                }
                let mut guard = || allowed_now;
                if host
                    .pane_send_text(&pane_id, &text, Some(&mut guard))
                    .is_err()
                {
                    Self::send_input_failed(host, client, &pane_id, id);
                    return;
                }
                self.person_typed(&pane_id, host);
                Self::send_input_receipt(host, client, &pane_id, id, true, None);
                if stop {
                    let now = host.now_ms();
                    self.record_typed_into_pty(&pane_id, &text, now);
                }
            }
            PaneTask::KeysBatch { batch_id } => {
                let Some(batch) = self.key_batches.remove(&batch_id) else {
                    return;
                };
                if let Some(w) = self.waiting_keys.get_mut(&batch.pane_id)
                    && w.batch_id == batch_id
                {
                    w.sent = true;
                }
                if batch.seen_origin && !batch.seen_mirror {
                    self.settle_after_typing(&batch.pane_id, host);
                }
                let facts = host.sighting_facts(batch.sighting.id);
                if facts.origin
                    && (!facts.same_attachment
                        || !facts.same_pty
                        || !facts.same_claim
                        || !facts.member)
                {
                    if host.client_snapshot(batch.client).connected {
                        host.send(
                            batch.client,
                            OutgoingFrame::Error {
                                code: "input_failed".to_owned(),
                                message: "Terminal input could not be confirmed. Check the terminal before typing again.".to_owned(),
                                pane_id: Some(batch.pane_id.clone()),
                            },
                        );
                    }
                    self.cleanup_waiting_batch(&batch.pane_id, batch_id);
                    return;
                }
                if facts.origin && !facts.ready {
                    if host.client_snapshot(batch.client).connected {
                        host.send(
                            batch.client,
                            OutgoingFrame::Error {
                                code: "input_not_ready".to_owned(),
                                message: "Terminal input is not ready. Nothing was sent."
                                    .to_owned(),
                                pane_id: Some(batch.pane_id.clone()),
                            },
                        );
                    }
                    self.cleanup_waiting_batch(&batch.pane_id, batch_id);
                    return;
                }
                if facts.current_held {
                    host.send(
                        batch.client,
                        OutgoingFrame::Error {
                            code: "attach_held".to_owned(),
                            message: ATTACH_HELD_MESSAGE.to_owned(),
                            pane_id: Some(batch.pane_id.clone()),
                        },
                    );
                    self.cleanup_waiting_batch(&batch.pane_id, batch_id);
                    return;
                }
                if !host.client_snapshot(batch.client).connected {
                    self.cleanup_waiting_batch(&batch.pane_id, batch_id);
                    return;
                }
                if host.authorize_socket(batch.client).is_err() {
                    self.cleanup_waiting_batch(&batch.pane_id, batch_id);
                    return;
                }
                let allowed_now = host.may_type(batch.client)
                    && host.client_snapshot(batch.client).roles == batch.roles
                    && typing_guards::keys(&host.sighting_facts(batch.sighting.id));
                let mut guard = || allowed_now;
                match host.pane_send_keys(&batch.pane_id, &batch.keys, Some(&mut guard)) {
                    Ok(()) => {
                        self.person_typed(&batch.pane_id, host);
                        host.poke(&batch.pane_id);
                    }
                    Err(err) if err.code == "cancelled" => {
                        if host.client_snapshot(batch.client).connected {
                            host.send(
                                batch.client,
                                OutgoingFrame::Error {
                                    code: "input_failed".to_owned(),
                                    message: "Terminal input could not be confirmed. Check the terminal before typing again.".to_owned(),
                                    pane_id: Some(batch.pane_id.clone()),
                                },
                            );
                        }
                    }
                    Err(_) => {}
                }
                self.cleanup_waiting_batch(&batch.pane_id, batch_id);
            }
            PaneTask::Secret {
                client,
                id,
                pane_id,
                prompt,
                secret,
                sighting,
                roles,
            } => {
                let send_res = |host: &mut dyn InputLaneHost, ok: bool, code: Option<&str>| {
                    host.send(
                        client,
                        OutgoingFrame::SecretResult {
                            id,
                            pane_id: pane_id.clone(),
                            ok,
                            code: code.map(ToOwned::to_owned),
                        },
                    );
                };
                let Ok(screen) = host.pane_read_detection(&pane_id) else {
                    send_res(host, false, Some("secret_failed"));
                    return;
                };
                let conn = host.client_snapshot(client);
                if conn.closing || conn.mode == ClientRole::Observe || conn.roles != roles {
                    send_res(host, false, Some("read_only"));
                    return;
                }
                if host.authorize_socket(client).is_err() {
                    send_res(host, false, Some("secret_failed"));
                    return;
                }
                let facts = host.sighting_facts(sighting.id);
                if !facts.member || !facts.same_attachment || !facts.same_claim {
                    send_res(host, false, Some("not_attached"));
                    return;
                }
                if !facts.ready || facts.held || !facts.same_pty {
                    send_res(host, false, Some("input_not_ready"));
                    return;
                }
                let cols = facts.cols.map(|c| c as usize);
                if secret_prompt(&screen, cols, PromptSet::V3).as_deref() != Some(prompt.as_str()) {
                    send_res(host, false, Some("prompt_changed"));
                    return;
                }
                if facts.mirror {
                    let allowed_now = host.may_type(client)
                        && host.client_snapshot(client).roles == roles
                        && typing_guards::mirror_secret(&host.sighting_facts(sighting.id));
                    if !secret.is_empty() {
                        let mut guard = || allowed_now;
                        if let Err(err) = host.pane_send_text(&pane_id, &secret, Some(&mut guard)) {
                            if err.code == "cancelled" {
                                send_res(host, false, Some("not_attached"));
                            } else {
                                send_res(host, false, Some("secret_failed"));
                            }
                            return;
                        }
                    }
                    let enter = vec!["Enter".to_owned()];
                    let allowed_enter = host.may_type(client)
                        && host.client_snapshot(client).roles == roles
                        && typing_guards::mirror_secret(&host.sighting_facts(sighting.id));
                    let mut guard = || allowed_enter;
                    if let Err(err) = host.pane_send_keys(&pane_id, &enter, Some(&mut guard)) {
                        if err.code == "cancelled" {
                            let backspaces =
                                vec!["Backspace".to_owned(); secret.encode_utf16().count()];
                            let _ = host.pane_send_keys(&pane_id, &backspaces, None);
                            let c2 = host.client_snapshot(client);
                            let code = if c2.closing || c2.roles != roles {
                                "read_only"
                            } else {
                                "not_attached"
                            };
                            send_res(host, false, Some(code));
                        } else {
                            send_res(host, false, Some("secret_failed"));
                        }
                        return;
                    }
                } else {
                    let line = format!("{secret}\r");
                    if !host.sighting_write(sighting.id, &line, false) {
                        send_res(host, false, Some("input_not_ready"));
                        return;
                    }
                }
                self.person_typed(&pane_id, host);
                send_res(host, true, None);
            }
            PaneTask::Insert {
                client,
                id,
                pane_id,
                text,
                sighting,
                seen_mirror,
                roles,
                arrived_at,
            } => {
                let send_res = |host: &mut dyn InputLaneHost,
                                ok: bool,
                                code: Option<&str>,
                                msg: Option<&str>| {
                    if host.client_snapshot(client).connected {
                        host.send(
                            client,
                            OutgoingFrame::InsertResult {
                                id,
                                pane_id: pane_id.clone(),
                                ok,
                                code: code.map(ToOwned::to_owned),
                                message: msg.map(ToOwned::to_owned),
                            },
                        );
                    }
                };
                let standing = |host: &dyn InputLaneHost| -> Option<&'static str> {
                    let c = host.client_snapshot(client);
                    if !c.connected
                        || c.closing
                        || c.roles != roles
                        || c.mode == ClientRole::Observe
                    {
                        return Some("read_only");
                    }
                    let facts = host.sighting_facts(sighting.id);
                    if !facts.member || !facts.same_attachment || !facts.same_claim {
                        return Some("not_attached");
                    }
                    if facts.held {
                        return Some("attach_held");
                    }
                    if !facts.ready || !facts.same_pty {
                        return Some("input_not_ready");
                    }
                    if host.now_ms().saturating_sub(arrived_at) > INSERT_DEADLINE_MS {
                        return Some("insert_timeout");
                    }
                    None
                };
                let refuse = |host: &mut dyn InputLaneHost, code: &str| {
                    let msg = match code {
                        "insert_timeout" => {
                            "The text waited too long behind earlier input; nothing was typed"
                        }
                        "attach_held" => ATTACH_HELD_MESSAGE,
                        "read_only" => {
                            "This connection may no longer type into the pane; nothing was typed"
                        }
                        _ => {
                            "The pane's terminal changed before the text was typed; nothing was typed"
                        }
                    };
                    send_res(host, false, Some(code), Some(msg));
                };
                if !seen_mirror {
                    self.settle_after_typing(&pane_id, host);
                }
                if let Some(lost) = standing(host) {
                    refuse(host, lost);
                    return;
                }
                let Ok(screen) = host.pane_read_detection(&pane_id) else {
                    send_res(
                        host,
                        false,
                        Some("pane_read_failed"),
                        Some("The pane's screen could not be read; nothing was typed"),
                    );
                    return;
                };
                if let Some(lost) = standing(host) {
                    refuse(host, lost);
                    return;
                }
                let cols = host.sighting_facts(sighting.id).cols.map(|c| c as usize);
                if secret_prompt(&screen, cols, PromptSet::V3).is_some() {
                    send_res(
                        host,
                        false,
                        Some("secret_prompt"),
                        Some("The terminal is asking for a password; nothing was typed"),
                    );
                    return;
                }
                if host.authorize_socket(client).is_err() {
                    send_res(
                        host,
                        false,
                        Some("insert_failed"),
                        Some(
                            "The terminal did not confirm the text. Check it before inserting again.",
                        ),
                    );
                    return;
                }
                let allowed_now = host.may_type(client)
                    && standing(host).is_none()
                    && typing_guards::queued_typing(&host.sighting_facts(sighting.id));
                let mut guard = || allowed_now;
                if let Err(err) = host.pane_send_text(&pane_id, &text, Some(&mut guard)) {
                    if err.code == "cancelled" {
                        let lost = standing(host).unwrap_or("not_attached");
                        refuse(host, lost);
                    } else {
                        send_res(
                            host,
                            false,
                            Some("insert_failed"),
                            Some(
                                "The terminal did not confirm the text. Check it before inserting again.",
                            ),
                        );
                    }
                    return;
                }
                self.person_typed(&pane_id, host);
                host.poke(&pane_id);
                send_res(host, true, None, None);
            }
        }
    }

    fn cleanup_waiting_batch(&mut self, pane_id: &str, batch_id: u64) {
        if self
            .waiting_keys
            .get(pane_id)
            .is_some_and(|w| w.batch_id == batch_id)
        {
            self.waiting_keys.remove(pane_id);
        }
    }
}
