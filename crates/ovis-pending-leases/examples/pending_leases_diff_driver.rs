#![allow(clippy::type_complexity, clippy::field_reassign_with_default)]
//! Differential test driver for `ovis-pending-leases`.
//!
//! Reads JSONL commands on stdin, drives `PendingController` against a deterministic
//! in-memory `DiffHost`, and emits one normalized JSONL response per command on stdout.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, Write};

use ovis_core_composer_input::{
    ClientId, ComposerPane, PaneReadFormat, PaneReadSource, SightingId,
};
use ovis_core_terminals::SightingFacts;
use ovis_herdr_client::{HerdrError, PaneProcessInfo, PaneProcessInfoProcess};
use ovis_pane_state::types::{AgentSessionInfo, AgentStatus as PaneAgentStatus};
use ovis_pending_leases::{
    AgentStatus, FIRST_MESSAGE_OWNER, Fault, FirstMessageRequester, ImmediateSubmitRequest,
    ImmediateSubmitResult, PendingActionFrame, PendingActionKind, PendingController,
    PendingLeasesHost, PendingOwner, PendingQueueConfig, PendingQueueError, PendingQueueHost,
    PendingServerFrame, PendingState, PendingWaiting, SightingSnapshot, SubmitFrame,
};
use serde::{Deserialize, Serialize};

#[derive(Clone)]
struct ClientState {
    id: ClientId,
    present: bool,
    closing: bool,
    observe: bool,
    revoked: bool,
    device_id: Option<String>,
    connection_id: String,
    command_browser: Option<String>,
    managed_receipts: bool,
    attached: BTreeSet<String>,
    resume_ids: BTreeMap<String, String>,
    frames: Vec<PendingServerFrame>,
}

