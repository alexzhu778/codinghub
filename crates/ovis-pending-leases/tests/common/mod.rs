#![allow(
    dead_code,
    clippy::type_complexity,
    clippy::field_reassign_with_default
)]

use std::collections::{HashMap, HashSet};

use ovis_core_composer_input::{
    ClientId, ComposerPane, PaneReadFormat, PaneReadSource, SightingId,
};
use ovis_core_terminals::SightingFacts;
use ovis_herdr_client::{HerdrError, PaneProcessInfo, PaneProcessInfoProcess};
use ovis_pane_state::types::AgentStatus as PaneAgentStatus;
use ovis_pending_leases::{
    ImmediateSubmitRequest, ImmediateSubmitResult, PendingActionFrame, PendingActionKind,
    PendingController, PendingLeasesHost, PendingMessage, PendingQueueError, PendingQueueHost,
    PendingServerFrame, PiTranscriptLookup, SightingSnapshot, SubmitFrame,
};

#[derive(Debug, Clone)]
pub struct SubmitResultSummary {
    pub ok: bool,
    pub pending: Option<PendingMessage>,
    pub typed_now: Option<bool>,
    pub replayed: Option<bool>,
    pub code: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PendingResultSummary {
    pub ok: bool,
    pub code: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MockClient {
    pub id: ClientId,
    pub connection_id: Option<String>,
    pub device_id: Option<String>,
    pub command_browser: Option<String>,
    pub bridge: bool,
    pub managed_receipts: bool,
    pub read_only: bool,
    pub revoked: bool,
    pub closing: bool,
    pub observe_mode: bool,
    pub attached: HashMap<String, Option<String>>,
    pub frames: Vec<PendingServerFrame>,
}

impl MockClient {
    pub fn new(id: u64) -> Self {
        Self {
            id,
            connection_id: Some(format!("conn-{id}")),
            device_id: Some(format!("dev-{id}")),
            command_browser: Some(format!("browser-{id}")),
            bridge: false,
            managed_receipts: false,
            read_only: false,
            revoked: false,
            closing: false,
            observe_mode: false,
            attached: HashMap::new(),
            frames: Vec::new(),
        }
    }

    pub fn attach(&mut self, pane_id: &str, receipt_resume_id: Option<&str>) {
        self.attached
            .insert(pane_id.to_owned(), receipt_resume_id.map(str::to_owned));
    }

    pub fn detach(&mut self, pane_id: &str) {
        self.attached.remove(pane_id);
    }

    pub fn submit_result(&self, id: i64) -> Option<SubmitResultSummary> {
        self.frames.iter().rev().find_map(|f| match f {
            PendingServerFrame::SubmitResult {
                id: fid,
                ok,
                pending,
                typed_now,
                replayed,
                code,
                message,
                ..
            } if *fid == id => Some(SubmitResultSummary {
                ok: *ok,
                pending: pending.clone(),
                typed_now: *typed_now,
                replayed: *replayed,
                code: code.clone(),
                message: message.clone(),
            }),
            _ => None,
        })
    }

    pub fn pending_result(&self, id: i64) -> Option<PendingResultSummary> {
        self.frames.iter().rev().find_map(|f| match f {
            PendingServerFrame::PendingResult {
                id: fid,
                ok,
                code,
                message,
                ..
            } if *fid == id => Some(PendingResultSummary {
                ok: *ok,
                code: code.clone(),
                message: message.clone(),
            }),
            _ => None,
        })
    }
}

pub fn ready_facts() -> SightingFacts {
    SightingFacts {
        attached: true,
        same_attachment: true,
        same_pty: true,
        claimed: true,
        same_claim: true,
        member: true,
        ready: true,
        held: false,
        current_held: false,
        mirror: false,
        origin: true,
        cols: Some(120),
    }
}

pub fn make_pane(id: &str, agent: Option<&str>, status: Option<&str>) -> ComposerPane {
    ComposerPane {
        pane_id: id.to_owned(),
        workspace_id: "ws-1".to_owned(),
        tab_id: "tab-1".to_owned(),
        terminal_id: format!("term-{id}"),
        focused: true,
        agent: agent.map(str::to_owned),
        agent_status: match status {
            Some("working") => PaneAgentStatus::Working,
            _ => PaneAgentStatus::Idle,
        },
        agent_session: None,
        cwd: Some("/tmp".to_owned()),
        scroll: None,
    }
}

pub fn make_process_info(pane_id: &str, shell_pid: u64, fg: Vec<(u64, &str)>) -> PaneProcessInfo {
    PaneProcessInfo {
        pane_id: pane_id.to_owned(),
        shell_pid: Some(shell_pid),
        foreground_process_group_id: fg.first().map(|(p, _)| *p),
        tty: Some("/dev/pts/0".to_owned()),
        foreground_processes: fg
            .into_iter()
            .map(|(pid, name)| PaneProcessInfoProcess {
                pid,
                name: name.to_owned(),
                argv0: Some(name.to_owned()),
                cmdline: Some(name.to_owned()),
                argv: Some(vec![name.to_owned()]),
                cwd: Some("/tmp".to_owned()),
            })
            .collect(),
    }
}

pub fn action_frame(
    id: i64,
    pane_id: &str,
    pending_id: &str,
    action: PendingActionKind,
) -> PendingActionFrame {
    PendingActionFrame::new(id, pane_id, pending_id, action)
}

pub struct MockHost {
    pub now_ms: u64,
    pub elapsed_ms: u64,
    pub platform: String,
    pub next_uuid_n: u64,
    pub clients: HashMap<ClientId, MockClient>,
    pub panes: HashMap<String, ComposerPane>,
    pub screens: HashMap<String, String>,
    pub processes: HashMap<String, PaneProcessInfo>,
    pub process_starts: HashMap<i64, i64>,
    pub held_panes: HashSet<String>,
    pub default_facts: SightingFacts,
    pub sighting_facts_map: HashMap<SightingId, SightingFacts>,
    pub next_sighting_id: u64,
    pub last_typed: HashMap<String, u64>,
    pub typed_counts: HashMap<String, u64>,
    pub writes: Vec<(String, String)>,
    pub keys: Vec<(String, Vec<String>)>,
    pub immediate_calls: Vec<(ClientId, String, String, String)>,
    pub warnings: Vec<String>,
    pub pi_transcripts: HashMap<String, Option<PiTranscriptLookup>>,
    pub omp_starting_deadlines: HashMap<String, Option<u64>>,
    pub fail_snapshot: Option<HerdrError>,
    pub fail_screen: Option<HerdrError>,
    pub fail_processes: Option<HerdrError>,
    pub fail_send_text: Option<HerdrError>,
    pub fail_send_keys: Option<HerdrError>,
    pub fail_immediate: Option<(String, String, bool)>,
    pub on_screen_read: Option<Box<dyn FnMut(&mut Self, &str)>>,
    pub on_send_text: Option<Box<dyn FnMut(&mut Self, &str, &str) -> Result<(), HerdrError>>>,
    pub on_send_keys: Option<Box<dyn FnMut(&mut Self, &str, &[String]) -> Result<(), HerdrError>>>,
    pub on_snapshot: Option<Box<dyn FnMut(&mut Self)>>,
    pub on_process_info: Option<Box<dyn FnMut(&mut Self, &str)>>,
}

impl Default for MockHost {
    fn default() -> Self {
        Self::new()
    }
}

impl MockHost {
    pub fn new() -> Self {
        Self {
            now_ms: 1_700_000_000_000,
            elapsed_ms: 1_000,
            platform: "linux".to_owned(),
            next_uuid_n: 1,
            clients: HashMap::new(),
            panes: HashMap::new(),
            screens: HashMap::new(),
            processes: HashMap::new(),
            process_starts: HashMap::new(),
            held_panes: HashSet::new(),
            default_facts: ready_facts(),
            sighting_facts_map: HashMap::new(),
            next_sighting_id: 1,
            last_typed: HashMap::new(),
            typed_counts: HashMap::new(),
            writes: Vec::new(),
            keys: Vec::new(),
            immediate_calls: Vec::new(),
            warnings: Vec::new(),
            pi_transcripts: HashMap::new(),
            omp_starting_deadlines: HashMap::new(),
            fail_snapshot: None,
            fail_screen: None,
            fail_processes: None,
            fail_send_text: None,
            fail_send_keys: None,
            fail_immediate: None,
            on_screen_read: None,
            on_send_text: None,
            on_send_keys: None,
            on_snapshot: None,
            on_process_info: None,
        }
    }

    pub fn add_client(&mut self, client: MockClient) -> ClientId {
        let id = client.id;
        self.clients.insert(id, client);
        id
    }

    pub fn add_pane(&mut self, pane: ComposerPane) {
        let id = pane.pane_id.clone();
        self.screens
            .entry(id.clone())
            .or_insert_with(|| "> ".to_owned());
        self.panes.insert(id, pane);
    }

    pub fn advance(&mut self, ms: u64) {
        self.now_ms = self.now_ms.saturating_add(ms);
        self.elapsed_ms = self.elapsed_ms.saturating_add(ms);
    }

    pub fn advance_wall_clock_only(&mut self, ms: u64) {
        self.now_ms = self.now_ms.saturating_add(ms);
    }

    pub fn client(&self, id: ClientId) -> &MockClient {
        self.clients.get(&id).expect("mock client present")
    }

    pub fn client_mut(&mut self, id: ClientId) -> &mut MockClient {
        self.clients.get_mut(&id).expect("mock client present")
    }

    pub fn set_all_sightings_facts(&mut self, facts: SightingFacts) {
        self.default_facts = facts.clone();
        for f in self.sighting_facts_map.values_mut() {
            *f = facts.clone();
        }
    }

    pub fn has_enter_key(&self) -> bool {
        self.keys
            .iter()
            .any(|(_, ks)| ks.iter().any(|k| k == "Enter"))
    }
}

impl PendingQueueHost for MockHost {
    fn now_ms(&self) -> u64 {
        self.now_ms
    }

    fn elapsed_ms(&self) -> u64 {
        self.elapsed_ms
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.advance(ms);
    }

    fn platform(&self) -> &str {
        &self.platform
    }

    fn next_uuid(&mut self) -> String {
        let n = self.next_uuid_n;
        self.next_uuid_n += 1;
        format!("00000000-0000-4000-8000-{n:012x}")
    }

    fn client_snapshot(&mut self) -> Result<Vec<ComposerPane>, HerdrError> {
        if let Some(mut cb) = self.on_snapshot.take() {
            cb(self);
            self.on_snapshot = Some(cb);
        }
        if let Some(ref err) = self.fail_snapshot {
            return Err(err.clone());
        }
        Ok(self.panes.values().cloned().collect())
    }

    fn pane_process_info(&mut self, pane_id: &str) -> Result<Option<PaneProcessInfo>, HerdrError> {
        if let Some(mut cb) = self.on_process_info.take() {
            cb(self, pane_id);
            self.on_process_info = Some(cb);
        }
        if let Some(ref err) = self.fail_processes {
            return Err(err.clone());
        }
        if let Some(p) = self.processes.get(pane_id) {
            return Ok(Some(p.clone()));
        }
        let Some(_pane) = self.panes.get(pane_id) else {
            return Err(HerdrError::new("pane_not_found", "Pane not found"));
        };
        Ok(Some(make_process_info(pane_id, 1000, Vec::new())))
    }

    fn pane_read(
        &mut self,
        pane_id: &str,
        _source: PaneReadSource,
        _format: PaneReadFormat,
        _lines: Option<usize>,
    ) -> Result<String, HerdrError> {
        if let Some(mut cb) = self.on_screen_read.take() {
            cb(self, pane_id);
            self.on_screen_read = Some(cb);
        }
        if let Some(ref err) = self.fail_screen {
            return Err(err.clone());
        }
        self.screens
            .get(pane_id)
            .cloned()
            .ok_or_else(|| HerdrError::new("pane_not_found", "Pane not found"))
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
        if let Some(mut cb) = self.on_send_text.take() {
            let res = cb(self, pane_id, text);
            self.on_send_text = Some(cb);
            res?;
        }
        if let Some(ref err) = self.fail_send_text {
            return Err(err.clone());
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
        if let Some(mut cb) = self.on_send_keys.take() {
            let res = cb(self, pane_id, keys);
            self.on_send_keys = Some(cb);
            res?;
        }
        if let Some(ref err) = self.fail_send_keys {
            return Err(err.clone());
        }
        self.keys.push((pane_id.to_owned(), keys.to_vec()));
        Ok(())
    }

    fn process_started_at(&mut self, pid: i64) -> Option<i64> {
        self.process_starts.get(&pid).copied().or(Some(100))
    }

    fn authorize_pending(
        &mut self,
        _owner: ClientId,
        _pane_id: &str,
        _lease: &ovis_pending_leases::PendingLease,
    ) -> Result<(), PendingQueueError> {
        Ok(())
    }

    fn last_typed_ms(&self, pane_id: &str) -> u64 {
        self.last_typed.get(pane_id).copied().unwrap_or(0)
    }

    fn typed_into(&self, pane_id: &str) -> u64 {
        self.typed_counts.get(pane_id).copied().unwrap_or(0)
    }

    fn pi_transcript_path(
        &mut self,
        pane_id: &str,
        _confirm_extension_session: bool,
    ) -> Option<PiTranscriptLookup> {
        self.pi_transcripts.get(pane_id).cloned().flatten()
    }

    fn omp_starting_until(
        &mut self,
        pane_id: &str,
        _pane: &ComposerPane,
    ) -> Result<Option<u64>, PendingQueueError> {
        if let Some(ref err) = self.fail_processes {
            return Err(PendingQueueError::Herdr(err.clone()));
        }
        Ok(self.omp_starting_deadlines.get(pane_id).copied().flatten())
    }
}

impl PendingLeasesHost for MockHost {
    fn all_clients(&self) -> Vec<ClientId> {
        let mut ids: Vec<ClientId> = self.clients.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    fn has_client(&self, client_id: ClientId) -> bool {
        self.clients.contains_key(&client_id)
    }

    fn is_closing(&self, client_id: ClientId) -> bool {
        self.clients.get(&client_id).is_none_or(|c| c.closing)
    }

    fn is_observe_mode(&self, client_id: ClientId) -> bool {
        self.clients.get(&client_id).is_some_and(|c| c.observe_mode)
    }

    fn client_connection_id(&self, client_id: ClientId) -> Option<String> {
        self.clients
            .get(&client_id)
            .and_then(|c| c.connection_id.clone())
    }

    fn client_device_id(&self, client_id: ClientId) -> Option<String> {
        self.clients
            .get(&client_id)
            .and_then(|c| c.device_id.clone())
    }

    fn client_is_bridge(&self, client_id: ClientId) -> bool {
        self.clients.get(&client_id).is_some_and(|c| c.bridge)
    }

    fn client_managed_receipts(&self, client_id: ClientId) -> bool {
        self.clients
            .get(&client_id)
            .is_some_and(|c| c.managed_receipts)
    }

    fn client_command_browser(&self, client_id: ClientId) -> Option<String> {
        self.clients
            .get(&client_id)
            .and_then(|c| c.command_browser.clone())
    }

    fn is_client_attached(&self, client_id: ClientId, pane_id: &str) -> bool {
        self.clients
            .get(&client_id)
            .is_some_and(|c| c.attached.contains_key(pane_id))
    }

    fn client_receipt_resume_id(&self, client_id: ClientId, pane_id: &str) -> Option<String> {
        self.clients
            .get(&client_id)
            .and_then(|c| c.attached.get(pane_id).cloned().flatten())
    }

    fn attachment_held(&self, pane_id: &str) -> bool {
        self.held_panes.contains(pane_id)
    }

    fn sight(&mut self, _client_id: ClientId, _pane_id: &str) -> SightingSnapshot {
        let id: SightingId = self.next_sighting_id;
        self.next_sighting_id += 1;
        let facts = self.default_facts.clone();
        self.sighting_facts_map.insert(id, facts.clone());
        SightingSnapshot {
            sighting_id: id,
            facts,
            windows: self.platform == "win32",
        }
    }

    fn sighting_facts(&mut self, sighting_id: SightingId) -> SightingFacts {
        self.sighting_facts_map
            .get(&sighting_id)
            .cloned()
            .unwrap_or_else(|| self.default_facts.clone())
    }

    fn authorize_socket(&mut self, client_id: ClientId) -> Result<(), PendingQueueError> {
        let Some(c) = self.clients.get(&client_id) else {
            return Err(PendingQueueError::herdr(
                "disconnected",
                "This connection closed",
            ));
        };
        if c.revoked {
            return Err(PendingQueueError::herdr("revoked", "Device revoked"));
        }
        if c.read_only {
            return Err(PendingQueueError::herdr(
                "read_only",
                "This device is read-only",
            ));
        }
        Ok(())
    }

    fn send_frame(&mut self, client_id: ClientId, frame: PendingServerFrame) {
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.frames.push(frame);
        }
    }

    fn submit_immediate(
        &mut self,
        req: ImmediateSubmitRequest<'_>,
        on_after_write_failure: &mut dyn FnMut(),
    ) -> Result<ImmediateSubmitResult, PendingQueueError> {
        self.immediate_calls.push((
            req.client_id,
            req.pane_id.to_owned(),
            req.text.to_owned(),
            req.payload.to_owned(),
        ));
        if let Some((ref code, ref msg, after_write)) = self.fail_immediate {
            if after_write {
                on_after_write_failure();
            }
            return Err(PendingQueueError::herdr(code.clone(), msg.clone()));
        }
        Ok(ImmediateSubmitResult::default())
    }

    fn warn_log(&mut self, message: &str) {
        self.warnings.push(message.to_owned());
    }
}

pub fn submit_frame(id: i64, pane_id: &str, text: &str, delivery: &str) -> SubmitFrame {
    SubmitFrame {
        id,
        pane_id: pane_id.to_owned(),
        text: text.to_owned(),
        payload: text.to_owned(),
        delivery: Some(delivery.to_owned()),
        command_key: None,
        resend_id: None,
        resend_generation: None,
        typed: None,
        send_anyway: None,
        agent_only: None,
        clear_draft: None,
    }
}

pub fn fast_controller() -> PendingController {
    let mut cfg = ovis_pending_leases::PendingQueueConfig::default();
    cfg.submit_delay_ms = 0;
    cfg.typed_settle_ms = 0;
    cfg.submit_deadline_ms = 45_000;
    PendingController::new(cfg)
}
