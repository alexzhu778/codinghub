#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap, VecDeque};

use ovis_core_composer_input::{
    ClientId, ComposerPane, PaneReadFormat, PaneReadSource, SightingId,
};
use ovis_dialogs_core::shared::ParsedPrompt;
use ovis_herdr_client::{HerdrError, PaneProcessInfo, PaneProcessInfoProcess};
use ovis_outcome::CommandSend;
use ovis_pane_state::{AgentSessionInfo, AgentStatus as PaneAgentStatus};
use ovis_pending_queue::{
    CodexDataSendResult, CodexDeliveryTracker, CodexSteerOutcome, CodexSteerTarget,
    DispatchRequest, FapTurnInfo, NoopDispatchCallbacks, OmpStartTracker, OpenCodeSkillPlan,
    PendingAcpChild, PendingInputs, PendingLease, PendingQueueConfig, PendingQueueError,
    PendingQueueHost, PiReceiptTracker, PiTranscriptLookup, SubmitReply, dispatch_pending_text,
};
use ovis_pi_codex_readers::pi_delivery::PiDeliveryAnchor;
use pending_input::PendingIdentity;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteEvent {
    Text { pane_id: String, text: String },
    Keys { pane_id: String, keys: Vec<String> },
}

pub type WriteHook = Box<dyn FnMut(&mut MockHost, &WriteEvent)>;

pub struct MockHost {
    pub now: u64,
    pub platform: String,
    pub config: PendingQueueConfig,
    pub next_id: u64,
    pub panes: BTreeMap<String, ComposerPane>,
    pub processes: BTreeMap<String, Option<PaneProcessInfo>>,
    pub process_sequence: HashMap<String, VecDeque<Option<PaneProcessInfo>>>,
    pub screens: BTreeMap<String, String>,
    pub screen_sequence: HashMap<String, VecDeque<String>>,
    pub process_starts: HashMap<i64, Option<i64>>,
    pub process_start_sequence: HashMap<i64, VecDeque<Option<i64>>>,
    pub claude_sessions: VecDeque<Option<String>>,
    pub claude_grey: bool,
    pub claude_held: HashMap<String, String>,
    pub acp: HashMap<String, PendingAcpChild>,
    pub writes: Vec<WriteEvent>,
    pub write_hook: Option<WriteHook>,
    pub served_codex_thread: HashMap<String, String>,
    pub codex_data_send_result: Option<CodexDataSendResult>,
    pub codex_steer_target: Option<CodexSteerTarget>,
    pub codex_steer_outcome: CodexSteerOutcome,
    pub codex_steer_calls: Vec<String>,
    pub codex_turn_waits: Vec<u64>,
    pub pi_transcript: HashMap<String, PiTranscriptLookup>,
    pub pi_anchors: HashMap<String, PiDeliveryAnchor>,
    pub fap_turns: HashMap<String, FapTurnInfo>,
    pub opencode_plan: OpenCodeSkillPlan,
    pub fail_auth: bool,
    pub fail_next_send_keys: Option<HerdrError>,
    pub fail_next_send_text: Option<HerdrError>,
    pub queue_held_flag: bool,
    pub card_waiting_flag: bool,
    pub pane_read_calls: usize,
    pub sleep_total_ms: u64,
}

impl Default for MockHost {
    fn default() -> Self {
        Self {
            now: 1_700_000_000_000,
            platform: "linux".to_owned(),
            config: PendingQueueConfig {
                submit_delay_ms: 0,
                typed_settle_ms: 0,
                submit_deadline_ms: 5_000,
                ..PendingQueueConfig::default()
            },
            next_id: 1,
            panes: BTreeMap::new(),
            processes: BTreeMap::new(),
            process_sequence: HashMap::new(),
            screens: BTreeMap::new(),
            screen_sequence: HashMap::new(),
            process_starts: HashMap::new(),
            process_start_sequence: HashMap::new(),
            claude_sessions: VecDeque::new(),
            claude_grey: false,
            claude_held: HashMap::new(),
            acp: HashMap::new(),
            writes: Vec::new(),
            write_hook: None,
            served_codex_thread: HashMap::new(),
            codex_data_send_result: None,
            codex_steer_target: None,
            codex_steer_outcome: CodexSteerOutcome::Fallback,
            codex_steer_calls: Vec::new(),
            codex_turn_waits: Vec::new(),
            pi_transcript: HashMap::new(),
            pi_anchors: HashMap::new(),
            fap_turns: HashMap::new(),
            opencode_plan: OpenCodeSkillPlan::default(),
            fail_auth: false,
            fail_next_send_keys: None,
            fail_next_send_text: None,
            queue_held_flag: false,
            card_waiting_flag: false,
            pane_read_calls: 0,
            sleep_total_ms: 0,
        }
    }
}

