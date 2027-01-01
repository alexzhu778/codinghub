//! `SessionCore` narrow domain assembly (`server/core/server-core.ts`).
//!
//! Spawns a dedicated single-threaded OS actor thread owning all `!Send` baseline state machines
//! (`PendingController`, `StatusHub<CopilotActivityBridge>`, `InputLane`, `Submitter`,
//! `ApprovalHub`, `CodexServers`, `PromptTracker`, `OpenCodePromptState`, `CodexLiveReader`,
//! `MemoryCodexThreadStore`, `RuntimeAdapters`) while exposing a clean `Send + Sync` async facade
//! for domain requests, HTTP routes, lifecycle sync, ticks, and pane moves.
//!
//! Connection-layer mechanics (WS handshake/`hello`, `features`/`snapshot` broadcast, `ping`/`pong`,
//! `watch`/`unwatch`, `machine-events`, `SocketAttachRegistry`/PTY `attach`/`detach`/`resize`/
//! `pty-ack`, `conversation-watch`, backpressure close `1008`/`4008`) belong in the outer
//! connection layer (`codinghub-ovisd`), not in `SessionCore`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use js_blank::js_trim;
use ovis_agent_rules::capabilities::RuntimeCapabilities;
use ovis_approvals_codex::{CodexServers, CodexServersOptions};
use ovis_approvals_hub::{
    ApprovalAdapter, ApprovalDecision, ApprovalHub, ApprovalRequest, HeldApproval, HubOptions,
    SimpleApprovalSource, SocketAction, SocketId, approval_adapters, claude_approvals,
};
use ovis_codex_live_reader::CodexLiveReader;
use ovis_codex_session_store::{CodexThreadRecord, CodexThreadStore, MemoryCodexThreadStore};
use ovis_core_composer_input::{
    ComposerError, InputFrame, InputLane, InputLaneConfig, InsertFrame, KeysFrame, SecretFrame,
    Submitter, claude_box_reads, create_input_lane, free_agent_input as composer_free_agent_input,
    free_claude_box as composer_free_claude_box,
};
use ovis_core_connections::connections::ClientRole;
use ovis_core_status::{
    AgentStatus as StatusAgentStatus, RawPane, RawSnapshot, StatusHub, StatusHubConfig,
};
use ovis_pane_state::types::{AgentStatus as PaneAgentStatus, HerdrPane, SessionSnapshot};
use ovis_pending_leases::{
    FirstMessageRequester, PendingActionFrame, PendingController, PendingQueueConfig, SubmitFrame,
};
use ovis_pending_queue::PendingQueueError;
use ovis_prompt_answer::{
    PromptAnswerOptions, PromptHttpRequest, confirm_claude_model_switch, handle_prompt_request,
};
use ovis_prompt_detect::{
    OpenCodePromptState, PromptTracker, ReadKnownOptions, claude_input_empty, read_prompt,
};
use pending_input::{AgentStatus as PendingAgentStatus, PendingMessage};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, mpsc, oneshot};

use crate::adapters::{
    ClientEntry, CopilotActivityBridge, RuntimeAdapters, SessionCodexLiveEnv, SessionComposerHost,
    SessionInputLaneHost, SessionPendingHost, SessionPromptHost, SessionStatusHost,
    SyncHerdrBridge, build_submitter,
};
use crate::browser_control::BrowserControl;
use crate::fap_events::FapEvents;
use crate::http_routes::{
    HttpRequest, check_write_allowed, detect_claude_rewind_after_keys,
    detect_claude_rewind_conflict, handle_pane_model_route, handle_pane_turn_route,
    handle_seen_route, normalize_pane_input_text, status_from_herdr_code,
};
use crate::prompt_watch::{
    PromptMonitor, PromptReader, PromptWatchSink, handle_prompt_watch_frame,
};
use crate::protocol::{is_write_domain_frame, read_only_domain_error, send_json};
use crate::seen::{SeenFinish, SeenStore, seen_finish_body};
use crate::traits::{
    AcpHost, BoxFuture, BrowserHost, ClientId, ClientMeta, ClientSink, ConversationHost,
    FapEventsHost, HerdrTransport, HttpReply, ProcessProbe, SessionClock, SessionCoreConfig,
    SessionFs,
};

/// Dependencies injected into [`SessionCore::new`].
pub struct SessionCoreDeps {
    pub config: SessionCoreConfig,
    pub herdr: Arc<dyn HerdrTransport>,
    pub clock: Arc<dyn SessionClock>,
    pub fs: Arc<dyn SessionFs>,
    pub probe: Arc<dyn ProcessProbe>,
    pub acp: Option<Arc<dyn AcpHost>>,
    pub browser: Option<Arc<dyn BrowserHost>>,
    pub fap_events: Option<Arc<dyn FapEventsHost>>,
    pub conversation: Option<Arc<dyn ConversationHost>>,
}

/// Bounded capacity for the single-threaded domain actor command channel (S20).
const ACTOR_CHANNEL_CAPACITY: usize = 1024;

struct ActorPromptReader {
    tx: mpsc::Sender<ActorCmd>,
}

impl PromptReader for ActorPromptReader {
    fn snapshot(&self) -> BoxFuture<'_, anyhow::Result<SessionSnapshot>> {
        let tx = self.tx.clone();
        Box::pin(async move {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(ActorCmd::FetchSnapshot { reply: reply_tx })
                .await
                .map_err(|_| anyhow::anyhow!("session core actor stopped"))?;
            reply_rx
                .await
                .map_err(|_| anyhow::anyhow!("session core actor dropped"))?
        })
    }

    fn read<'a>(
        &'a self,
        pane: &'a HerdrPane,
        _panes: &'a [HerdrPane],
    ) -> BoxFuture<'a, anyhow::Result<Option<Option<String>>>> {
        let tx = self.tx.clone();
        let pane_id = pane.pane_id.clone();
        Box::pin(async move {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(ActorCmd::DetectPromptJson {
                pane_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("session core actor stopped"))?;
            let shown = reply_rx
                .await
                .map_err(|_| anyhow::anyhow!("session core actor dropped"))??;
            Ok(Some(shown))
        })
    }
}

struct ClientPromptWatchSink {
    clients: Arc<Mutex<HashMap<ClientId, ClientEntry>>>,
}

impl PromptWatchSink for ClientPromptWatchSink {
    fn on_prompt_changed(&self, pane_id: &str, signature: &str) {
        let sinks: Vec<Arc<dyn ClientSink>> = {
            let guard = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .filter(|c| !c.closing && c.prompt_watches.contains(pane_id))
                .map(|c| Arc::clone(&c.sink))
                .collect()
        };
        let frame = json!({
            "type": "prompt-changed",
            "pane_id": pane_id,
            "signature": signature,
        });
        for sink in sinks {
            send_json(sink.as_ref(), &frame);
        }
    }

    fn on_prompt_ended(&self, pane_id: &str) {
        let sinks: Vec<Arc<dyn ClientSink>> = {
            let mut guard = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for c in guard.values_mut() {
                if c.prompt_watches.remove(pane_id) && !c.closing {
                    out.push(Arc::clone(&c.sink));
                }
            }
            out
        };
        // Exact frame shape from `server/core/prompt-watch.ts:28-33`.
        let frame = json!({
            "type": "error",
            "code": "prompt_watch_ended",
            "message": "the pane closed or its screen could not be read",
            "pane_id": pane_id,
        });
        for sink in sinks {
            send_json(sink.as_ref(), &frame);
        }
    }
}