impl ClientState {
    fn new(id: ClientId, idx: usize) -> Self {
        Self {
            id,
            present: true,
            closing: false,
            observe: false,
            revoked: false,
            device_id: Some(format!("dev-{idx}")),
            connection_id: format!("conn-{idx}"),
            command_browser: Some(format!("br-{idx}")),
            managed_receipts: true,
            attached: BTreeSet::new(),
            resume_ids: BTreeMap::new(),
            frames: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct PaneState {
    exists: bool,
    agent: String,
    status: PaneAgentStatus,
    session: Option<String>,
    terminal_id: String,
    process_pid: u64,
    process_birth: i64,
    screen_text: String,
    attachment_held: bool,
    typed_into: u64,
    omp_starting_until: Option<u64>,
    omp_reported: bool,
}

impl PaneState {
    fn new(pane_id: &str, agent: &str, pid: u64, birth: i64) -> Self {
        Self {
            exists: true,
            agent: agent.to_owned(),
            status: PaneAgentStatus::Working,
            session: Some(format!("sess-{pane_id}-1")),
            terminal_id: pane_id.to_owned(),
            process_pid: pid,
            process_birth: birth,
            screen_text: String::new(),
            attachment_held: false,
            typed_into: 0,
            omp_starting_until: None,
            omp_reported: true,
        }
    }

    fn to_composer_pane(&self, pane_id: &str) -> ComposerPane {
        let agent_session = if self.agent == "omp" && self.omp_reported {
            Some(AgentSessionInfo {
                agent: "omp".to_owned(),
                kind: "session".to_owned(),
                source: "herdr:omp".to_owned(),
                value: self.session.clone().unwrap_or_else(|| "omp-s1".to_owned()),
            })
        } else {
            self.session.as_ref().map(|s| AgentSessionInfo {
                agent: self.agent.clone(),
                kind: "session".to_owned(),
                source: "test".to_owned(),
                value: s.clone(),
            })
        };
        ComposerPane {
            pane_id: pane_id.to_owned(),
            workspace_id: "w1".to_owned(),
            tab_id: "t1".to_owned(),
            terminal_id: self.terminal_id.clone(),
            focused: false,
            agent: Some(self.agent.clone()),
            agent_status: self.status.clone(),
            agent_session,
            cwd: Some("/tmp/ovis-diff".to_owned()),
            scroll: None,
        }
    }
}

struct DiffHost {
    now_ms: u64,
    elapsed_ms: u64,
    next_sighting_id: SightingId,
    next_uuid_seq: u64,
    sighting_map: BTreeMap<SightingId, (ClientId, String)>,
    clients: BTreeMap<ClientId, ClientState>,
    panes: BTreeMap<String, PaneState>,
    writes: Vec<(String, String)>,
    immediate_calls: Vec<(String, String)>,
}

impl DiffHost {
    fn new(p1_agent: &str, p2_agent: &str) -> Self {
        let mut clients = BTreeMap::new();
        let mut c1 = ClientState::new(1, 1);
        c1.attached.insert("p1".to_owned());
        c1.attached.insert("p2".to_owned());
        let mut c2 = ClientState::new(2, 2);
        c2.attached.insert("p1".to_owned());
        clients.insert(1, c1);
        clients.insert(2, c2);

        let mut panes = BTreeMap::new();
        panes.insert("p1".to_owned(), PaneState::new("p1", p1_agent, 41001, 1000));
        panes.insert("p2".to_owned(), PaneState::new("p2", p2_agent, 42001, 2000));

        Self {
            now_ms: 10_000,
            elapsed_ms: 10_000,
            next_sighting_id: 1,
            next_uuid_seq: 1,
            sighting_map: BTreeMap::new(),
            clients,
            panes,
            writes: Vec::new(),
            immediate_calls: Vec::new(),
        }
    }

    fn pane_composer(&self, pane_id: &str) -> Option<ComposerPane> {
        self.panes
            .get(pane_id)
            .filter(|p| p.exists)
            .map(|p| p.to_composer_pane(pane_id))
    }

    fn facts_for(&self, client: ClientId, pane_id: &str) -> SightingFacts {
        let attached = self
            .clients
            .get(&client)
            .is_some_and(|c| c.attached.contains(pane_id));
        let held = self.panes.get(pane_id).is_some_and(|p| p.attachment_held);
        SightingFacts {
            attached,
            origin: attached,
            same_attachment: true,
            same_pty: true,
            same_claim: true,
            claimed: attached,
            member: attached,
            ready: attached,
            held,
            current_held: held,
            mirror: false,
            cols: Some(80),
        }
    }
}

impl PendingQueueHost for DiffHost {
    fn now_ms(&self) -> u64 {
        self.now_ms
    }

    fn elapsed_ms(&self) -> u64 {
        self.elapsed_ms
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.now_ms = self.now_ms.saturating_add(ms);
        self.elapsed_ms = self.elapsed_ms.saturating_add(ms);
    }

    fn platform(&self) -> &str {
        "linux"
    }

    fn next_uuid(&mut self) -> String {
        let n = self.next_uuid_seq;
        self.next_uuid_seq += 1;
        format!("00000000-0000-4000-8000-{n:012x}")
    }

    fn client_snapshot(&mut self) -> Result<Vec<ComposerPane>, HerdrError> {
        Ok(self
            .panes
            .iter()
            .filter(|(_, p)| p.exists)
            .map(|(id, p)| p.to_composer_pane(id))
            .collect())
    }

    fn pane_get(&mut self, pane_id: &str) -> Result<ComposerPane, HerdrError> {
        self.pane_composer(pane_id)
            .ok_or_else(|| HerdrError::new("pane_not_found", format!("pane {pane_id} not found")))
    }

    fn pane_process_info(&mut self, pane_id: &str) -> Result<Option<PaneProcessInfo>, HerdrError> {
        let Some(p) = self.panes.get(pane_id).filter(|p| p.exists) else {
            return Err(HerdrError::new(
                "pane_not_found",
                format!("pane {pane_id} not found"),
            ));
        };
        Ok(Some(PaneProcessInfo {
            pane_id: pane_id.to_owned(),
            shell_pid: Some(40000),
            foreground_process_group_id: Some(p.process_pid),
            tty: None,
            foreground_processes: vec![PaneProcessInfoProcess {
                pid: p.process_pid,
                name: p.agent.clone(),
                argv0: None,
                argv: Some(vec![p.agent.clone()]),
                cmdline: None,
                cwd: None,
            }],
        }))
    }

    fn pane_read(
        &mut self,
        pane_id: &str,
        _source: PaneReadSource,
        _format: PaneReadFormat,
        _lines: Option<usize>,
    ) -> Result<String, HerdrError> {
        let Some(p) = self.panes.get(pane_id).filter(|p| p.exists) else {
            return Err(HerdrError::new(
                "pane_not_found",
                format!("pane {pane_id} not found"),
            ));
        };
        Ok(p.screen_text.clone())
    }

    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new(
                "cancelled",
                "herdr pane.send_text was not sent: the sender may no longer send",
            ));
        }
        if !self.panes.get(pane_id).is_some_and(|p| p.exists) {
            return Err(HerdrError::new(
                "pane_not_found",
                format!("pane {pane_id} not found"),
            ));
        }
        self.writes.push((pane_id.to_owned(), text.to_owned()));
        Ok(())
    }

    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new(
                "cancelled",
                "herdr pane.send_keys was not sent: the sender may no longer send",
            ));
        }
        if !self.panes.get(pane_id).is_some_and(|p| p.exists) {
            return Err(HerdrError::new(
                "pane_not_found",
                format!("pane {pane_id} not found"),
            ));
        }
        self.writes.push((pane_id.to_owned(), keys.join(",")));
        Ok(())
    }

    fn process_started_at(&mut self, pid: i64) -> Option<i64> {
        for p in self.panes.values() {
            if p.exists && p.process_pid as i64 == pid {
                return Some(p.process_birth);
            }
        }
        Some(1000)
    }

    fn authorize_pending(
        &mut self,
        _owner: ClientId,
        _pane_id: &str,
        _lease: &ovis_pending_leases::PendingLease,
    ) -> Result<(), PendingQueueError> {
        Ok(())
    }

    fn last_typed_ms(&self, _pane_id: &str) -> u64 {
        0
    }

    fn typed_into(&self, pane_id: &str) -> u64 {
        self.panes.get(pane_id).map_or(0, |p| p.typed_into)
    }

    fn omp_starting_until(
        &mut self,
        pane_id: &str,
        _pane: &ComposerPane,
    ) -> Result<Option<u64>, PendingQueueError> {
        Ok(self.panes.get(pane_id).and_then(|p| p.omp_starting_until))
    }
}