impl MockHost {
    pub fn with_pane(mut self, pane: ComposerPane) -> Self {
        self.panes.insert(pane.pane_id.clone(), pane);
        self
    }

    pub fn set_pane(&mut self, pane: ComposerPane) {
        self.panes.insert(pane.pane_id.clone(), pane);
    }

    pub fn set_processes(&mut self, pane_id: &str, info: Option<PaneProcessInfo>) {
        self.processes.insert(pane_id.to_owned(), info);
    }

    pub fn push_processes(&mut self, pane_id: &str, infos: Vec<Option<PaneProcessInfo>>) {
        self.process_sequence
            .insert(pane_id.to_owned(), VecDeque::from(infos));
    }

    pub fn set_screen(&mut self, pane_id: &str, screen: impl Into<String>) {
        self.screens.insert(pane_id.to_owned(), screen.into());
    }

    pub fn push_screens(&mut self, pane_id: &str, screens: Vec<String>) {
        self.screen_sequence
            .insert(pane_id.to_owned(), VecDeque::from(screens));
    }

    pub fn set_birth(&mut self, pid: i64, start: Option<i64>) {
        self.process_starts.insert(pid, start);
    }
}

pub fn make_pane(
    pane_id: &str,
    agent: Option<&str>,
    status: PaneAgentStatus,
    session: Option<&str>,
) -> ComposerPane {
    ComposerPane {
        pane_id: pane_id.to_owned(),
        workspace_id: "ws-1".to_owned(),
        tab_id: "tab-1".to_owned(),
        terminal_id: "term-1".to_owned(),
        focused: true,
        cwd: Some("/tmp/proj".to_owned()),
        agent: agent.map(ToOwned::to_owned),
        agent_status: status,
        agent_session: session.map(|id| AgentSessionInfo {
            agent: agent.unwrap_or("codex").to_owned(),
            kind: "id".to_owned(),
            value: id.to_owned(),
            source: "test".to_owned(),
        }),
        scroll: None,
    }
}

pub fn make_identity(
    agent: Option<&str>,
    session: Option<&str>,
    process_pid: Option<i64>,
    process_birth: Option<i64>,
) -> PendingIdentity {
    let mut id = PendingIdentity::new(
        agent.map(ToOwned::to_owned),
        "term-1",
        session.map(|s| format!("id:test:{s}")),
    );
    id.process_pid = process_pid;
    id.process_birth = process_birth;
    id
}

pub fn make_proc(pid: u64, name: &str, argv: &[&str]) -> PaneProcessInfoProcess {
    PaneProcessInfoProcess {
        pid,
        name: name.to_owned(),
        argv0: argv.first().map(|s| (*s).to_owned()),
        argv: Some(argv.iter().map(|s| (*s).to_owned()).collect()),
        cmdline: Some(argv.join(" ")),
        cwd: Some("/tmp/proj".to_owned()),
    }
}

pub fn make_proc_info(
    shell_pid: Option<u64>,
    procs: Vec<PaneProcessInfoProcess>,
) -> PaneProcessInfo {
    PaneProcessInfo {
        pane_id: "pane-1".to_owned(),
        tty: Some("/dev/pts/1".to_owned()),
        shell_pid,
        foreground_process_group_id: procs.first().map(|p| p.pid),
        foreground_processes: procs,
    }
}