enum ActorCmd {
    FetchSnapshot {
        reply: oneshot::Sender<anyhow::Result<SessionSnapshot>>,
    },
    DetectPromptJson {
        pane_id: String,
        reply: oneshot::Sender<anyhow::Result<Option<String>>>,
    },
    PromptHttp {
        req: PromptHttpRequest,
        reply: oneshot::Sender<HttpReply>,
    },
    ReconcileAgyDeliveries {
        pane_id: String,
        user_messages: Vec<(String, String, Option<u64>)>,
        reply: oneshot::Sender<()>,
    },
    ConfirmClaudeModelSwitch {
        pane_id: String,
        model: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SubmitWs {
        client_id: ClientId,
        frame: SubmitFrame,
        reply: oneshot::Sender<()>,
    },
    PendingActionWs {
        client_id: ClientId,
        frame: PendingActionFrame,
        reply: oneshot::Sender<()>,
    },
    InputWs {
        client_id: ClientId,
        frame: InputFrame,
        reply: oneshot::Sender<()>,
    },
    KeysWs {
        client_id: ClientId,
        frame: KeysFrame,
        reply: oneshot::Sender<()>,
    },
    SecretWs {
        client_id: ClientId,
        frame: SecretFrame,
        reply: oneshot::Sender<()>,
    },
    InsertWs {
        client_id: ClientId,
        frame: InsertFrame,
        reply: oneshot::Sender<()>,
    },
    NotePersonTyped {
        pane_id: String,
        reply: oneshot::Sender<()>,
    },
    QueueFirstMessage {
        pane_id: String,
        raw: String,
        kind: String,
        requester: Option<String>,
        launched_pid: Option<i64>,
        reply: oneshot::Sender<Result<PendingMessage, PendingQueueError>>,
    },
    ClientDisconnected {
        client_id: ClientId,
        reply: oneshot::Sender<()>,
    },
    ClientRoleChanged {
        client_id: ClientId,
        role: ClientRole,
        reply: oneshot::Sender<()>,
    },
    ClientAttached {
        client_id: ClientId,
        pane_id: String,
        reply: oneshot::Sender<()>,
    },
    Tick100ms {
        reply: oneshot::Sender<()>,
    },
    PaneMoved {
        from: String,
        to: String,
        reply: oneshot::Sender<()>,
    },
    FreeAgentInput {
        pane_id: String,
        reply: oneshot::Sender<bool>,
    },
    HookContextChanged {
        pane_id: String,
        reply: oneshot::Sender<()>,
    },
    HoldsPending {
        pane_id: String,
        reply: oneshot::Sender<bool>,
    },
    InputEmpty {
        pane_id: String,
        reply: oneshot::Sender<bool>,
    },
    RegisterApprovalHook {
        pane_id: String,
        kind: String,
        request: ApprovalRequest,
        reply: oneshot::Sender<Option<(String, oneshot::Receiver<Option<ApprovalDecision>>)>>,
    },
    HeldApprovals {
        pane_id: String,
        reply: oneshot::Sender<Vec<HeldApproval>>,
    },
    RuntimeCapabilities {
        reply: oneshot::Sender<RuntimeCapabilities>,
    },
    RegisterCodexThread {
        thread: CodexThreadRecord,
        reply: oneshot::Sender<()>,
    },
    CodexOpenRollout {
        pane_id: String,
        cwd: Option<String>,
        reply: oneshot::Sender<Option<String>>,
    },
    HubResume {
        reply: oneshot::Sender<(String, bool)>,
    },
    HubEnsureListening {
        reply: oneshot::Sender<anyhow::Result<String>>,
    },
    HubAcceptConnection {
        reply: oneshot::Sender<Option<SocketId>>,
    },
    HubSocketData {
        socket_id: SocketId,
        chunk: Vec<u8>,
        reply: oneshot::Sender<Vec<SocketAction>>,
    },
    HubSocketInitialTimeout {
        socket_id: SocketId,
        reply: oneshot::Sender<Vec<SocketAction>>,
    },
    HubSocketClose {
        socket_id: SocketId,
        reply: oneshot::Sender<Vec<SocketAction>>,
    },
    HubPendingTimeout {
        pane_id: String,
        id: String,
        reply: oneshot::Sender<Vec<SocketAction>>,
    },
    HubPrepareLaunchArgs {
        kind: String,
        pane_id: String,
        args: Option<Vec<String>>,
        version: Option<String>,
        cwd: Option<std::path::PathBuf>,
        reply: oneshot::Sender<Option<Vec<String>>>,
    },
    HubForget {
        pane_id: String,
        reply: oneshot::Sender<Vec<SocketAction>>,
    },
    CodexLaunch {
        pane_id: String,
        args: Option<Vec<String>>,
        version: Option<String>,
        reply: oneshot::Sender<Option<(std::path::PathBuf, u64)>>,
    },
    CodexPollSocket {
        pane_id: String,
        reply: oneshot::Sender<Option<String>>,
    },
    CodexConnectTimeout {
        pane_id: String,
        reply: oneshot::Sender<()>,
    },
    CodexTakeOutbound {
        pane_id: String,
        reply: oneshot::Sender<Vec<Value>>,
    },
    CodexReceive {
        pane_id: String,
        payload: String,
        reply: oneshot::Sender<Vec<Value>>,
    },
    CodexClose {
        pane_id: String,
        reply: oneshot::Sender<()>,
    },
    CodexForget {
        pane_id: String,
        reply: oneshot::Sender<()>,
    },
    Stop,
}

/// Optional callback invoked whenever `ApprovalHub` emits `SocketAction`s (e.g. sealed answers).
pub type HubActionSink = Arc<dyn Fn(Vec<SocketAction>) + Send + Sync>;

struct ActorState {
    bridge: SyncHerdrBridge,
    acp: Option<Arc<dyn AcpHost>>,
    conv: Option<Arc<dyn ConversationHost>>,
    pending: PendingController,
    status: StatusHub<CopilotActivityBridge>,
    input_lane: InputLane,
    submitter: Submitter,
    approvals: ApprovalHub,
    codex_servers: CodexServers,
    codex_reader: CodexLiveReader,
    codex_store_mem: MemoryCodexThreadStore,
    codex_store: Arc<dyn CodexThreadStore>,
    codex_store_is_override: bool,
    hub_action_sink: Option<HubActionSink>,
    prompt_tracker: PromptTracker,
    opencode_state: OpenCodePromptState,
    runtime: RuntimeAdapters,
    waiting_panes: HashSet<String>,
    next_sighting_id: u64,
    sightings: HashMap<u64, (ClientId, String)>,
    last_snapshot: Option<SessionSnapshot>,
    read_seq: u64,
}

fn to_pending_status(status: &PaneAgentStatus) -> PendingAgentStatus {
    match status {
        PaneAgentStatus::Blocked => PendingAgentStatus::Blocked,
        PaneAgentStatus::Done => PendingAgentStatus::Done,
        PaneAgentStatus::Idle => PendingAgentStatus::Idle,
        PaneAgentStatus::Unknown => PendingAgentStatus::Unknown,
        PaneAgentStatus::Working => PendingAgentStatus::Working,
        PaneAgentStatus::Other(s) => PendingAgentStatus::Other(s.clone()),
    }
}

impl ActorState {
    fn new(
        bridge: SyncHerdrBridge,
        acp: Option<Arc<dyn AcpHost>>,
        conv: Option<Arc<dyn ConversationHost>>,
        codex_store_override: Option<Arc<dyn CodexThreadStore>>,
        hub_options: Option<HubOptions>,
        codex_options: Option<CodexServersOptions>,
        hub_action_sink: Option<HubActionSink>,
    ) -> Self {
        let submitter = build_submitter(&bridge.config);
        let copilot_bridge = CopilotActivityBridge::new(Arc::clone(&bridge.probe));
        let pc_id = bridge.config.pc_id.clone();
        let status = StatusHub::with_copilot(
            StatusHubConfig::default(),
            Box::new(move || Some(pc_id.clone())),
            Box::new(|| false),
            copilot_bridge,
        );
        // Register Claude + baseline approval adapters (`claude`, `copilot`, `omp`, `pi`).
        let mut adapters: Vec<Arc<dyn ApprovalAdapter>> = vec![Arc::new(claude_approvals())];
        adapters.extend(approval_adapters());
        let approvals = ApprovalHub::new(
            bridge.config.approvals_dir.clone(),
            adapters,
            hub_options.unwrap_or_default(),
        );
        let codex_servers = CodexServers::new(codex_options.unwrap_or_default());
        let codex_reader = CodexLiveReader::default();
        let codex_store_mem = MemoryCodexThreadStore::new();
        let codex_store_is_override = codex_store_override.is_some();
        let codex_store: Arc<dyn CodexThreadStore> = codex_store_override
            .unwrap_or_else(|| Arc::new(codex_store_mem.clone()));
        let pending = PendingController::new(PendingQueueConfig::default());
        let input_lane = create_input_lane(InputLaneConfig::default());
        let runtime = RuntimeAdapters::new();

        Self {
            bridge,
            acp,
            conv,
            pending,
            status,
            input_lane,
            submitter,
            approvals,
            codex_servers,
            codex_reader,
            codex_store_mem,
            codex_store,
            codex_store_is_override,
            hub_action_sink,
            prompt_tracker: PromptTracker::default(),
            opencode_state: OpenCodePromptState::default(),
            runtime,
            waiting_panes: HashSet::new(),
            next_sighting_id: 1,
            sightings: HashMap::new(),
            last_snapshot: None,
            read_seq: 0,
        }
    }

    fn flush_hub_actions(&mut self, mut extra: Vec<SocketAction>) {
        let buffered = self.approvals.take_unflushed_actions();
        extra.extend(buffered);
        if !extra.is_empty()
            && let Some(sink) = &self.hub_action_sink
        {
            sink(extra);
        }
    }