impl PendingLeasesHost for DiffHost {
    fn all_clients(&self) -> Vec<ClientId> {
        self.clients
            .values()
            .filter(|c| c.present)
            .map(|c| c.id)
            .collect()
    }

    fn has_client(&self, client: ClientId) -> bool {
        self.clients.get(&client).is_some_and(|c| c.present)
    }

    fn is_closing(&self, client: ClientId) -> bool {
        self.clients.get(&client).is_none_or(|c| c.closing)
    }

    fn is_observe_mode(&self, client: ClientId) -> bool {
        self.clients.get(&client).is_some_and(|c| c.observe)
    }

    fn is_client_attached(&self, client: ClientId, pane_id: &str) -> bool {
        self.clients
            .get(&client)
            .is_some_and(|c| c.attached.contains(pane_id))
    }

    fn client_device_id(&self, client: ClientId) -> Option<String> {
        self.clients.get(&client).and_then(|c| c.device_id.clone())
    }

    fn client_connection_id(&self, client: ClientId) -> Option<String> {
        self.clients.get(&client).map(|c| c.connection_id.clone())
    }

    fn client_command_browser(&self, client: ClientId) -> Option<String> {
        self.clients
            .get(&client)
            .and_then(|c| c.command_browser.clone())
    }

    fn client_receipt_resume_id(&self, client: ClientId, pane_id: &str) -> Option<String> {
        self.clients
            .get(&client)
            .and_then(|c| c.resume_ids.get(pane_id).cloned())
    }

    fn client_is_bridge(&self, _client: ClientId) -> bool {
        false
    }

    fn client_managed_receipts(&self, client: ClientId) -> bool {
        self.clients
            .get(&client)
            .is_some_and(|c| c.managed_receipts)
    }