pub fn default_lease() -> PendingLease {
    PendingLease {
        sighting_id: 1 as SightingId,
        authority_id: 1,
        cols: Some(120),
        windows: false,
    }
}

pub fn default_owner() -> ClientId {
    1 as ClientId
}

pub fn run_dispatch(
    host: &mut MockHost,
    pane_id: &str,
    text: &str,
    identity: PendingIdentity,
    queued: bool,
    agent_only: bool,
) -> SubmitReply {
    let mut pending = PendingInputs::new(|_, _, _, _| {}, || 1_700_000_000_000);
    let mut pi_tracker = PiReceiptTracker::new(64);
    let mut codex_tracker = CodexDeliveryTracker::new();
    let mut omp_tracker = OmpStartTracker::default();
    let config = host.config.clone();
    let mut req = DispatchRequest {
        owner: default_owner(),
        resume_key: None,
        pane_id: pane_id.to_owned(),
        text: text.to_owned(),
        lease: default_lease(),
        identity,
        automatic: false,
        arrived_at: host.now,
        interrupt_working_codex: false,
        request_id: 1,
        agent_only,
        queued,
        native_item_id: None,
    };
    let mut cbs = NoopDispatchCallbacks;
    dispatch_pending_text(
        host,
        &mut pending,
        &mut pi_tracker,
        &mut codex_tracker,
        &mut omp_tracker,
        &config,
        &mut req,
        &mut cbs,
    )
}

impl PendingQueueHost for MockHost {
    fn now_ms(&self) -> u64 {
        self.now
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.sleep_total_ms = self.sleep_total_ms.saturating_add(ms);
        self.now = self.now.saturating_add(ms);
    }

    fn platform(&self) -> &str {
        self.platform.as_str()
    }

    fn next_uuid(&mut self) -> String {
        let id = self.next_id;
        self.next_id += 1;
        format!("uuid-{id}")
    }

    fn client_snapshot(&mut self) -> Result<Vec<ComposerPane>, HerdrError> {
        Ok(self.panes.values().cloned().collect())
    }

    fn pane_process_info(&mut self, pane_id: &str) -> Result<Option<PaneProcessInfo>, HerdrError> {
        if let Some(seq) = self.process_sequence.get_mut(pane_id)
            && let Some(next) = seq.pop_front()
        {
            self.processes.insert(pane_id.to_owned(), next.clone());
            return Ok(next);
        }
        Ok(self.processes.get(pane_id).cloned().flatten())
    }