    fn refresh_snapshot(&mut self) -> anyhow::Result<SessionSnapshot> {
        let snap = self
            .bridge
            .fetch_snapshot()
            .map_err(|e| anyhow::anyhow!(e.message))?;
        if let Some(conv) = &self.conv {
            conv.on_snapshot_refreshed(&snap);
        }

        self.read_seq = self.read_seq.saturating_add(1);
        let raw_snap = RawSnapshot {
            panes: snap
                .panes
                .iter()
                .map(|p| RawPane {
                    pane: p.clone(),
                    terminal_id: Some(p.pane_id.clone()),
                    revision: Some(self.read_seq),
                })
                .collect(),
            agents: Vec::new(),
            tabs: Vec::new(),
        };

        let prev_statuses: HashMap<String, PaneAgentStatus> = self
            .last_snapshot
            .as_ref()
            .map(|prev| {
                prev.panes
                    .iter()
                    .map(|p| (p.pane_id.clone(), p.agent_status.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let had_prev = self.last_snapshot.is_some();

        let mut drain_queue = Vec::new();
        let mut pending_status_updates = Vec::new();
        {
            let mut host = SessionStatusHost {
                bridge: &self.bridge,
                drain_queue: &mut drain_queue,
                pending_status_updates: &mut pending_status_updates,
            };
            let _ = self.status.apply_raw_snapshot(
                &mut host,
                raw_snap,
                self.read_seq,
                self.read_seq,
                None,
            );
            if had_prev {
                for pane in &snap.panes {
                    let prev_st = prev_statuses.get(&pane.pane_id);
                    if prev_st != Some(&pane.agent_status) {
                        let st = match &pane.agent_status {
                            PaneAgentStatus::Blocked => StatusAgentStatus::Blocked,
                            PaneAgentStatus::Done => StatusAgentStatus::Done,
                            PaneAgentStatus::Idle => StatusAgentStatus::Idle,
                            PaneAgentStatus::Working => StatusAgentStatus::Working,
                            PaneAgentStatus::Unknown | PaneAgentStatus::Other(_) => {
                                StatusAgentStatus::Unknown
                            }
                        };
                        let _ = self.status.on_status(
                            &mut host,
                            &pane.pane_id,
                            st,
                            pane.agent.as_deref(),
                            None,
                            None,
                        );
                    }
                }
            }
            self.status.sidebar_tick(&mut host);
            self.status.wait_timer_tick(&mut host);
        }

        for (pane_id, status) in pending_status_updates {
            self.pending
                .pending
                .status(&pane_id, to_pending_status(&status));
        }
        for pane in &snap.panes {
            let p_status = to_pending_status(&pane.agent_status);
            self.pending.pending.status(&pane.pane_id, p_status);
            if matches!(
                pane.agent_status,
                PaneAgentStatus::Idle | PaneAgentStatus::Done
            ) && self.pending.pending.holds(&pane.pane_id)
                && !drain_queue.contains(&pane.pane_id)
            {
                drain_queue.push(pane.pane_id.clone());
            }
        }
        for pane_id in drain_queue {
            self.drain_pending_pane(&pane_id);
        }
        for pane in &snap.panes {
            let mut host = SessionPendingHost {
                bridge: &self.bridge,
                submitter: &mut self.submitter,
                approvals: &self.approvals,
                codex_reader: &mut self.codex_reader,
                codex_store: &self.codex_store,
                herdr_runtime: &self.runtime.herdr_runtime,
                waiting_panes: &self.waiting_panes,
                next_sighting_id: &mut self.next_sighting_id,
                sightings: &mut self.sightings,
            };
            if pane.agent.as_deref() == Some("codex") {
                self.pending
                    .reconcile_codex_deliveries(&mut host, &pane.pane_id);
            }
            // Reconcile pending Pi typed receipts against Pi's JSONL transcript (`reconcilePiDeliveries`);
            // fast O(1) no-op when `pi_tracker` has no pending receipts on this pane.
            self.pending
                .reconcile_pi_deliveries(&mut host, &pane.pane_id);
            self.pending.flush_updates(&mut host);
            if pane.agent_status == PaneAgentStatus::Idle {
                self.drain_pending_pane(&pane.pane_id);
            }
        }

        self.last_snapshot = Some(snap.clone());
        Ok(snap)
    }

    fn drain_pending_pane(&mut self, pane_id: &str) {
        let mut host = SessionPendingHost {
            bridge: &self.bridge,
            submitter: &mut self.submitter,
            approvals: &self.approvals,
            codex_reader: &mut self.codex_reader,
            codex_store: &self.codex_store,
            herdr_runtime: &self.runtime.herdr_runtime,
            waiting_panes: &self.waiting_panes,
            next_sighting_id: &mut self.next_sighting_id,
            sightings: &mut self.sightings,
        };
        self.pending.drain_pending(&mut host, pane_id);
        self.pending.flush_updates(&mut host);
    }

    fn detect_prompt_json(&mut self, pane_id: &str) -> anyhow::Result<Option<String>> {
        let now_ms = self.bridge.clock.now_ms();
        let mut host = SessionPromptHost {
            bridge: &self.bridge,
            approvals: &mut self.approvals,
            codex_servers: &mut self.codex_servers,
            codex_reader: &mut self.codex_reader,
            codex_store: &self.codex_store,
            acp: self.acp.as_ref(),
            on_keys_sent: None,
        };
        let res = read_prompt(
            &mut host,
            &mut self.prompt_tracker,
            &mut self.opencode_state,
            pane_id,
            &ReadKnownOptions::default(),
            now_ms,
        )
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        if let Some(stamped) = res.stamped {
            let parsed = stamped.parsed;
            self.waiting_panes.insert(pane_id.to_owned());
            let shown = serde_json::to_string(&parsed).unwrap_or_default();
            Ok(Some(shown))
        } else {
            self.waiting_panes.remove(pane_id);
            Ok(None)
        }
    }

    fn handle_prompt_http(&mut self, req: &PromptHttpRequest) -> HttpReply {
        let mut host = SessionPromptHost {
            bridge: &self.bridge,
            approvals: &mut self.approvals,
            codex_servers: &mut self.codex_servers,
            codex_reader: &mut self.codex_reader,
            codex_store: &self.codex_store,
            acp: self.acp.as_ref(),
            on_keys_sent: None,
        };
        let opts = PromptAnswerOptions::default();
        match handle_prompt_request(
            &mut host,
            &mut self.prompt_tracker,
            &mut self.opencode_state,
            req,
            &opts,
        ) {
            Some(resp) => {
                let status =
                    StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                HttpReply::json(status, &resp.body)
            }
            None => {
                HttpReply::api_error(StatusCode::NOT_FOUND, "not_found", "unknown prompt route")
            }
        }
    }

    fn handle_cmd(&mut self, cmd: ActorCmd) -> bool {
        match cmd {
            ActorCmd::Stop => {
                self.status.stop();
                let actions = self.approvals.stop();
                self.codex_servers.stop(&mut self.approvals);
                self.flush_hub_actions(actions);
                return false;
            }
            ActorCmd::FetchSnapshot { reply } => {
                let _ = reply.send(self.refresh_snapshot());
            }
            ActorCmd::DetectPromptJson { pane_id, reply } => {
                let _ = reply.send(self.detect_prompt_json(&pane_id));
            }
            ActorCmd::PromptHttp { req, reply } => {
                let out = self.handle_prompt_http(&req);
                self.flush_hub_actions(Vec::new());
                let _ = reply.send(out);
            }
            ActorCmd::ReconcileAgyDeliveries {
                pane_id,
                user_messages,
                reply,
            } => {
                let mut host = SessionPendingHost {
                    bridge: &self.bridge,
                    submitter: &mut self.submitter,
                    approvals: &self.approvals,
                    codex_reader: &mut self.codex_reader,
                    codex_store: &self.codex_store,
                    herdr_runtime: &self.runtime.herdr_runtime,
                    waiting_panes: &self.waiting_panes,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                self.pending.reconcile_agy_deliveries(
                    &pane_id,
                    &user_messages,
                    &mut host,
                );
                let _ = reply.send(());
            }
            ActorCmd::ConfirmClaudeModelSwitch {
                pane_id,
                model,
                reply,
            } => {
                let mut host = SessionPromptHost {
                    bridge: &self.bridge,
                    approvals: &mut self.approvals,
                    codex_servers: &mut self.codex_servers,
                    codex_reader: &mut self.codex_reader,
                    codex_store: &self.codex_store,
                    acp: self.acp.as_ref(),
                    on_keys_sent: None,
                };
                let opts = PromptAnswerOptions::default();
                let res = confirm_claude_model_switch(
                    &mut host,
                    &mut self.prompt_tracker,
                    &mut self.opencode_state,
                    &pane_id,
                    &model,
                    None,
                    &opts,
                )
                .map(|_| ())
                .map_err(|e| e.to_string());
                let _ = reply.send(res);
            }
            ActorCmd::SubmitWs {
                client_id,
                frame,
                reply,
            } => {
                let _ = self.refresh_snapshot();
                let mut host = SessionPendingHost {
                    bridge: &self.bridge,
                    submitter: &mut self.submitter,
                    approvals: &self.approvals,
                    codex_reader: &mut self.codex_reader,
                    codex_store: &self.codex_store,
                    herdr_runtime: &self.runtime.herdr_runtime,
                    waiting_panes: &self.waiting_panes,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                self.pending.handle_submit(&mut host, client_id.0, &frame);
                self.pending.flush_updates(&mut host);
                let _ = reply.send(());
            }
            ActorCmd::PendingActionWs {
                client_id,
                frame,
                reply,
            } => {
                let mut host = SessionPendingHost {
                    bridge: &self.bridge,
                    submitter: &mut self.submitter,
                    approvals: &self.approvals,
                    codex_reader: &mut self.codex_reader,
                    codex_store: &self.codex_store,
                    herdr_runtime: &self.runtime.herdr_runtime,
                    waiting_panes: &self.waiting_panes,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                self.pending
                    .handle_pending_action(&mut host, client_id.0, &frame);
                self.pending.flush_updates(&mut host);
                let _ = reply.send(());
            }
            ActorCmd::InputWs {
                client_id,
                frame,
                reply,
            } => {
                let mut host = SessionInputLaneHost {
                    bridge: &self.bridge,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                self.input_lane.handle_input(client_id.0, frame, &mut host);
                let _ = reply.send(());
            }
            ActorCmd::KeysWs {
                client_id,
                frame,
                reply,
            } => {
                let mut host = SessionInputLaneHost {
                    bridge: &self.bridge,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                self.input_lane.handle_keys(client_id.0, frame, &mut host);
                let _ = reply.send(());
            }
            ActorCmd::SecretWs {
                client_id,
                frame,
                reply,
            } => {
                let mut host = SessionInputLaneHost {
                    bridge: &self.bridge,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                self.input_lane.handle_secret(client_id.0, frame, &mut host);
                let _ = reply.send(());
            }
            ActorCmd::InsertWs {
                client_id,
                frame,
                reply,
            } => {
                let mut host = SessionInputLaneHost {
                    bridge: &self.bridge,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                self.input_lane.handle_insert(client_id.0, frame, &mut host);
                let _ = reply.send(());
            }
            ActorCmd::NotePersonTyped { pane_id, reply } => {
                let mut input_host = SessionInputLaneHost {
                    bridge: &self.bridge,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                self.input_lane.person_typed(&pane_id, &mut input_host);
                let _ = reply.send(());
            }
            ActorCmd::QueueFirstMessage {
                pane_id,
                raw,
                kind,
                requester,
                launched_pid,
                reply,
            } => {
                let mut host = SessionPendingHost {
                    bridge: &self.bridge,
                    submitter: &mut self.submitter,
                    approvals: &self.approvals,
                    codex_reader: &mut self.codex_reader,
                    codex_store: &self.codex_store,
                    herdr_runtime: &self.runtime.herdr_runtime,
                    waiting_panes: &self.waiting_panes,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                let req_arg = match requester.as_deref() {
                    Some(cid) if !cid.is_empty() => FirstMessageRequester::ConnectionId(cid),
                    _ => FirstMessageRequester::None,
                };
                let res = self.pending.queue_first_message(
                    &mut host,
                    &pane_id,
                    &raw,
                    &kind,
                    req_arg,
                    launched_pid,
                );
                self.pending.flush_updates(&mut host);
                let _ = reply.send(res);
            }
            ActorCmd::ClientDisconnected { client_id, reply } => {
                let mut host = SessionPendingHost {
                    bridge: &self.bridge,
                    submitter: &mut self.submitter,
                    approvals: &self.approvals,
                    codex_reader: &mut self.codex_reader,
                    codex_store: &self.codex_store,
                    herdr_runtime: &self.runtime.herdr_runtime,
                    waiting_panes: &self.waiting_panes,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                self.pending.close_connection(&mut host, client_id.0);
                self.pending.flush_updates(&mut host);
                let _ = reply.send(());
            }
            ActorCmd::ClientRoleChanged {
                client_id,
                role,
                reply,
            } => {
                if role == ClientRole::Observe {
                    let mut host = SessionPendingHost {
                        bridge: &self.bridge,
                        submitter: &mut self.submitter,
                        approvals: &self.approvals,
                        codex_reader: &mut self.codex_reader,
                        codex_store: &self.codex_store,
                        herdr_runtime: &self.runtime.herdr_runtime,
                        waiting_panes: &self.waiting_panes,
                        next_sighting_id: &mut self.next_sighting_id,
                        sightings: &mut self.sightings,
                    };
                    self.pending.close_connection(&mut host, client_id.0);
                    self.pending.flush_updates(&mut host);
                }
                let _ = reply.send(());
            }
            ActorCmd::ClientAttached {
                client_id,
                pane_id,
                reply,
            } => {
                let mut host = SessionPendingHost {
                    bridge: &self.bridge,
                    submitter: &mut self.submitter,
                    approvals: &self.approvals,
                    codex_reader: &mut self.codex_reader,
                    codex_store: &self.codex_store,
                    herdr_runtime: &self.runtime.herdr_runtime,
                    waiting_panes: &self.waiting_panes,
                    next_sighting_id: &mut self.next_sighting_id,
                    sightings: &mut self.sightings,
                };
                self.pending.attached(&mut host, client_id.0, &pane_id);
                self.pending.flush_updates(&mut host);
                let _ = reply.send(());
            }
            ActorCmd::Tick100ms { reply } => {
                // 1. Expire pending queue leases & drain idle panes (`server-core.ts:100ms` tick).
                {
                    let mut host = SessionPendingHost {
                        bridge: &self.bridge,
                        submitter: &mut self.submitter,
                        approvals: &self.approvals,
                        codex_reader: &mut self.codex_reader,
                        codex_store: &self.codex_store,
                        herdr_runtime: &self.runtime.herdr_runtime,
                        waiting_panes: &self.waiting_panes,
                        next_sighting_id: &mut self.next_sighting_id,
                        sightings: &mut self.sightings,
                    };
                    self.pending.sync_clock(&host);
                    let expired_panes = self.pending.pending.expire();
                    self.pending.flush_updates(&mut host);
                    for pane_id in expired_panes {
                        self.pending.drain_pending(&mut host, &pane_id);
                    }
                    self.pending.flush_updates(&mut host);
                }
                // 2. Refresh snapshot, reconcile Codex deliveries & idle drains.
                let _ = self.refresh_snapshot();
                let _ = reply.send(());
            }
            ActorCmd::PaneMoved { from, to, reply } => {
                // STRICT ORDER (`server/core/server-core.ts`):
                // 1. `move_pending_pane` FIRST
                {
                    let mut host = SessionPendingHost {
                        bridge: &self.bridge,
                        submitter: &mut self.submitter,
                        approvals: &self.approvals,
                        codex_reader: &mut self.codex_reader,
                        codex_store: &self.codex_store,
                        herdr_runtime: &self.runtime.herdr_runtime,
                        waiting_panes: &self.waiting_panes,
                        next_sighting_id: &mut self.next_sighting_id,
                        sightings: &mut self.sightings,
                    };
                    self.pending.move_pending_pane(&mut host, &from, &to);
                    self.pending.flush_updates(&mut host);
                }
                // 2. `status.on_pane_moved` SECOND (and rebind approvals/codex)
                let rebind_actions = self.approvals.rebind(&from, &to);
                self.codex_servers.rebind(&from, &to, &mut self.approvals);
                self.flush_hub_actions(rebind_actions);
                self.codex_reader.forget_pane(&from);
                let mut drain_queue = Vec::new();
                let mut pending_status_updates = Vec::new();
                {
                    let mut host = SessionStatusHost {
                        bridge: &self.bridge,
                        drain_queue: &mut drain_queue,
                        pending_status_updates: &mut pending_status_updates,
                    };
                    let moved_status = self
                        .last_snapshot
                        .as_ref()
                        .and_then(|s| {
                            s.panes
                                .iter()
                                .find(|p| p.pane_id == to || p.pane_id == from)
                                .map(|p| p.agent_status.clone())
                        })
                        .unwrap_or(StatusAgentStatus::Working);
                    self.status
                        .on_pane_moved(&mut host, &from, &to, moved_status);
                }
                if self.waiting_panes.remove(&from) {
                    self.waiting_panes.insert(to.clone());
                }
                for (pane_id, status) in pending_status_updates {
                    self.pending
                        .pending
                        .status(&pane_id, to_pending_status(&status));
                }
                for pane_id in drain_queue {
                    self.drain_pending_pane(&pane_id);
                }
                let _ = reply.send(());
            }
            ActorCmd::FreeAgentInput { pane_id, reply } => {
                let blocked_by_queue = self.pending.pending.holds(&pane_id)
                    || self.waiting_panes.contains(&pane_id)
                    || !self.approvals.held(&pane_id).is_empty();
                if blocked_by_queue {
                    let _ = reply.send(false);
                    return true;
                }
                let pane = self.bridge.fetch_composer_pane(&pane_id).ok();
                let agent = pane.as_ref().and_then(|p| p.agent.as_deref());
                let working = pane
                    .as_ref()
                    .is_some_and(|p| p.agent_status == PaneAgentStatus::Working);
                let mut composer_host = SessionComposerHost {
                    bridge: &self.bridge,
                };
                let is_free = if agent == Some("claude") {
                    let deadline = self
                        .bridge
                        .clock
                        .now_ms()
                        .saturating_add(self.bridge.config.submit_deadline_ms);
                    let mut auth = || -> Result<(), ComposerError> { Ok(()) };
                    composer_free_claude_box(
                        &mut composer_host,
                        &pane_id,
                        working,
                        &mut auth,
                        deadline,
                        false,
                        None,
                    )
                    .is_ok()
                } else {
                    composer_free_agent_input(&mut composer_host, &pane_id, agent, None, true)
                        .is_ok()
                };
                let _ = reply.send(is_free);
            }
            ActorCmd::HookContextChanged { pane_id, reply } => {
                let _ = self.detect_prompt_json(&pane_id);
                let _ = reply.send(());
            }
            ActorCmd::HoldsPending { pane_id, reply } => {
                let holds = self.pending.pending.holds(&pane_id);
                let _ = reply.send(holds);
            }
            ActorCmd::InputEmpty { pane_id, reply } => {
                if self.input_lane.is_pane_busy(&pane_id) {
                    let _ = reply.send(false);
                    return true;
                }
                let pane = self.bridge.fetch_composer_pane(&pane_id).ok();
                let is_claude = pane
                    .as_ref()
                    .and_then(|p| p.agent.as_deref())
                    .is_some_and(|a| a == "claude");
                let empty = if is_claude {
                    let mut composer_host = SessionComposerHost {
                        bridge: &self.bridge,
                    };
                    match claude_box_reads(&mut composer_host, &pane_id) {
                        Ok((live, colors)) => claude_input_empty(&live, colors.as_deref()),
                        Err(_) => false,
                    }
                } else {
                    true
                };
                let _ = reply.send(empty);
            }
            ActorCmd::RegisterApprovalHook {
                pane_id,
                kind,
                request,
                reply,
            } => {
                fn parse_hook_decision(label: &str) -> Option<ApprovalDecision> {
                    let lower = label.to_ascii_lowercase();
                    if lower.contains("allow")
                        || lower.contains("yes")
                        || lower.contains("always")
                        || lower.contains("approve")
                    {
                        Some(ApprovalDecision::Allow)
                    } else if lower.contains("deny") || lower.contains("no") {
                        Some(ApprovalDecision::Deny)
                    } else {
                        None
                    }
                }
                let source = Arc::new(SimpleApprovalSource::new(kind, parse_hook_decision));
                let (tx, rx) = oneshot::channel();
                let handle = self.approvals.hold(&pane_id, source, request, move |dec| {
                    let _ = tx.send(dec);
                });
                if let Some(h) = handle {
                    self.waiting_panes.insert(pane_id);
                    let _ = reply.send(Some((h.id.clone(), rx)));
                } else {
                    let _ = reply.send(None);
                }
            }
            ActorCmd::HeldApprovals { pane_id, reply } => {
                let held = self.approvals.held(&pane_id);
                let _ = reply.send(held);
            }
            ActorCmd::RuntimeCapabilities { reply } => {
                let _ = reply.send(self.runtime.capabilities());
            }
            ActorCmd::RegisterCodexThread { thread, reply } => {
                self.codex_store_mem.insert(thread);
                if !self.codex_store_is_override {
                    self.codex_store = Arc::new(self.codex_store_mem.clone());
                }
                let _ = reply.send(());
            }
            ActorCmd::CodexOpenRollout {
                pane_id,
                cwd,
                reply,
            } => {
                let env = SessionCodexLiveEnv {
                    bridge: &self.bridge,
                    store: &self.codex_store,
                };
                let out = self
                    .codex_reader
                    .codex_open_rollout(&env, &pane_id, cwd.as_deref(), None)
                    .ok()
                    .flatten();
                let _ = reply.send(out);
            }
            ActorCmd::HubResume { reply } => {
                self.approvals.resume();
                let addr = self.approvals.address().to_owned();
                let listening = self.approvals.is_listening();
                let _ = reply.send((addr, listening));
            }
            ActorCmd::HubEnsureListening { reply } => {
                let res = self
                    .approvals
                    .ensure_listening()
                    .map(|()| self.approvals.address().to_owned())
                    .map_err(|e| anyhow::anyhow!("approval hub listen prep failed: {e}"));
                let _ = reply.send(res);
            }
            ActorCmd::HubAcceptConnection { reply } => {
                let _ = reply.send(self.approvals.accept_connection());
            }
            ActorCmd::HubSocketData {
                socket_id,
                chunk,
                reply,
            } => {
                let actions = self.approvals.on_socket_data(socket_id, &chunk);
                let _ = reply.send(actions);
            }
            ActorCmd::HubSocketInitialTimeout { socket_id, reply } => {
                let actions = self.approvals.on_socket_initial_timeout(socket_id);
                let _ = reply.send(actions);
            }
            ActorCmd::HubSocketClose { socket_id, reply } => {
                let actions = self.approvals.on_socket_close(socket_id);
                let _ = reply.send(actions);
            }
            ActorCmd::HubPendingTimeout { pane_id, id, reply } => {
                let actions = self.approvals.on_pending_timeout(&pane_id, &id);
                let _ = reply.send(actions);
            }
            ActorCmd::HubPrepareLaunchArgs {
                kind,
                pane_id,
                args,
                version,
                cwd,
                reply,
            } => {
                let out = self.approvals.launch_args(
                    &kind,
                    &pane_id,
                    args.as_deref(),
                    version.as_deref(),
                    cwd.as_deref(),
                );
                let _ = reply.send(out);
            }
            ActorCmd::HubForget { pane_id, reply } => {
                let actions = self.approvals.forget(&pane_id);
                let _ = reply.send(actions);
            }
            ActorCmd::CodexLaunch {
                pane_id,
                args,
                version,
                reply,
            } => {
                let out = self
                    .codex_servers
                    .launch(
                        &pane_id,
                        args.as_deref(),
                        version.as_deref(),
                        &mut self.approvals,
                    )
                    .map(|p| (p, self.codex_servers.connect_ms()));
                let _ = reply.send(out);
            }
            ActorCmd::CodexPollSocket { pane_id, reply } => {
                let sock = if self.codex_servers.poll_socket(&pane_id) {
                    self.codex_servers
                        .connection(&pane_id)
                        .map(|c| c.socket_path().to_owned())
                } else {
                    None
                };
                let _ = reply.send(sock);
            }
            ActorCmd::CodexConnectTimeout { pane_id, reply } => {
                self.codex_servers.on_connect_timeout(&pane_id);
                let _ = reply.send(());
            }
            ActorCmd::CodexTakeOutbound { pane_id, reply } => {
                let frames = self
                    .codex_servers
                    .connection_mut(&pane_id)
                    .map(|c| c.take_outbound())
                    .unwrap_or_default();
                let _ = reply.send(frames);
            }
            ActorCmd::CodexReceive {
                pane_id,
                payload,
                reply,
            } => {
                let frames = if let Some(conn) = self.codex_servers.connection_mut(&pane_id) {
                    conn.receive(&payload, &mut self.approvals);
                    conn.take_outbound()
                } else {
                    Vec::new()
                };
                self.flush_hub_actions(Vec::new());
                let _ = reply.send(frames);
            }
            ActorCmd::CodexClose { pane_id, reply } => {
                if let Some(conn) = self.codex_servers.connection_mut(&pane_id) {
                    conn.close(&mut self.approvals);
                }
                self.flush_hub_actions(Vec::new());
                let _ = reply.send(());
            }
            ActorCmd::CodexForget { pane_id, reply } => {
                self.codex_servers.forget(&pane_id, &mut self.approvals);
                self.flush_hub_actions(Vec::new());
                let _ = reply.send(());
            }
        }
        true
    }
}

/// Top-level `Send + Sync` Ovis narrow domain session core (`server/core/server-core.ts`).
pub struct SessionCore {
    config: Arc<SessionCoreConfig>,
    bridge: SyncHerdrBridge,
    seen: Arc<SeenStore>,
    prompt_monitor: Arc<PromptMonitor>,
    browser_control: Arc<BrowserControl>,
    fap_events: Arc<FapEvents>,
    acp: Option<Arc<dyn AcpHost>>,
    conv: Option<Arc<dyn ConversationHost>>,
    pane_locks: Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
    actor_tx: mpsc::Sender<ActorCmd>,
    actor_join: Mutex<Option<std::thread::JoinHandle<()>>>,
    ticker_join: Mutex<Option<tokio::task::JoinHandle<()>>>,
    prompt_ticker_join: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SessionCore {
    /// Constructs a new [`SessionCore`] and spawns its dedicated single-threaded actor OS thread.
    pub fn new(deps: SessionCoreDeps) -> anyhow::Result<Arc<Self>> {
        Self::new_with_hooks(deps, None, None, None, None)
    }

    /// Constructs a new [`SessionCore`] with injectable production Codex thread store,
    /// `ApprovalHub` options, `CodexServers` options, and `SocketAction` callback sink.
    pub fn new_with_hooks(
        deps: SessionCoreDeps,
        codex_store: Option<Arc<dyn CodexThreadStore>>,
        hub_options: Option<HubOptions>,
        codex_options: Option<CodexServersOptions>,
        hub_action_sink: Option<HubActionSink>,
    ) -> anyhow::Result<Arc<Self>> {
        let rt = tokio::runtime::Handle::current();
        let config = Arc::new(deps.config);
        let clients: Arc<Mutex<HashMap<ClientId, ClientEntry>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let bridge = SyncHerdrBridge {
            rt,
            herdr: Arc::clone(&deps.herdr),
            clock: Arc::clone(&deps.clock),
            probe: Arc::clone(&deps.probe),
            config: Arc::clone(&config),
            clients: Arc::clone(&clients),
            pane_circuits: Arc::new(Mutex::new(HashMap::new())),
            pane_writers: Arc::new(Mutex::new(HashMap::new())),
        };

        let (actor_tx, mut actor_rx) = mpsc::channel::<ActorCmd>(ACTOR_CHANNEL_CAPACITY);
        let actor_bridge = bridge.clone();
        let actor_acp = deps.acp.clone();
        let actor_conv = deps.conversation.clone();

        let actor_join = std::thread::Builder::new()
            .name("ovis-session-core-actor".to_owned())
            .spawn(move || {
                let mut state = ActorState::new(
                    actor_bridge,
                    actor_acp,
                    actor_conv,
                    codex_store,
                    hub_options,
                    codex_options,
                    hub_action_sink,
                );
                while let Some(cmd) = actor_rx.blocking_recv() {
                    if !state.handle_cmd(cmd) {
                        break;
                    }
                }
            })?;

        let seen = Arc::new(SeenStore::new(
            config.state_dir.clone(),
            Arc::clone(&deps.fs),
            Some(Arc::new(|_pc, _epoch| false)),
        ));

        let prompt_reader: Arc<dyn PromptReader> = Arc::new(ActorPromptReader {
            tx: actor_tx.clone(),
        });
        let prompt_sink: Arc<dyn PromptWatchSink> = Arc::new(ClientPromptWatchSink {
            clients: Arc::clone(&clients),
        });
        let prompt_monitor = Arc::new(PromptMonitor::new(prompt_reader, prompt_sink));

        let browser_control = Arc::new(BrowserControl::new(deps.browser));
        let fap_events = Arc::new(FapEvents::new(deps.fap_events));

        Ok(Arc::new(Self {
            config,
            bridge,
            seen,
            prompt_monitor,
            browser_control,
            fap_events,
            acp: deps.acp,
            conv: deps.conversation,
            pane_locks: Arc::new(Mutex::new(HashMap::new())),
            actor_tx,
            actor_join: Mutex::new(Some(actor_join)),
            ticker_join: Mutex::new(None),
            prompt_ticker_join: Mutex::new(None),
        }))
    }

    /// Starts the 100ms core loop (`pending.expire() -> drain_pending` & snapshot reconcile)
    /// and the `prompt_poll_ms` (default 500ms) `PromptMonitor` polling loop (`server-core.ts:start`).
    pub fn start(self: &Arc<Self>) {
        let mut ticker_guard = self.ticker_join.lock().unwrap_or_else(|e| e.into_inner());
        if ticker_guard.is_none() {
            let core = Arc::clone(self);
            *ticker_guard = Some(tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(100));
                loop {
                    interval.tick().await;
                    if core.actor_tx.is_closed() {
                        break;
                    }
                    core.tick_once().await;
                }
            }));
        }
        drop(ticker_guard);

        let mut prompt_guard = self
            .prompt_ticker_join
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if prompt_guard.is_none() {
            let monitor = Arc::clone(&self.prompt_monitor);
            let actor_tx = self.actor_tx.clone();
            let poll_ms = self.config.prompt_poll_ms.max(50);
            *prompt_guard = Some(tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(poll_ms));
                loop {
                    interval.tick().await;
                    if actor_tx.is_closed() {
                        break;
                    }
                    monitor.tick(None).await;
                }
            }));
        }
    }

    /// Stops all background loops, closes `SeenStore`, and shuts down the actor thread (`server-core.ts:stop`).
    pub async fn stop(&self) {
        if let Some(handle) = self
            .ticker_join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        if let Some(handle) = self
            .prompt_ticker_join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        self.prompt_monitor.stop();
        self.fap_events.stop();
        self.seen.close().await;
        let _ = self.actor_tx.send(ActorCmd::Stop).await;
        let join = self
            .actor_join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(join) = join {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = join.join();
            })
            .await;
        }
    }

    /// Executes one deterministic 100ms core tick (`pending.expire() -> drain_pending` & reconcile).
    pub async fn tick_once(&self) {
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::Tick100ms { reply: tx }).await
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Executes one deterministic `PromptMonitor` polling tick.
    pub async fn tick_prompt_monitor(&self) {
        self.prompt_monitor.tick(None).await;
    }

    /// Migrates all state when a pane moves from `from` to `to` (`server/core/server-core.ts:paneMoved`).
    ///
    /// Strict ordering preserved:
    /// 1. `pending.move_pending_pane(from, to)`
    /// 2. `status.on_pane_moved(from, to)` (+ approvals/codex rebind)
    /// 3. client attached/resume/prompt-watch migration + `seen.moved(pc_id, from, to, |id| id)`
    pub async fn pane_moved(&self, from: &str, to: &str) {
        if from == to {
            return;
        }
        {
            let mut clients = self
                .bridge
                .clients
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for c in clients.values_mut() {
                if c.attached_panes.remove(from) {
                    c.attached_panes.insert(to.to_owned());
                }
                if let Some(resume) = c.receipt_resume_ids.remove(from) {
                    c.receipt_resume_ids.insert(to.to_owned(), resume);
                }
                if c.prompt_watches.remove(from) {
                    c.prompt_watches.insert(to.to_owned());
                }
            }
        }
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::PaneMoved {
                from: from.to_owned(),
                to: to.to_owned(),
                reply: tx,
            }).await
            .is_ok()
        {
            let _ = rx.await;
        }
        let _ = self.seen.moved(&self.config.pc_id, from, to, |id| id).await;
        self.prune_pane_lock(from);
    }

    /// Returns `true` if `pane_id` has no pending messages, active approval cards, or typed drafts.
    pub async fn free_agent_input(&self, pane_id: &str) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::FreeAgentInput {
                pane_id: pane_id.to_owned(),
                reply: tx,
            }).await
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Reconciles uncertain Agy send-now deliveries against real user turns from Agy's transcript.
    pub async fn reconcile_agy_deliveries(
        &self,
        pane_id: String,
        user_messages: Vec<(String, String, Option<u64>)>,
    ) {
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::ReconcileAgyDeliveries {
                pane_id,
                user_messages,
                reply: tx,
            })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Notifies the core that hook/approval context changed on `pane_id` and wakes prompt watches.
    pub async fn hook_context_changed(&self, pane_id: &str) {
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::HookContextChanged {
                pane_id: pane_id.to_owned(),
                reply: tx,
            }).await
            .is_ok()
        {
            let _ = rx.await;
        }
        if self.prompt_monitor.mark_wake(pane_id) {
            let mut set = HashSet::new();
            set.insert(pane_id.to_owned());
            self.prompt_monitor.tick(Some(set)).await;
        }
    }

    /// Returns `true` iff `pane_id` currently holds a pending/queued composer message.
    pub async fn holds_pending(&self, pane_id: &str) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::HoldsPending {
                pane_id: pane_id.to_owned(),
                reply: tx,
            }).await
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Returns `true` iff `pane_id` has no in-flight input lane work and its Claude box is empty.
    pub async fn input_empty(&self, pane_id: &str) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::InputEmpty {
                pane_id: pane_id.to_owned(),
                reply: tx,
            }).await
            .is_err()
        {
            return true;
        }
        rx.await.unwrap_or(true)
    }

    /// Returns the live [`RuntimeCapabilities`] from `HerdrCoreRuntime`.
    pub async fn runtime_capabilities(&self) -> Option<RuntimeCapabilities> {
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::RuntimeCapabilities { reply: tx }).await
            .is_err()
        {
            return None;
        }
        rx.await.ok()
    }