    fn authorize_socket(&mut self, client: ClientId) -> Result<(), PendingQueueError> {
        let Some(c) = self.clients.get(&client) else {
            return Err(PendingQueueError::herdr("unauthorized", "unknown client"));
        };
        if c.revoked {
            return Err(PendingQueueError::herdr("unauthorized", "access revoked"));
        }
        if c.observe {
            return Err(PendingQueueError::herdr(
                "read_only",
                "this connection is in observe mode",
            ));
        }
        Ok(())
    }

    fn sight(&mut self, client: ClientId, pane_id: &str) -> SightingSnapshot {
        let id = self.next_sighting_id;
        self.next_sighting_id += 1;
        self.sighting_map.insert(id, (client, pane_id.to_owned()));
        SightingSnapshot {
            sighting_id: id,
            facts: self.facts_for(client, pane_id),
            windows: false,
        }
    }

    fn sighting_facts(&mut self, sighting_id: SightingId) -> SightingFacts {
        if let Some((cid, pid)) = self.sighting_map.get(&sighting_id).cloned() {
            self.facts_for(cid, &pid)
        } else {
            SightingFacts {
                attached: false,
                origin: false,
                same_attachment: false,
                same_pty: false,
                same_claim: false,
                claimed: false,
                member: false,
                ready: false,
                held: false,
                current_held: false,
                mirror: false,
                cols: None,
            }
        }
    }

    fn attachment_held(&self, pane_id: &str) -> bool {
        self.panes.get(pane_id).is_some_and(|p| p.attachment_held)
    }

    fn send_frame(&mut self, client: ClientId, frame: PendingServerFrame) {
        if let Some(c) = self.clients.get_mut(&client) {
            c.frames.push(frame);
        }
    }