    fn pane_read(
        &mut self,
        pane_id: &str,
        _source: PaneReadSource,
        _format: PaneReadFormat,
        _lines: Option<usize>,
    ) -> Result<String, HerdrError> {
        self.pane_read_calls += 1;
        if let Some(seq) = self.screen_sequence.get_mut(pane_id)
            && let Some(next) = seq.pop_front()
        {
            self.screens.insert(pane_id.to_owned(), next.clone());
            return Ok(next);
        }
        Ok(self.screens.get(pane_id).cloned().unwrap_or_default())
    }

    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new("cancelled", "write cancelled by guard"));
        }
        if let Some(err) = self.fail_next_send_text.take() {
            return Err(err);
        }
        let ev = WriteEvent::Text {
            pane_id: pane_id.to_owned(),
            text: text.to_owned(),
        };
        self.writes.push(ev.clone());
        if let Some(mut hook) = self.write_hook.take() {
            hook(self, &ev);
            self.write_hook = Some(hook);
        }
        Ok(())
    }

    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new("cancelled", "write cancelled by guard"));
        }
        if let Some(err) = self.fail_next_send_keys.take() {
            return Err(err);
        }
        let ev = WriteEvent::Keys {
            pane_id: pane_id.to_owned(),
            keys: keys.to_vec(),
        };
        self.writes.push(ev.clone());
        if let Some(mut hook) = self.write_hook.take() {
            hook(self, &ev);
            self.write_hook = Some(hook);
        }
        Ok(())
    }

    fn process_started_at(&mut self, pid: i64) -> Option<i64> {
        if let Some(seq) = self.process_start_sequence.get_mut(&pid)
            && let Some(next) = seq.pop_front()
        {
            self.process_starts.insert(pid, next);
            return next;
        }
        self.process_starts.get(&pid).copied().flatten()
    }

    fn authorize_pending(
        &mut self,
        _owner: ClientId,
        _pane_id: &str,
        _lease: &PendingLease,
    ) -> Result<(), PendingQueueError> {
        if self.fail_auth {
            return Err(PendingQueueError::herdr("pending_lease_lost", "lease lost"));
        }
        Ok(())
    }

    fn acp_for_pane(&self, pane_id: &str) -> Option<PendingAcpChild> {
        self.acp.get(pane_id).cloned()
    }

    fn claude_foreground_session(
        &mut self,
        _foreground: &[PaneProcessInfoProcess],
    ) -> Option<String> {
        if self.claude_sessions.len() > 1 {
            self.claude_sessions.pop_front().flatten()
        } else {
            self.claude_sessions.front().cloned().flatten()
        }
    }

    fn claude_held_candidate(&self, pane_id: &str) -> Option<String> {
        self.claude_held.get(pane_id).cloned()
    }

    fn claude_held_is_grey(&mut self, _pane_id: &str, _prompt: &ParsedPrompt) -> bool {
        self.claude_grey
    }

    fn queue_held(&mut self, _pane_id: &str, _fresh: bool) -> bool {
        self.queue_held_flag
    }

    fn card_waiting(&self, _pane_id: &str) -> bool {
        self.card_waiting_flag
    }

    fn pi_transcript_path(
        &mut self,
        pane_id: &str,
        _confirm_extension_session: bool,
    ) -> Option<PiTranscriptLookup> {
        self.pi_transcript.get(pane_id).cloned()
    }

    fn capture_pi_delivery_anchor(
        &mut self,
        path: &str,
        _unwritten: bool,
        _expected_id: Option<&str>,
    ) -> Option<PiDeliveryAnchor> {
        self.pi_anchors.get(path).cloned()
    }

    fn served_codex_thread_id(&self, pane_id: &str) -> Option<String> {
        self.served_codex_thread.get(pane_id).cloned()
    }

    fn send_codex_text_as_data(
        &mut self,
        _pane: &ComposerPane,
        _text: &str,
        _client_id: &str,
        before_send: &mut dyn FnMut() -> Result<bool, PendingQueueError>,
    ) -> Result<CodexDataSendResult, PendingQueueError> {
        let _ = before_send()?;
        Ok(self
            .codex_data_send_result
            .clone()
            .unwrap_or(CodexDataSendResult::NotServed))
    }

    fn codex_steer_target(&self, _pane_id: &str, _argv: &[String]) -> Option<CodexSteerTarget> {
        self.codex_steer_target.clone()
    }

    fn codex_steer_send(
        &mut self,
        _pane_id: &str,
        _target: &CodexSteerTarget,
        text: &str,
        _client_id: &str,
        check_pane: &mut dyn FnMut() -> Result<(), PendingQueueError>,
        writing: &mut dyn FnMut() -> Result<(), PendingQueueError>,
    ) -> Result<CodexSteerOutcome, PendingQueueError> {
        check_pane()?;
        writing()?;
        self.codex_steer_calls.push(text.to_owned());
        Ok(self.codex_steer_outcome)
    }

    fn opencode_skills_to_type(
        &mut self,
        _pane: &ComposerPane,
        command: Option<CommandSend>,
        _text: &str,
        _screen: &str,
    ) -> OpenCodeSkillPlan {
        let mut plan = self.opencode_plan.clone();
        if plan.sent.is_none() {
            plan.sent = command;
        }
        plan
    }

    fn chat_sent_through_fap(
        &mut self,
        pane_id: &str,
        _agent: &str,
        _text: &str,
        _device_id: &str,
        _at: u64,
    ) -> Option<FapTurnInfo> {
        self.fap_turns.get(pane_id).cloned()
    }

    fn register_codex_turn_wait(
        &mut self,
        _pane_id: &str,
        turn_token: u64,
        _wait: pending_input::TurnWait,
    ) {
        self.codex_turn_waits.push(turn_token);
    }
}