    /// Inserts a [`CodexThreadRecord`] into the in-memory `MemoryCodexThreadStore`.
    pub async fn register_codex_thread(&self, thread: CodexThreadRecord) {
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::RegisterCodexThread { thread, reply: tx }).await
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Queries `CodexLiveReader::codex_open_rollout` backed by `MemoryCodexThreadStore`.
    pub async fn codex_open_rollout(&self, pane_id: &str, cwd: Option<&str>) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::CodexOpenRollout {
                pane_id: pane_id.to_owned(),
                cwd: cwd.map(ToOwned::to_owned),
                reply: tx,
            }).await
            .is_err()
        {
            return None;
        }
        rx.await.ok().flatten()
    }

    /// Exposes [`SeenStore`] for direct inspection or persistence tests.
    #[must_use]
    pub fn seen_store(&self) -> &Arc<SeenStore> {
        &self.seen
    }

    /// Exposes [`PromptMonitor`] for inspection.
    #[must_use]
    pub fn prompt_monitor(&self) -> &Arc<PromptMonitor> {
        &self.prompt_monitor
    }

    /// Registers a hook-based approval request in `ApprovalHub` and wakes prompt watches.
    pub async fn register_approval_hook(
        &self,
        pane_id: &str,
        kind: &str,
        request: ApprovalRequest,
    ) -> anyhow::Result<Option<(String, oneshot::Receiver<Option<ApprovalDecision>>)>> {
        let (tx, rx) = oneshot::channel();
        self.actor_tx
            .send(ActorCmd::RegisterApprovalHook {
                pane_id: pane_id.to_owned(),
                kind: kind.to_owned(),
                request,
                reply: tx,
            }).await
            .map_err(|_| anyhow::anyhow!("session core actor stopped"))?;
        let res = rx
            .await
            .map_err(|_| anyhow::anyhow!("session core actor dropped"))?;
        self.hook_context_changed(pane_id).await;
        Ok(res)
    }

    /// Lists currently held approvals on `pane_id` from `ApprovalHub`.
    pub async fn held_approvals(&self, pane_id: &str) -> Vec<HeldApproval> {
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::HeldApprovals {
                pane_id: pane_id.to_owned(),
                reply: tx,
            }).await
            .is_err()
        {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }

    /// Registers a client with the domain core without sending any WS handshake frames.
    pub fn register_client(
        &self,
        client_id: ClientId,
        meta: ClientMeta,
        sink: Arc<dyn ClientSink>,
    ) {
        let role = if meta.read_only {
            ClientRole::Observe
        } else {
            ClientRole::Interact
        };
        let entry = ClientEntry {
            id: client_id,
            meta,
            role,
            closing: false,
            present: true,
            sink,
            attached_panes: HashSet::new(),
            receipt_resume_ids: HashMap::new(),
            prompt_watches: HashSet::new(),
        };
        let mut guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(client_id, entry);
    }

    /// Syncs a client's `interact` / `observe` role from the outer connection layer.
    /// Switching to `Observe` releases pending leases held by this client.
    pub async fn set_client_role(&self, client_id: ClientId, role: ClientRole) {
        let effective = {
            let mut guard = self
                .bridge
                .clients
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(c) = guard.get_mut(&client_id) else {
                return;
            };
            let next = if c.meta.read_only {
                ClientRole::Observe
            } else {
                role
            };
            c.role = next;
            next
        };
        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::ClientRoleChanged {
                client_id,
                role: effective,
                reply: tx,
            }).await
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Syncs whether `client_id` is currently attached to `pane_id` from the outer connection layer.
    pub async fn set_client_attached(
        &self,
        client_id: ClientId,
        pane_id: &str,
        attached: bool,
        receipt_resume_id: Option<String>,
    ) {
        {
            let mut guard = self
                .bridge
                .clients
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(c) = guard.get_mut(&client_id) else {
                return;
            };
            if attached {
                c.attached_panes.insert(pane_id.to_owned());
                if let Some(rid) = receipt_resume_id {
                    c.receipt_resume_ids.insert(pane_id.to_owned(), rid);
                }
            } else {
                c.attached_panes.remove(pane_id);
            }
        }
        if attached {
            let (tx, rx) = oneshot::channel();
            if self
                .actor_tx
                .send(ActorCmd::ClientAttached {
                    client_id,
                    pane_id: pane_id.to_owned(),
                    reply: tx,
                }).await
                .is_ok()
            {
                let _ = rx.await;
            }
        }
    }

    /// Syncs whether `client_id` is currently present/foreground from the outer connection layer.
    pub fn set_client_present(&self, client_id: ClientId, present: bool) {
        let mut guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(c) = guard.get_mut(&client_id) {
            c.present = present;
        }
    }

    /// Cleans up domain state when a client disconnects (prompt watches, browser tabs, FAP streams,
    /// and pending-input leases).
    pub async fn on_client_disconnected(&self, client_id: ClientId) {
        let unwatched_panes: Vec<String> = {
            let mut guard = self
                .bridge
                .clients
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let removed_watches = if let Some(entry) = guard.get_mut(&client_id) {
                entry.closing = true;
                std::mem::take(&mut entry.prompt_watches)
            } else {
                HashSet::new()
            };
            removed_watches
                .into_iter()
                .filter(|p| {
                    !guard.iter().any(|(&cid, c)| {
                        cid != client_id && !c.closing && c.prompt_watches.contains(p)
                    })
                })
                .collect()
        };

        for pane_id in unwatched_panes {
            self.prompt_monitor.unwatch(&pane_id);
        }
        self.browser_control.leave(client_id);
        self.fap_events.drop_client(client_id);

        let (tx, rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::ClientDisconnected {
                client_id,
                reply: tx,
            }).await
            .is_ok()
        {
            let _ = rx.await;
        }

        let mut guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&client_id);
    }

    /// Dispatches a JSON domain request frame from an already-registered client.
    ///
    /// Handled domain frame types: `submit`, `pending-action`, `input`, `keys`, `secret`,
    /// `insert`, `prompt-watch`, `fap-events`, `browser-control`, `browser-input`,
    /// `notice-seen`, `notice-answer`.
    pub async fn handle_client_request(&self, client_id: ClientId, raw: &str) {
        let (sink, meta, role, closing) = {
            let guard = self
                .bridge
                .clients
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(c) = guard.get(&client_id) else {
                return;
            };
            (Arc::clone(&c.sink), c.meta.clone(), c.role, c.closing)
        };
        if closing {
            return;
        }

        let msg: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => {
                let err = json!({
                    "type": "error",
                    "code": "invalid_json",
                    "message": "request frame must be valid JSON",
                });
                send_json(sink.as_ref(), &err);
                return;
            }
        };

        let Some(frame_type) = msg.get("type").and_then(Value::as_str) else {
            let err = json!({
                "type": "error",
                "code": "missing_type",
                "message": "request frame requires a string `type` field",
            });
            send_json(sink.as_ref(), &err);
            return;
        };

        // Strict read-only / observe enforcement on ALL write domain frames BEFORE any side effects.
        if (meta.read_only || role == ClientRole::Observe) && is_write_domain_frame(frame_type) {
            if matches!(frame_type, "browser-control" | "browser-input") {
                if let Some(reply) = match frame_type {
                    "browser-control" => {
                        self.browser_control
                            .handle_control(client_id, &meta, role, closing, &msg)
                            .await
                    }
                    _ => {
                        self.browser_control
                            .handle_input(client_id, &meta, role, closing, &msg)
                            .await
                    }
                } {
                    send_json(sink.as_ref(), &reply);
                }
            } else {
                let pane_id = msg.get("pane_id").and_then(Value::as_str);
                let err = read_only_domain_error(frame_type, pane_id);
                send_json(sink.as_ref(), &err);
            }
            return;
        }

        match frame_type {
            "prompt-watch" => {
                let (mut client_watches, all_watchers) = {
                    let guard = self
                        .bridge
                        .clients
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let mine = guard
                        .get(&client_id)
                        .map(|c| c.prompt_watches.clone())
                        .unwrap_or_default();
                    let all: HashMap<ClientId, HashSet<String>> = guard
                        .iter()
                        .map(|(&cid, c)| (cid, c.prompt_watches.clone()))
                        .collect();
                    (mine, all)
                };
                handle_prompt_watch_frame(
                    client_id,
                    sink.as_ref(),
                    &mut client_watches,
                    &all_watchers,
                    &self.prompt_monitor,
                    &msg,
                )
                .await;
                {
                    let mut guard = self
                        .bridge
                        .clients
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(c) = guard.get_mut(&client_id) {
                        c.prompt_watches = client_watches;
                    }
                }
            }
            "fap-events" => {
                self.fap_events
                    .handle_frame(client_id, meta.device_id.as_deref(), sink, &msg)
                    .await;
            }
            "browser-control" => {
                if let Some(reply) = self
                    .browser_control
                    .handle_control(client_id, &meta, role, closing, &msg)
                    .await
                {
                    send_json(sink.as_ref(), &reply);
                }
            }
            "browser-input" => {
                if let Some(reply) = self
                    .browser_control
                    .handle_input(client_id, &meta, role, closing, &msg)
                    .await
                {
                    send_json(sink.as_ref(), &reply);
                }
            }
            "notice-seen" => {
                if let Some(finish) = seen_finish_body(&msg) {
                    let _ = self.seen.record(finish, None).await;
                }
            }
            "notice-answer" => {
                if let Some(body) = msg.get("answer") {
                    let req = PromptHttpRequest::post_answer(body.to_string());
                    let (tx, rx) = oneshot::channel();
                    if self
                        .send_actor_cmd_ws(client_id, ActorCmd::PromptHttp { req, reply: tx })
                        .await
                    {
                        let _ = rx.await;
                    }
                }
            }
            "input" => {
                let frame = InputFrame {
                    pane_id: msg
                        .get("pane_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    text: msg
                        .get("data")
                        .or_else(|| msg.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    id: msg.get("id").and_then(Value::as_i64),
                    stop: msg.get("stop").and_then(Value::as_bool).unwrap_or(false),
                    automatic: msg
                        .get("automatic")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                let (tx, rx) = oneshot::channel();
                if self
                    .send_actor_cmd_ws(
                        client_id,
                        ActorCmd::InputWs {
                            client_id,
                            frame,
                            reply: tx,
                        },
                    )
                    .await
                {
                    let _ = rx.await;
                }
            }
            "keys" => {
                let frame = KeysFrame {
                    pane_id: msg
                        .get("pane_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    keys: msg
                        .get("keys")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                                .collect()
                        })
                        .unwrap_or_default(),
                };
                let (tx, rx) = oneshot::channel();
                if self
                    .send_actor_cmd_ws(
                        client_id,
                        ActorCmd::KeysWs {
                            client_id,
                            frame,
                            reply: tx,
                        },
                    )
                    .await
                {
                    let _ = rx.await;
                }
            }
            "secret" => {
                let frame = SecretFrame {
                    id: msg.get("id").and_then(Value::as_i64),
                    pane_id: msg
                        .get("pane_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    prompt: msg
                        .get("prompt")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    secret: msg
                        .get("secret")
                        .or_else(|| msg.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                };
                let (tx, rx) = oneshot::channel();
                if self
                    .send_actor_cmd_ws(
                        client_id,
                        ActorCmd::SecretWs {
                            client_id,
                            frame,
                            reply: tx,
                        },
                    )
                    .await
                {
                    let _ = rx.await;
                }
            }
            "insert" => {
                let frame = InsertFrame {
                    id: msg.get("id").and_then(Value::as_i64),
                    pane_id: msg
                        .get("pane_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    text: msg
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                };
                let (tx, rx) = oneshot::channel();
                if self
                    .send_actor_cmd_ws(
                        client_id,
                        ActorCmd::InsertWs {
                            client_id,
                            frame,
                            reply: tx,
                        },
                    )
                    .await
                {
                    let _ = rx.await;
                }
            }
            "submit" => {
                let text = msg
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let payload = msg
                    .get("payload")
                    .and_then(Value::as_str)
                    .map_or_else(|| text.clone(), ToOwned::to_owned);
                let frame = SubmitFrame {
                    id: msg.get("id").and_then(Value::as_i64).unwrap_or(1),
                    pane_id: msg
                        .get("pane_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    text,
                    payload,
                    delivery: msg
                        .get("delivery")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    typed: msg.get("typed").and_then(Value::as_bool),
                    clear_draft: msg
                        .get("clear_draft")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    send_anyway: msg.get("send_anyway").and_then(Value::as_bool),
                    resend_id: msg
                        .get("resend_id")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    resend_generation: msg.get("resend_generation").and_then(Value::as_i64),
                    agent_only: msg.get("agent_only").and_then(Value::as_bool),
                    command_key: msg
                        .get("command_key")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                };
                let (tx, rx) = oneshot::channel();
                if self
                    .send_actor_cmd_ws(
                        client_id,
                        ActorCmd::SubmitWs {
                            client_id,
                            frame,
                            reply: tx,
                        },
                    )
                    .await
                {
                    let _ = rx.await;
                }
            }
            "pending-action" => {
                let frame = PendingActionFrame {
                    id: msg.get("id").and_then(Value::as_i64).unwrap_or(1),
                    pane_id: msg
                        .get("pane_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    pending_id: msg
                        .get("pending_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    action: msg
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    resend_generation: msg.get("resend_generation").and_then(Value::as_i64),
                    withdrawal_only: msg.get("withdrawal_only").and_then(Value::as_bool),
                    launch_ended: msg.get("launch_ended").and_then(Value::as_bool),
                };
                let (tx, rx) = oneshot::channel();
                if self
                    .send_actor_cmd_ws(
                        client_id,
                        ActorCmd::PendingActionWs {
                            client_id,
                            frame,
                            reply: tx,
                        },
                    )
                    .await
                {
                    let _ = rx.await;
                }
            }
            other => {
                let err = json!({
                    "type": "error",
                    "code": "unknown_frame_type",
                    "message": format!("unsupported domain frame type `{other}`"),
                });
                send_json(sink.as_ref(), &err);
            }
        }
    }

    /// Queues a create request's first message for `pane_id`'s launched agent via `PendingController::queue_first_message` (M36).
    /// Never writes blindly to a shell; waits until the launched agent is verified in foreground & ready.
    pub async fn queue_first_message(
        &self,
        pane_id: String,
        raw: String,
        kind: String,
        requester: Option<String>,
        launched_pid: Option<i64>,
    ) -> Result<PendingMessage, PendingQueueError> {
        let (tx, rx) = oneshot::channel();
        match tokio::time::timeout(
            self.config.actor_send_timeout,
            self.actor_tx.send(ActorCmd::QueueFirstMessage {
                pane_id,
                raw,
                kind,
                requester,
                launched_pid,
                reply: tx,
            }),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(PendingQueueError::Herdr(ovis_herdr_client::HerdrError::new(
                    "actor_stopped",
                    "session core actor stopped",
                )));
            }
            Err(_) => {
                return Err(PendingQueueError::Herdr(ovis_herdr_client::HerdrError::new(
                    "overloaded",
                    "session core command queue is overloaded",
                )));
            }
        }
        rx.await.unwrap_or_else(|_| {
            Err(PendingQueueError::Herdr(ovis_herdr_client::HerdrError::new(
                "actor_dropped",
                "session core actor dropped",
            )))
        })
    }

    /// Bounded-timeout enqueue helper for external HTTP entries returning `503 overloaded` on saturation (S25).
    async fn send_actor_cmd_http(&self, cmd: ActorCmd) -> Result<(), HttpReply> {
        match tokio::time::timeout(self.config.actor_send_timeout, self.actor_tx.send(cmd)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(HttpReply::api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "actor_stopped",
                "session core stopped",
            )),
            Err(_) => Err(HttpReply::api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "overloaded",
                "session core command queue is overloaded",
            )),
        }
    }

    /// Bounded-timeout enqueue helper for external WS entries emitting `error { code: "overloaded" }` (S25).
    async fn send_actor_cmd_ws(&self, client_id: ClientId, cmd: ActorCmd) -> bool {
        match tokio::time::timeout(self.config.actor_send_timeout, self.actor_tx.send(cmd)).await {
            Ok(Ok(())) => true,
            Ok(Err(_)) => false,
            Err(_) => {
                self.bridge.emit_json(
                    client_id,
                    &json!({
                        "type": "error",
                        "code": "overloaded",
                        "message": "session core command queue is overloaded"
                    }),
                );
                false
            }
        }
    }

    /// Returns the per-pane async write lock (`pane_locks`).
    #[must_use]
    pub fn pane_lock(&self, pane_id: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.pane_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(pane_id.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    /// Drops an idle per-pane lock entry (`Arc::strong_count == 1`) and circuit-breaker state (S20).
    pub fn prune_pane_lock(&self, pane_id: &str) {
        {
            let mut guard = self.pane_locks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(lock) = guard.get(pane_id)
                && Arc::strong_count(lock) == 1
            {
                guard.remove(pane_id);
            }
        }
        self.bridge.forget_pane_circuit(pane_id);
    }

    /// Drops idle per-pane lock entries whose pane IDs are not in `live_panes` (S20).
    pub fn retain_pane_locks(&self, live_panes: &HashSet<String>) {
        let mut guard = self.pane_locks.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|pid, lock| live_panes.contains(pid) || Arc::strong_count(lock) > 1);
    }

    /// Returns the current number of tracked per-pane lock entries (for diagnostics/tests).
    #[must_use]
    pub fn pane_lock_count(&self) -> usize {
        self.pane_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    async fn acquire_pane_lock(&self, pane_id: &str) -> Result<OwnedMutexGuard<()>, HttpReply> {
        let lock = self.pane_lock(pane_id);
        match tokio::time::timeout(self.config.pane_lock_timeout, lock.lock_owned()).await {
            Ok(guard) => Ok(guard),
            Err(_) => Err(HttpReply::api_error(
                StatusCode::REQUEST_TIMEOUT,
                "pane_busy_timeout",
                format!("timed out waiting for write lock on pane `{pane_id}`"),
            )),
        }
    }

    /// Dispatches an HTTP API request across all `/api/pane/*` and `/api/seen` routes.
    pub async fn handle_http(&self, req: &HttpRequest) -> HttpReply {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/seen") | ("POST", "/api/seen") => {
                handle_seen_route(req, &self.seen).await
            }
            ("GET", "/api/pane/prompt") => {
                let Some(pane_id) = req
                    .query_param("pane_id")
                    .filter(|s| !js_trim(s).is_empty())
                else {
                    return HttpReply::api_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_pane_id",
                        "pane_id query parameter is required",
                    );
                };
                let plan_query = req.query_param("plan").map(ToOwned::to_owned);
                let prompt_req = PromptHttpRequest::get_prompt(pane_id, plan_query);
                let (tx, rx) = oneshot::channel();
                if let Err(err_reply) = self
                    .send_actor_cmd_http(ActorCmd::PromptHttp {
                        req: prompt_req,
                        reply: tx,
                    })
                    .await
                {
                    return err_reply;
                }
                rx.await.unwrap_or_else(|_| {
                    HttpReply::api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "actor_dropped",
                        "session core dropped",
                    )
                })
            }
            ("POST", "/api/pane/prompt/answer") => {
                if let Some(reply) = check_write_allowed(req.read_only) {
                    return reply;
                }
                let body_str = match std::str::from_utf8(&req.body) {
                    Ok(s) => s.to_owned(),
                    Err(_) => {
                        return HttpReply::api_error(
                            StatusCode::BAD_REQUEST,
                            "invalid_utf8",
                            "Request body must be valid UTF-8",
                        );
                    }
                };
                let pane_id = serde_json::from_str::<Value>(&body_str).ok().and_then(|v| {
                    v.get("pane_id")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                });
                let _guard = match pane_id.as_deref() {
                    Some(pid) => match self.acquire_pane_lock(pid).await {
                        Ok(g) => Some(g),
                        Err(timeout_reply) => return timeout_reply,
                    },
                    None => None,
                };
                let prompt_req = PromptHttpRequest::post_answer(body_str);
                let (tx, rx) = oneshot::channel();
                if let Err(err_reply) = self
                    .send_actor_cmd_http(ActorCmd::PromptHttp {
                        req: prompt_req,
                        reply: tx,
                    })
                    .await
                {
                    return err_reply;
                }
                let reply = rx.await.unwrap_or_else(|_| {
                    HttpReply::api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "actor_dropped",
                        "session core dropped",
                    )
                });
                drop(_guard);
                if reply.status.is_success()
                    && let Some(pid) = pane_id.as_deref()
                {
                    self.hook_context_changed(pid).await;
                }
                reply
            }
            ("POST", "/api/pane/input") => {
                if let Some(reply) = check_write_allowed(req.read_only) {
                    return reply;
                }
                let val: Value = match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(_) => {
                        return HttpReply::api_error(
                            StatusCode::BAD_REQUEST,
                            "invalid_json",
                            "The body is not JSON",
                        );
                    }
                };
                let Some(pane_id) = val
                    .get("pane_id")
                    .and_then(Value::as_str)
                    .filter(|s| !js_trim(s).is_empty())
                else {
                    return HttpReply::api_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_pane_id",
                        "pane_id must be a nonempty string",
                    );
                };
                let Some(text) = val.get("text").and_then(Value::as_str) else {
                    return HttpReply::api_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_text",
                        "text must be a string",
                    );
                };
                let _guard = match self.acquire_pane_lock(pane_id).await {
                    Ok(g) => g,
                    Err(timeout_reply) => return timeout_reply,
                };
                // S21: run herdr RPCs asynchronously under the per-pane lock so a slow pane
                // never blocks the single-threaded actor or other panes.
                let snap_terms = self.bridge.fetch_snapshot_with_terminals_async().await.ok();
                let pane = snap_terms
                    .as_ref()
                    .and_then(|(s, _)| s.panes.iter().find(|p| p.pane_id == pane_id));
                let agent = pane.and_then(|p| p.agent.as_deref());
                let term_cmd = snap_terms
                    .as_ref()
                    .and_then(|(_, terms)| terms.iter().find(|t| t.address == pane_id))
                    .and_then(|t| {
                        t.foreground
                            .as_ref()
                            .and_then(|f| f.argv.as_ref())
                            .or(t.argv.as_ref())
                            .map(|argv| argv.join(" "))
                            .or_else(|| t.foreground.as_ref().map(|f| f.name.clone()))
                    });
                let command = term_cmd
                    .as_deref()
                    .or_else(|| pane.and_then(|p| p.agent_kind.as_deref()));
                if let Ok(screen) = self.bridge.read_pane_text_async(pane_id, "text", None).await
                    && let Some(conflict) = detect_claude_rewind_conflict(agent, &screen)
                {
                    return conflict;
                }
                let normalized = normalize_pane_input_text(text, command, agent);
                let (note_tx, note_rx) = oneshot::channel();
                if let Err(err_reply) = self
                    .send_actor_cmd_http(ActorCmd::NotePersonTyped {
                        pane_id: pane_id.to_owned(),
                        reply: note_tx,
                    })
                    .await
                {
                    return err_reply;
                }
                let _ = note_rx.await;
                let reply = match self.bridge.send_text_async(pane_id, &normalized).await {
                    Ok(()) => {
                        HttpReply::json(StatusCode::OK, &json!({ "ok": true, "pane_id": pane_id }))
                    }
                    Err(e) => {
                        HttpReply::api_error(status_from_herdr_code(&e.code), &e.code, e.message)
                    }
                };
                if reply.status.is_success() && self.config.typed_settle_ms > 0 {
                    self.bridge
                        .clock
                        .sleep_ms(self.config.typed_settle_ms)
                        .await;
                }
                reply
            }
            ("POST", "/api/pane/keys") => {
                if let Some(reply) = check_write_allowed(req.read_only) {
                    return reply;
                }
                let val: Value = match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(_) => {
                        return HttpReply::api_error(
                            StatusCode::BAD_REQUEST,
                            "invalid_json",
                            "The body is not JSON",
                        );
                    }
                };
                let Some(pane_id) = val
                    .get("pane_id")
                    .and_then(Value::as_str)
                    .filter(|s| !js_trim(s).is_empty())
                else {
                    return HttpReply::api_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_pane_id",
                        "pane_id must be a nonempty string",
                    );
                };
                let keys: Vec<String> = match val.get("keys").and_then(Value::as_array) {
                    Some(arr) if !arr.is_empty() => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect(),
                    _ => {
                        return HttpReply::api_error(
                            StatusCode::BAD_REQUEST,
                            "invalid_keys",
                            "keys must be a nonempty string array",
                        );
                    }
                };
                let _guard = match self.acquire_pane_lock(pane_id).await {
                    Ok(g) => g,
                    Err(timeout_reply) => return timeout_reply,
                };
                // S21: run herdr RPCs asynchronously under the per-pane lock so a slow pane
                // never blocks the single-threaded actor or other panes.
                // `server/pane-routes.ts:459-460`: `POST /api/pane/keys` intentionally does NOT
                // block on an already-open Claude rewind dialog so the user can send `Escape` or
                // navigation keys to dismiss it. Only double-Escape that *opens* rewind is flagged.
                let snap_terms = self.bridge.fetch_snapshot_with_terminals_async().await.ok();
                let agent = snap_terms
                    .as_ref()
                    .and_then(|(s, _)| s.panes.iter().find(|p| p.pane_id == pane_id))
                    .and_then(|p| p.agent.as_deref());
                let reply = match self.bridge.send_keys_async(pane_id, &keys).await {
                    Ok(()) => {
                        let need_rewind_screen = agent == Some("claude")
                            && keys
                                .iter()
                                .filter(|k| k.eq_ignore_ascii_case("escape") || k.eq_ignore_ascii_case("esc"))
                                .count()
                                >= 2;
                        let screen = if need_rewind_screen {
                            self.bridge
                                .read_pane_text_async(pane_id, "text", None)
                                .await
                                .ok()
                        } else {
                            None
                        };
                        let rewind_opened =
                            detect_claude_rewind_after_keys(agent, &keys, || screen.clone());
                        if rewind_opened {
                            HttpReply::api_error(
                                StatusCode::CONFLICT,
                                "rewind_dialog_open",
                                "Claude Code rewind dialog opened on this pane",
                            )
                        } else {
                            HttpReply::json(
                                StatusCode::OK,
                                &json!({ "ok": true, "pane_id": pane_id }),
                            )
                        }
                    }
                    Err(e) => {
                        HttpReply::api_error(status_from_herdr_code(&e.code), &e.code, e.message)
                    }
                };
                if reply.status.is_success() && self.config.key_settle_ms > 0 {
                    self.bridge.clock.sleep_ms(self.config.key_settle_ms).await;
                }
                reply
            }
            ("GET", "/api/pane/model") | ("POST", "/api/pane/model") => {
                let outcome =
                    handle_pane_model_route(req, self.acp.as_deref(), self.conv.as_deref()).await;
                // Pure async `.await` — NEVER `rt.block_on` inside an async Tokio handler!
                if let Some((pane_id, model)) = outcome.confirm_claude {
                    let (tx, rx) = oneshot::channel();
                    if let Err(err_reply) = self
                        .send_actor_cmd_http(ActorCmd::ConfirmClaudeModelSwitch {
                            pane_id,
                            model,
                            reply: tx,
                        })
                        .await
                    {
                        return err_reply;
                    }
                    match rx.await {
                        Ok(Ok(())) => outcome.reply,
                        Ok(Err(msg)) => {
                            HttpReply::api_error(StatusCode::CONFLICT, "model_confirm_failed", msg)
                        }
                        Err(_) => HttpReply::api_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "actor_dropped",
                            "session core dropped",
                        ),
                    }
                } else {
                    outcome.reply
                }
            }
            ("POST", "/api/pane/turn/cancel") => {
                handle_pane_turn_route("cancel", &req.body, req.read_only, self.acp.as_deref())
                    .await
            }
            ("POST", "/api/pane/turn/release") => {
                handle_pane_turn_route("release", &req.body, req.read_only, self.acp.as_deref())
                    .await
            }
            ("POST", "/api/pane/turn/cancel-children") => {
                handle_pane_turn_route(
                    "cancel-children",
                    &req.body,
                    req.read_only,
                    self.acp.as_deref(),
                )
                .await
            }
            _ => HttpReply::api_error(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("unknown route {} {}", req.method, req.path),
            ),
        }
    }

    /// Convenience helper to record a [`SeenFinish`] directly (e.g., from server-side hooks).
    pub async fn record_seen(
        &self,
        finish: SeenFinish,
    ) -> Result<SeenFinish, crate::seen::SeenError> {
        self.seen.record(finish, None).await
    }

    /// Resumes persisted `launches.json` in `ApprovalHub`; returns `(hub_address, is_listening)`.
    pub async fn hub_resume(&self) -> Option<(String, bool)> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.actor_tx
            .send(ActorCmd::HubResume { reply: reply_tx }).await
            .ok()?;
        reply_rx.await.ok()
    }

    /// Prepares the private approvals directory and marks `ApprovalHub` listening; returns `hub.sock` path.
    pub async fn hub_ensure_listening(&self) -> anyhow::Result<String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.actor_tx
            .send(ActorCmd::HubEnsureListening { reply: reply_tx }).await
            .map_err(|_| anyhow::anyhow!("session core actor stopped"))?;
        reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("session core actor dropped"))?
    }

    /// Accepts a new `hub.sock` connection in `ApprovalHub`.
    pub async fn hub_accept_connection(&self) -> Option<SocketId> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.actor_tx
            .send(ActorCmd::HubAcceptConnection { reply: reply_tx }).await
            .ok()?;
        reply_rx.await.ok().flatten()
    }

    /// Feeds incoming `hub.sock` bytes into `ApprovalHub`.
    pub async fn hub_on_socket_data(&self, socket_id: SocketId, chunk: Vec<u8>) -> Vec<SocketAction> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::HubSocketData {
                socket_id,
                chunk,
                reply: reply_tx,
            }).await
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    /// Signals `INITIAL_TIMEOUT_MS` on an unauthenticated `hub.sock` connection.
    pub async fn hub_on_socket_initial_timeout(&self, socket_id: SocketId) -> Vec<SocketAction> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::HubSocketInitialTimeout {
                socket_id,
                reply: reply_tx,
            }).await
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    /// Signals EOF/close on a `hub.sock` connection.
    pub async fn hub_on_socket_close(&self, socket_id: SocketId) -> Vec<SocketAction> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::HubSocketClose {
                socket_id,
                reply: reply_tx,
            }).await
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    /// Signals timeout on a held approval request.
    pub async fn hub_on_pending_timeout(&self, pane_id: String, id: String) -> Vec<SocketAction> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::HubPendingTimeout {
                pane_id,
                id,
                reply: reply_tx,
            }).await
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    /// Injects hook arguments for an agent launch pointing to `approvals_dir/hub.sock`.
    pub async fn hub_prepare_launch_args(
        &self,
        kind: String,
        pane_id: String,
        args: Option<Vec<String>>,
        version: Option<String>,
        cwd: Option<std::path::PathBuf>,
    ) -> Option<Vec<String>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.actor_tx
            .send(ActorCmd::HubPrepareLaunchArgs {
                kind,
                pane_id,
                args,
                version,
                cwd,
                reply: reply_tx,
            }).await
            .ok()?;
        reply_rx.await.ok().flatten()
    }

    /// Forgets a pane in `ApprovalHub`, returning any socket actions.
    pub async fn hub_forget(&self, pane_id: String) -> Vec<SocketAction> {
        self.prune_pane_lock(&pane_id);
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::HubForget {
                pane_id,
                reply: reply_tx,
            }).await
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    /// Prepares a per-pane Codex app-server launcher script; returns `(launcher_path, connect_ms)`.
    pub async fn codex_launch(
        &self,
        pane_id: String,
        args: Option<Vec<String>>,
        version: Option<String>,
    ) -> Option<(std::path::PathBuf, u64)> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.actor_tx
            .send(ActorCmd::CodexLaunch {
                pane_id,
                args,
                version,
                reply: reply_tx,
            }).await
            .ok()?;
        reply_rx.await.ok().flatten()
    }

    /// Polls `CodexServers::poll_socket`; returns the bound `codex.sock` path once attached.
    pub async fn codex_poll_socket(&self, pane_id: String) -> Option<String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.actor_tx
            .send(ActorCmd::CodexPollSocket {
                pane_id,
                reply: reply_tx,
            }).await
            .ok()?;
        reply_rx.await.ok().flatten()
    }

    /// Signals connect timeout on a Codex app-server launch.
    pub async fn codex_on_connect_timeout(&self, pane_id: String) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::CodexConnectTimeout {
                pane_id,
                reply: reply_tx,
            }).await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    /// Drains queued outbound JSON-RPC frames for a Codex app-server pane.
    pub async fn codex_take_outbound(&self, pane_id: String) -> Vec<Value> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::CodexTakeOutbound {
                pane_id,
                reply: reply_tx,
            }).await
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    /// Feeds an inbound NDJSON line from `codex.sock` into `CodexConnection::receive` and returns outbound replies.
    pub async fn codex_receive(&self, pane_id: String, payload: String) -> Vec<Value> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::CodexReceive {
                pane_id,
                payload,
                reply: reply_tx,
            }).await
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.await.unwrap_or_default()
    }

    /// Closes a pane's `CodexConnection`.
    pub async fn codex_close(&self, pane_id: String) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::CodexClose {
                pane_id,
                reply: reply_tx,
            }).await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    /// Forgets a pane in `CodexServers`.
    pub async fn codex_forget(&self, pane_id: String) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .actor_tx
            .send(ActorCmd::CodexForget {
                pane_id,
                reply: reply_tx,
            }).await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}