    fn submit_immediate(
        &mut self,
        req: ImmediateSubmitRequest<'_>,
        on_sending: &mut dyn FnMut(),
    ) -> Result<ImmediateSubmitResult, PendingQueueError> {
        if !self.panes.get(req.pane_id).is_some_and(|p| p.exists) {
            return Err(PendingQueueError::herdr(
                "pane_not_found",
                format!("pane {} not found", req.pane_id),
            ));
        }
        on_sending();
        self.immediate_calls
            .push((req.pane_id.to_owned(), req.text.to_owned()));
        Ok(ImmediateSubmitResult {
            codex_turn_token: None,
            after_write_failure: false,
        })
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    Reset {
        p1_agent: String,
        p2_agent: String,
    },
    SetPaneState {
        pane_id: String,
        status: Option<String>,
        session: Option<Option<String>>,
        process_pid: Option<u64>,
        process_birth: Option<i64>,
        screen_text: Option<String>,
        attachment_held: Option<bool>,
        exists: Option<bool>,
    },
    SetClientState {
        client: u64,
        pane_id: Option<String>,
        attached: Option<bool>,
        observe: Option<bool>,
        revoked: Option<bool>,
    },
    Submit {
        client: u64,
        id: i64,
        pane_id: String,
        text: String,
        delivery: Option<String>,
        command_key: Option<String>,
        resend_slot: Option<usize>,
        agent_only: Option<bool>,
    },
    PendingAction {
        client: u64,
        id: i64,
        pane_id: String,
        owner_kind: String,
        slot: usize,
        action: String,
        withdrawal_only: Option<bool>,
    },
    HoldPending {
        client: u64,
        pane_id: Option<String>,
    },
    HoldPendingPane {
        pane_id: String,
        code: String,
        message: String,
    },
    MovePendingPane {
        from: String,
        to: String,
    },
    AskAndQueueFirst {
        requester: Option<u64>,
        pane_id: String,
        text: String,
        mutate_before_queue: Option<String>,
    },
    StatusAndDrain {
        pane_id: String,
        status: String,
    },
    Attached {
        client: u64,
        pane_id: String,
        resume_id: Option<String>,
    },
    CloseConnection {
        client: u64,
    },
}

#[derive(Serialize)]
struct NormMsg {
    text: String,
    state: String,
    error_code: Option<String>,
    agent_only: bool,
    waiting: Option<String>,
}

#[derive(Serialize)]
struct StepSnapshot {
    ok: bool,
    reply_ok: Option<bool>,
    reply_code: Option<String>,
    reply_replayed: Option<bool>,
    reply_typed_now: Option<bool>,
    reply_pending_state: Option<String>,
    writes: Vec<(String, String)>,
    immediate_calls: Vec<(String, String)>,
    c1_p1: Vec<NormMsg>,
    c1_p2: Vec<NormMsg>,
    c2_p1: Vec<NormMsg>,
    c2_p2: Vec<NormMsg>,
    first_p1: Vec<NormMsg>,
    first_p2: Vec<NormMsg>,
}

fn parse_pane_status(s: &str) -> PaneAgentStatus {
    match s {
        "idle" => PaneAgentStatus::Idle,
        "blocked" => PaneAgentStatus::Blocked,
        _ => PaneAgentStatus::Working,
    }
}

fn parse_agent_status(s: &str) -> AgentStatus {
    match s {
        "idle" => AgentStatus::Idle,
        "blocked" => AgentStatus::Blocked,
        _ => AgentStatus::Working,
    }
}

fn state_str(s: PendingState) -> String {
    match s {
        PendingState::Queued => "queued".to_owned(),
        PendingState::Sending => "sending".to_owned(),
        PendingState::Held => "held".to_owned(),
        PendingState::Uncertain => "uncertain".to_owned(),
    }
}

fn waiting_str(w: PendingWaiting) -> String {
    serde_json::to_value(w)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn list_norm(ctrl: &PendingController, owner: &PendingOwner, pane_id: &str) -> Vec<NormMsg> {
    ctrl.pending
        .list(owner, pane_id)
        .into_iter()
        .map(|m| NormMsg {
            text: m.text,
            state: state_str(m.state),
            error_code: m.error.map(|e| e.code),
            agent_only: m.agent_only.unwrap_or(false),
            waiting: m.waiting.map(waiting_str),
        })
        .collect()
}

fn snapshot(
    ctrl: &PendingController,
    host: &DiffHost,
    reply: Option<(
        bool,
        Option<String>,
        Option<bool>,
        Option<bool>,
        Option<String>,
    )>,
) -> StepSnapshot {
    let (reply_ok, reply_code, reply_replayed, reply_typed_now, reply_pending_state) = match reply {
        Some((ok, code, replayed, typed_now, pstate)) => {
            (Some(ok), code, replayed, typed_now, pstate)
        }
        None => (None, None, None, None, None),
    };
    StepSnapshot {
        ok: true,
        reply_ok,
        reply_code,
        reply_replayed,
        reply_typed_now,
        reply_pending_state,
        writes: host.writes.clone(),
        immediate_calls: host.immediate_calls.clone(),
        c1_p1: list_norm(ctrl, &PendingOwner::Client(1), "p1"),
        c1_p2: list_norm(ctrl, &PendingOwner::Client(1), "p2"),
        c2_p1: list_norm(ctrl, &PendingOwner::Client(2), "p1"),
        c2_p2: list_norm(ctrl, &PendingOwner::Client(2), "p2"),
        first_p1: list_norm(ctrl, &FIRST_MESSAGE_OWNER, "p1"),
        first_p2: list_norm(ctrl, &FIRST_MESSAGE_OWNER, "p2"),
    }
}

fn make_controller() -> PendingController {
    let mut cfg = PendingQueueConfig::default();
    cfg.submit_delay_ms = 0;
    cfg.typed_settle_ms = 0;
    PendingController::new(cfg)
}

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    let mut host = DiffHost::new("codex", "claude");
    let mut ctrl = make_controller();

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let cmd: Command = match serde_json::from_str(&line) {
            Ok(c) => c,
            Err(e) => {
                let _ = writeln!(stdout, "{{\"ok\":false,\"error\":{:?}}}", e.to_string());
                let _ = stdout.flush();
                continue;
            }
        };

        host.now_ms = host.now_ms.saturating_add(1);
        host.elapsed_ms = host.elapsed_ms.saturating_add(1);
        let mut reply: Option<(
            bool,
            Option<String>,
            Option<bool>,
            Option<bool>,
            Option<String>,
        )> = None;

        match cmd {
            Command::Reset { p1_agent, p2_agent } => {
                host = DiffHost::new(&p1_agent, &p2_agent);
                ctrl = make_controller();
            }
            Command::SetPaneState {
                pane_id,
                status,
                session,
                process_pid,
                process_birth,
                screen_text,
                attachment_held,
                exists,
            } => {
                if let Some(p) = host.panes.get_mut(&pane_id) {
                    if let Some(st) = status {
                        p.status = parse_pane_status(&st);
                    }
                    if let Some(sess) = session {
                        p.session = sess;
                    }
                    if let Some(pid) = process_pid {
                        p.process_pid = pid;
                    }
                    if let Some(birth) = process_birth {
                        p.process_birth = birth;
                    }
                    if let Some(txt) = screen_text {
                        p.screen_text = txt;
                    }
                    if let Some(h) = attachment_held {
                        p.attachment_held = h;
                    }
                    if let Some(ex) = exists {
                        p.exists = ex;
                    }
                }
            }
            Command::SetClientState {
                client,
                pane_id,
                attached,
                observe,
                revoked,
            } => {
                if let Some(c) = host.clients.get_mut(&client) {
                    if let (Some(pid), Some(att)) = (pane_id, attached) {
                        if att {
                            c.attached.insert(pid);
                        } else {
                            c.attached.remove(&pid);
                        }
                    }
                    if let Some(obs) = observe {
                        c.observe = obs;
                    }
                    if let Some(rev) = revoked {
                        c.revoked = rev;
                    }
                }
            }
            Command::Submit {
                client,
                id,
                pane_id,
                text,
                delivery,
                command_key,
                resend_slot,
                agent_only,
            } => {
                let resend_id = resend_slot.map(|slot| {
                    ctrl.pending
                        .list(&PendingOwner::Client(client), &pane_id)
                        .get(slot)
                        .map_or_else(|| "missing-id".to_owned(), |m| m.id.clone())
                });
                let mut frame =
                    SubmitFrame::new(id, pane_id.clone(), text.clone(), text.clone(), None);
                frame.delivery = delivery;
                frame.command_key = command_key;
                frame.resend_id = resend_id;
                frame.agent_only = agent_only;

                let before_len = host.clients.get(&client).map_or(0, |c| c.frames.len());
                ctrl.handle_submit(&mut host, client, &frame);
                if let Some(c) = host.clients.get(&client) {
                    for f in &c.frames[before_len..] {
                        match f {
                            PendingServerFrame::SubmitResult {
                                id: fid,
                                ok,
                                code,
                                replayed,
                                typed_now,
                                pending,
                                ..
                            } if *fid == id => {
                                reply = Some((
                                    *ok,
                                    code.clone(),
                                    *replayed,
                                    *typed_now,
                                    pending.as_ref().map(|p| state_str(p.state)),
                                ));
                            }
                            PendingServerFrame::Error { code, .. } => {
                                reply = Some((false, Some(code.clone()), None, None, None));
                            }
                            _ => {}
                        }
                    }
                }
            }
            Command::PendingAction {
                client,
                id,
                pane_id,
                owner_kind,
                slot,
                action,
                withdrawal_only,
            } => {
                let owner = if owner_kind == "first" {
                    FIRST_MESSAGE_OWNER
                } else {
                    PendingOwner::Client(client)
                };
                let pending_id = ctrl
                    .pending
                    .list(&owner, &pane_id)
                    .get(slot)
                    .map_or_else(|| "nonexistent-msg".to_owned(), |m| m.id.clone());
                let kind = if action == "discard" {
                    PendingActionKind::Discard
                } else {
                    PendingActionKind::Steer
                };
                let mut frame = PendingActionFrame::new(id, pane_id, pending_id, kind);
                frame.withdrawal_only = withdrawal_only;

                let before_len = host.clients.get(&client).map_or(0, |c| c.frames.len());
                ctrl.handle_pending_action(&mut host, client, &frame);
                if let Some(c) = host.clients.get(&client) {
                    for f in &c.frames[before_len..] {
                        match f {
                            PendingServerFrame::PendingResult {
                                id: fid, ok, code, ..
                            } if *fid == id => {
                                reply = Some((*ok, code.clone(), None, None, None));
                            }
                            PendingServerFrame::Error { code, .. } => {
                                reply = Some((false, Some(code.clone()), None, None, None));
                            }
                            _ => {}
                        }
                    }
                }
            }
            Command::HoldPending { client, pane_id } => {
                ctrl.hold_pending(&mut host, client, pane_id.as_deref());
            }
            Command::HoldPendingPane {
                pane_id,
                code,
                message,
            } => {
                ctrl.hold_pending_pane(&mut host, &pane_id, Fault::new(code, message));
            }
            Command::MovePendingPane { from, to } => {
                ctrl.move_pending_pane(&mut host, &from, &to);
            }
            Command::AskAndQueueFirst {
                requester,
                pane_id,
                text,
                mutate_before_queue,
            } => {
                let req_conn = requester.and_then(|c| host.client_connection_id(c));
                let ask = ctrl.ask_first_message(&host, req_conn.as_deref());
                ctrl.first_messages.at(ask, &pane_id);
                if let Some(mut_kind) = mutate_before_queue.as_deref() {
                    match mut_kind {
                        "observe" => {
                            if let Some(c) = requester {
                                if let Some(cl) = host.clients.get_mut(&c) {
                                    cl.observe = true;
                                }
                                ctrl.hold_pending(&mut host, c, None);
                            }
                        }
                        "detach" => {
                            if let Some(c) = requester {
                                if let Some(cl) = host.clients.get_mut(&c) {
                                    cl.attached.remove(&pane_id);
                                }
                                ctrl.hold_pending(&mut host, c, Some(&pane_id));
                            }
                        }
                        "pane_gone" => {
                            ctrl.hold_pending_pane(
                                &mut host,
                                &pane_id,
                                Fault::new("pane_not_found", "The pane ended"),
                            );
                        }
                        _ => {}
                    }
                }
                let res = ctrl.queue_first_message(
                    &mut host,
                    &pane_id,
                    &text,
                    "agent",
                    FirstMessageRequester::Ask(ask),
                    None,
                );
                match res {
                    Ok(msg) => {
                        reply = Some((true, None, None, None, Some(state_str(msg.state))));
                    }
                    Err(e) => {
                        let f = match e {
                            PendingQueueError::Herdr(h) => h.code,
                            PendingQueueError::PendingInput(pi) => pi.code,
                            PendingQueueError::Composer(ce) => {
                                ce.code().unwrap_or("error").to_owned()
                            }
                            _ => "error".to_owned(),
                        };
                        reply = Some((false, Some(f), None, None, None));
                    }
                }
            }
            Command::StatusAndDrain { pane_id, status } => {
                if let Some(p) = host.panes.get_mut(&pane_id) {
                    p.status = parse_pane_status(&status);
                }
                ctrl.pending.status(&pane_id, parse_agent_status(&status));
                ctrl.drain_pending(&mut host, &pane_id);
            }
            Command::Attached {
                client,
                pane_id,
                resume_id,
            } => {
                if let Some(c) = host.clients.get_mut(&client) {
                    c.attached.insert(pane_id.clone());
                    if let Some(ref rid) = resume_id {
                        c.resume_ids.insert(pane_id.clone(), rid.clone());
                    }
                }
                ctrl.attached(&mut host, client, &pane_id);
            }
            Command::CloseConnection { client } => {
                if let Some(c) = host.clients.get_mut(&client) {
                    c.closing = true;
                }
                ctrl.close_connection(&mut host, client);
                if let Some(c) = host.clients.get_mut(&client) {
                    c.present = false;
                }
            }
        }

        let snap = snapshot(&ctrl, &host, reply);
        if let Ok(json) = serde_json::to_string(&snap) {
            let _ = writeln!(stdout, "{json}");
            let _ = stdout.flush();
        }
    }
}
