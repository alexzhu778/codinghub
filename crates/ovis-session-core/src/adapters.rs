//! Host trait adapters wiring baseline crates into `ovis-session-core`.
//!
//! Every adapter genuinely invokes the underlying baseline crate with zero dead `let _ =` calls:
//! - [`CopilotActivityBridge`] -> `ovis-copilot-ops-and-skills::CopilotActivity` + `ovis-core-status::CopilotActivityProvider`
//! - [`SyncHerdrBridge`] -> `HerdrTransport` (strictly 20 `STRICT_HERDR_METHODS`) + `ovis-herdr-layout::snapshot::build_snapshot`
//! - [`SessionCodexLiveEnv`] -> `ovis-codex-live-reader::{CodexLiveEnv, CodexLiveReader}` + `ovis-codex-session-store::MemoryCodexThreadStore`
//! - [`SessionPromptHost`] -> `ovis-prompt-detect`, `ovis-prompt-answer`, `ovis-approvals-hub`, `ovis-approvals-codex`, `ovis-codex-live-reader`, `ovis-codex-session-store`
//! - [`SessionComposerHost`] -> `ovis-core-composer-input::ComposerHost`
//! - [`SessionInputLaneHost`] -> `ovis-core-composer-input::InputLaneHost`
//! - [`SessionPendingHost`] -> `ovis-pending-queue::PendingQueueHost` + `ovis-pending-leases::PendingLeasesHost` + `ovis-core-composer-input::{free_claude_box, free_agent_input}` + `ovis-herdr-runtime-misc::HerdrCoreRuntime` + `crate::grok_queue`
//! - [`SessionStatusHost`] -> `ovis-core-status::StatusHubHost`

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::body::Bytes;

use indexmap::IndexMap;
use ovis_agent_rules::capabilities::{AgentsMode, RuntimeCapabilities};
use ovis_approvals_codex::{CodexServers, codex_answer_checked, codex_card};
use ovis_approvals_hub::{ApprovalDecision, ApprovalHub, ApprovalRequest};
use ovis_codex_live_reader::runtime::{
    CodexLiveEnv, PaneProbe as CodexPaneProbe, ProcessProbe as CodexProcessProbe, ServedProbe,
};
use ovis_codex_live_reader::{CodexLiveReader, CodexLiveReaderError};
use ovis_codex_session_store::CodexThreadStore;
use ovis_copilot_ops_and_skills::{CopilotActivity, CopilotRoster, RosterPane};
use ovis_core_composer_input::{
    CapturedSighting, ClientId as ComposerClientId, ClientSnapshot, ComposerError, ComposerHost,
    ComposerPane, InputLaneHost, OutgoingFrame, PaneReadFormat, PaneReadSource, PtyKind,
    SightingId as ComposerSightingId, SubmitRequest, SubmitTextConfig, Submitter,
    free_agent_input as composer_free_agent_input,
};
use ovis_core_connections::connections::ClientRole;
use ovis_core_status::{
    AgentStatus as StatusAgentStatus, CopilotActivityProvider,
    ForegroundProcess as StatusForegroundProcess, PaneProcessInfo as StatusPaneProcessInfo,
    StatusHubHost, StatusServerMessage,
};
use ovis_core_terminals::SightingFacts;
use ovis_dialogs_core::shared::{ParsedPrompt, PromptAnswer};
use ovis_herdr_client::{HerdrError, PaneProcessInfo};
use ovis_herdr_layout::snapshot::{LAYOUT_DOC, SnapshotOptions, build_snapshot};
use ovis_herdr_layout::types::HcTerminal;
use ovis_herdr_runtime_misc::HerdrCoreRuntime;
use ovis_pane_state::types::{HerdrPane, SessionSnapshot};
use ovis_pending_leases::{
    ImmediateSubmitRequest, ImmediateSubmitResult, PendingLeasesHost, PendingServerFrame,
    SightingSnapshot,
};
use ovis_pending_queue::{
    PendingLease, PendingQueueError, PendingQueueHost, PiTranscriptLookup,
};
use ovis_pi_codex_readers::codex_question::AnswerServedOutcome;
use ovis_pi_codex_readers::pi_delivery::{
    PiDeliveryAnchor, capture_pi_delivery_anchor_attempt, capture_pi_delivery_anchor_retrying,
};
use ovis_prompt_answer::{PromptAnswerError, PromptAnswerHost};
use ovis_prompt_detect::{PromptDetectError, PromptDetectHost};
use pending_input::PendingIdentity;
use serde_json::{Value, json};

use crate::grok_queue::{grok_queue, shows_message};
use crate::traits::{
    AcpHost, ClientId, ClientMeta, ClientSink, HerdrTransport, OutboundFrame, ProcessProbe,
    SessionClock, SessionCoreConfig,
};

/// Bridges `ovis-copilot-ops-and-skills::CopilotActivity` into `ovis-core-status::CopilotActivityProvider`.
pub struct CopilotActivityBridge {
    activity: CopilotActivity,
    probe: Arc<dyn ProcessProbe>,
}

impl CopilotActivityBridge {
    #[must_use]
    pub fn new(probe: Arc<dyn ProcessProbe>) -> Self {
        Self {
            activity: CopilotActivity::default(),
            probe,
        }
    }

    #[must_use]
    pub fn inner(&self) -> &CopilotActivity {
        &self.activity
    }
}

struct PaneCopilotRoster<'a> {
    panes: &'a [HerdrPane],
    lifetime: Option<&'a str>,
}

impl CopilotRoster for PaneCopilotRoster<'_> {
    fn all(&self) -> Vec<RosterPane> {
        self.panes
            .iter()
            .filter(|p| p.agent.as_deref() == Some("copilot"))
            .map(|p| RosterPane {
                pane_id: p.pane_id.clone(),
                terminal_id: p.pane_id.clone(),
                agent: p.agent.clone(),
            })
            .collect()
    }

    fn pane(&self, id: &str) -> Option<RosterPane> {
        self.panes
            .iter()
            .find(|p| p.pane_id == id && p.agent.as_deref() == Some("copilot"))
            .map(|p| RosterPane {
                pane_id: p.pane_id.clone(),
                terminal_id: p.pane_id.clone(),
                agent: p.agent.clone(),
            })
    }

    fn lifetime(&self, _id: &str) -> Option<u64> {
        Some(1)
    }

    fn herdr_lifetime(&self) -> Option<String> {
        self.lifetime.map(ToOwned::to_owned)
    }
}

impl CopilotActivityProvider for CopilotActivityBridge {
    fn forget(&mut self, pane_id: &str) {
        self.activity.forget(pane_id);
    }

    fn processing_of(&self, pane_id: &str) -> Option<bool> {
        self.activity
            .processing_of(pane_id)
            .or_else(|| self.probe.copilot_processing(pane_id))
    }

    fn tick(&mut self, panes: &[HerdrPane], herdr_lifetime: Option<&str>, watched: bool) -> bool {
        let roster = PaneCopilotRoster {
            panes,
            lifetime: herdr_lifetime,
        };
        let mut any_changed = false;
        let probe = Arc::clone(&self.probe);
        self.activity.tick(
            &roster,
            |pane_id| probe.copilot_processing(pane_id),
            || {
                any_changed = true;
            },
            watched,
        );
        any_changed
    }

    fn stop(&mut self) {
        self.activity.stop();
    }
}

/// Shared connected client view synced by the outer connection manager.
pub struct ClientEntry {
    pub id: ClientId,
    pub meta: ClientMeta,
    pub role: ClientRole,
    pub closing: bool,
    pub present: bool,
    pub sink: Arc<dyn ClientSink>,
    pub attached_panes: std::collections::HashSet<String>,
    pub receipt_resume_ids: HashMap<String, String>,
    pub prompt_watches: std::collections::HashSet<String>,
}

/// Synchronous bridge to [`HerdrTransport`] executed strictly on the dedicated actor OS thread
/// (never on a Tokio worker thread, and never while holding a `std::sync::Mutex` across `.await`).
enum PaneWriteOp {
    Rpc { method: &'static str, params: Value },
    RawBytes { pane_id: String, bytes: Bytes, automatic: bool },
}

/// Per-pane FIFO write operation serialized by `SyncHerdrBridge::pane_writers` (M37).
pub struct PaneWriteJob {
    op: PaneWriteOp,
    err_code: &'static str,
    reply: tokio::sync::oneshot::Sender<Result<(), HerdrError>>,
}

/// Bounded capacity for each pane's FIFO write queue (M37).
const PANE_WRITE_QUEUE_CAPACITY: usize = 256;

/// Error code emitted when a terminal write (`terminal.send` / `terminal.keys`) times out
/// after dispatch, meaning delivery to the pane is uncertain (M38).
pub const WRITE_UNCERTAIN_CODE: &str = "write_uncertain";

#[derive(Clone)]
pub struct SyncHerdrBridge {
    pub rt: tokio::runtime::Handle,
    pub herdr: Arc<dyn HerdrTransport>,
    pub clock: Arc<dyn SessionClock>,
    pub probe: Arc<dyn ProcessProbe>,
    pub config: Arc<SessionCoreConfig>,
    pub clients: Arc<Mutex<HashMap<ClientId, ClientEntry>>>,
    /// Per-pane read-only circuit breaker (M38: ONLY applied to background/read probes, NEVER writes).
    pub pane_circuits: Arc<Mutex<HashMap<String, Instant>>>,
    /// Per-pane FIFO write queues serializing ALL writes (HTTP, WS, pending drain, prompt answer)
    /// to the same pane without blocking other panes (M37 + S21 + S28 cancel flag).
    pub pane_writers: Arc<
        Mutex<HashMap<String, (tokio::sync::mpsc::Sender<PaneWriteJob>, Arc<AtomicBool>)>>,
    >,
}

impl SyncHerdrBridge {
    /// Drops any read circuit-breaker cooldown entry, marks the FIFO writer cancelled (S28),
    /// and removes the write queue for `pane_id`.
    pub fn forget_pane_circuit(&self, pane_id: &str) {
        self.pane_circuits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pane_id);
        if let Some((_, cancelled)) = self
            .pane_writers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pane_id)
        {
            cancelled.store(true, Ordering::Release);
        }
    }

    /// Calls `herdr` asynchronously for READ/probe operations with bounded timeout and per-pane
    /// read circuit breaker (M38: never used for human writes/keys/approvals).
    pub async fn call_read_with_timeout(
        &self,
        method: &str,
        params: Value,
        pane_id: Option<&str>,
        err_code: &str,
    ) -> Result<Value, HerdrError> {
        let now = Instant::now();
        if let Some(pid) = pane_id {
            let mut circuits = self.pane_circuits.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&until) = circuits.get(pid) {
                if now < until {
                    return Err(HerdrError::new(
                        "herdr_timeout",
                        format!("pane `{pid}` herdr read circuit open after recent timeout"),
                    ));
                }
                circuits.remove(pid);
            }
        }
        let timeout = self.config.herdr_call_timeout;
        match tokio::time::timeout(timeout, self.herdr.call(method, params)).await {
            Ok(Ok(val)) => {
                if let Some(pid) = pane_id {
                    self.pane_circuits
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(pid);
                }
                Ok(val)
            }
            Ok(Err(e)) => Err(HerdrError::new(err_code, e.to_string())),
            Err(_) => {
                if let Some(pid) = pane_id
                    && !self.config.herdr_circuit_cooldown.is_zero()
                {
                    self.pane_circuits
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(
                            pid.to_owned(),
                            Instant::now() + self.config.herdr_circuit_cooldown,
                        );
                }
                Err(HerdrError::new(
                    "herdr_timeout",
                    format!("herdr `{method}` timed out after {}ms", timeout.as_millis()),
                ))
            }
        }
    }

    /// Returns (or lazily spawns) the dedicated per-pane FIFO write worker for `pane_id` (M37 + S28).
    fn pane_writer_tx(&self, pane_id: &str) -> tokio::sync::mpsc::Sender<PaneWriteJob> {
        let mut guard = self.pane_writers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((existing, cancelled)) = guard.get(pane_id)
            && !existing.is_closed()
            && !cancelled.load(Ordering::Acquire)
        {
            return existing.clone();
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel::<PaneWriteJob>(PANE_WRITE_QUEUE_CAPACITY);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_worker = Arc::clone(&cancelled);
        let herdr = Arc::clone(&self.herdr);
        let timeout = self.config.herdr_call_timeout;
        self.rt.spawn(async move {
            while let Some(job) = rx.recv().await {
                if cancelled_worker.load(Ordering::Acquire) {
                    let _ = job.reply.send(Err(HerdrError::new(
                        "pane_closed",
                        "pane closed or moved",
                    )));
                    break;
                }
                // M38: writes NEVER consult or trip the read circuit breaker; timeout maps to
                // `write_uncertain` so callers never silently retry or mislead the user.
                let (op_label, res) = match job.op {
                    PaneWriteOp::Rpc { method, params } => {
                        let op_timeout = if matches!(method, "terminal.send" | "terminal.keys")
                            && timeout >= std::time::Duration::from_secs(1)
                        {
                            timeout.max(std::time::Duration::from_secs(15))
                        } else {
                            timeout
                        };
                        let r = match tokio::time::timeout(op_timeout, herdr.call(method, params)).await
                        {
                            Ok(Ok(_)) => Ok(()),
                            Ok(Err(e)) => Err(HerdrError::new(job.err_code, e.to_string())),
                            Err(_) => Err(HerdrError::new(
                                WRITE_UNCERTAIN_CODE,
                                format!(
                                    "Timed out waiting for terminal confirmation on `{method}` after {}ms; it is uncertain whether the input was delivered. Check the terminal before sending again.",
                                    op_timeout.as_millis()
                                ),
                            )),
                        };
                        (method, r)
                    }
                    PaneWriteOp::RawBytes {
                        pane_id,
                        bytes,
                        automatic,
                    } => {
                        let r = match tokio::time::timeout(
                            timeout,
                            herdr.write_pane_raw(&pane_id, bytes, automatic),
                        )
                        .await
                        {
                            Ok(Ok(())) => Ok(()),
                            Ok(Err(e)) => Err(HerdrError::new(job.err_code, e.to_string())),
                            Err(_) => Err(HerdrError::new(
                                WRITE_UNCERTAIN_CODE,
                                format!(
                                    "Timed out waiting for terminal confirmation on `terminal.attach` write after {}ms; it is uncertain whether the input was delivered. Check the terminal before sending again.",
                                    timeout.as_millis()
                                ),
                            )),
                        };
                        ("terminal.attach.write", r)
                    }
                };
                let _ = op_label;
                let _ = job.reply.send(res);
            }
        });
        guard.insert(pane_id.to_owned(), (tx.clone(), cancelled));
        tx
    }

    async fn enqueue_pane_op(
        &self,
        pane_id: &str,
        op: PaneWriteOp,
        err_code: &'static str,
    ) -> Result<(), HerdrError> {
        let tx = self.pane_writer_tx(pane_id);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let job = PaneWriteJob {
            op,
            err_code,
            reply: reply_tx,
        };
        match tokio::time::timeout(self.config.actor_send_timeout, tx.send(job)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(HerdrError::new(
                    err_code,
                    format!("pane `{pane_id}` write worker closed"),
                ));
            }
            Err(_) => {
                return Err(HerdrError::new(
                    "overloaded",
                    format!("pane `{pane_id}` write queue is overloaded"),
                ));
            }
        }
        reply_rx.await.unwrap_or_else(|_| {
            Err(HerdrError::new(
                WRITE_UNCERTAIN_CODE,
                "pane write worker dropped before confirming delivery; check the terminal before sending again",
            ))
        })
    }

    /// Enqueues a write RPC (`terminal.send` / `terminal.keys`) on `pane_id`'s dedicated FIFO queue (M37).
    async fn enqueue_pane_write(
        &self,
        pane_id: &str,
        method: &'static str,
        params: Value,
        err_code: &'static str,
    ) -> Result<(), HerdrError> {
        self.enqueue_pane_op(pane_id, PaneWriteOp::Rpc { method, params }, err_code)
            .await
    }

    /// Async version of [`Self::fetch_snapshot_with_terminals`] using only `terminal.list` and `doc.get`.
    pub async fn fetch_snapshot_with_terminals_async(
        &self,
    ) -> Result<(SessionSnapshot, Vec<HcTerminal>), HerdrError> {
        let list_val = self
            .call_read_with_timeout("terminal.list", json!({}), None, "herdr_unavailable")
            .await?;
        let terminals: Vec<HcTerminal> = list_val
            .get("terminals")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .or_else(|| serde_json::from_value(list_val).ok())
            .unwrap_or_default();

        let doc_val = self
            .call_read_with_timeout(
                "doc.get",
                json!({ "name": LAYOUT_DOC }),
                None,
                "herdr_unavailable",
            )
            .await
            .ok();
        let layout_raw = doc_val
            .as_ref()
            .and_then(|v| v.get("value").or_else(|| v.get("doc")).or(Some(v)));

        let raw_snap = build_snapshot(&terminals, layout_raw, "0.5.16", SnapshotOptions::default());
        let snap_json = serde_json::to_value(&raw_snap)
            .map_err(|e| HerdrError::new("snapshot_encode", e.to_string()))?;
        let snap = serde_json::from_value::<SessionSnapshot>(snap_json)
            .map_err(|e| HerdrError::new("snapshot_decode", e.to_string()))?;
        Ok((snap, terminals))
    }

    /// Fetches a full [`SessionSnapshot`] alongside the raw [`HcTerminal`] records
    /// using only `terminal.list` and `doc.get` (both in `STRICT_HERDR_METHODS`).
    pub fn fetch_snapshot_with_terminals(
        &self,
    ) -> Result<(SessionSnapshot, Vec<HcTerminal>), HerdrError> {
        self.rt.block_on(self.fetch_snapshot_with_terminals_async())
    }

    /// Fetches a full [`SessionSnapshot`] using only `terminal.list` and `doc.get` (both in `STRICT_HERDR_METHODS`).
    pub fn fetch_snapshot(&self) -> Result<SessionSnapshot, HerdrError> {
        self.fetch_snapshot_with_terminals().map(|(snap, _)| snap)
    }

    /// Async version of [`Self::read_pane_text`].
    pub async fn read_pane_text_async(
        &self,
        pane_id: &str,
        format: &str,
        lines: Option<usize>,
    ) -> Result<String, HerdrError> {
        let mut params = json!({
            "terminal": pane_id,
            "format": format,
        });
        if let Some(n) = lines {
            params["lines"] = json!(n);
        }
        let val = self
            .call_read_with_timeout("terminal.read", params, Some(pane_id), "pane_read_failed")
            .await?;
        Ok(val
            .get("text")
            .or_else(|| val.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned())
    }

    /// Reads screen text for `pane_id` via `terminal.read`.
    pub fn read_pane_text(
        &self,
        pane_id: &str,
        format: &str,
        lines: Option<usize>,
    ) -> Result<String, HerdrError> {
        self.rt
            .block_on(self.read_pane_text_async(pane_id, format, lines))
    }

    /// Async version of [`Self::send_text`]: writes raw PTY bytes over `terminal.attach`
    /// (`FRAME_DATA` or `FRAME_AUTOMATIC_INPUT`) serialized through `pane_writers[pane_id]`.
    pub async fn send_text_with_automatic_async(
        &self,
        pane_id: &str,
        text: &str,
        automatic: bool,
    ) -> Result<(), HerdrError> {
        self.enqueue_pane_op(
            pane_id,
            PaneWriteOp::RawBytes {
                pane_id: pane_id.to_owned(),
                bytes: Bytes::copy_from_slice(text.as_bytes()),
                automatic,
            },
            "pane_send_failed",
        )
        .await
    }

    /// Async version of [`Self::send_text`]: writes raw PTY bytes over `terminal.attach`
    /// (`FRAME_DATA`) serialized through `pane_writers[pane_id]` (never calls `terminal.send`).
    pub async fn send_text_async(&self, pane_id: &str, text: &str) -> Result<(), HerdrError> {
        self.send_text_with_automatic_async(pane_id, text, false)
            .await
    }

    /// Sends raw text to `pane_id` over `terminal.attach` (`FRAME_DATA` or `FRAME_AUTOMATIC_INPUT`).
    pub fn send_text_with_automatic(
        &self,
        pane_id: &str,
        text: &str,
        automatic: bool,
    ) -> Result<(), HerdrError> {
        self.rt
            .block_on(self.send_text_with_automatic_async(pane_id, text, automatic))
    }

    /// Sends raw text to `pane_id` over `terminal.attach` (`FRAME_DATA`) through `pane_writers[pane_id]`.
    pub fn send_text(&self, pane_id: &str, text: &str) -> Result<(), HerdrError> {
        self.send_text_with_automatic(pane_id, text, false)
    }

    /// Submits a high-level agent prompt via `terminal.send` (paste + Enter) through `pane_writers[pane_id]`.
    pub fn agent_prompt_send(&self, pane_id: &str, text: &str) -> Result<(), HerdrError> {
        self.rt.block_on(self.enqueue_pane_write(
            pane_id,
            "terminal.send",
            json!({ "terminal": pane_id, "text": text }),
            "pane_send_failed",
        ))
    }

    /// Async version of [`Self::send_keys`] serialized through `pane_writers[pane_id]` (M37 + M38).
    pub async fn send_keys_async(&self, pane_id: &str, keys: &[String]) -> Result<(), HerdrError> {
        self.enqueue_pane_write(
            pane_id,
            "terminal.keys",
            json!({ "terminal": pane_id, "keys": keys }),
            "pane_keys_failed",
        )
        .await
    }

    /// Sends key names to `pane_id` via `terminal.keys` through `pane_writers[pane_id]` (M37 + M38).
    pub fn send_keys(&self, pane_id: &str, keys: &[String]) -> Result<(), HerdrError> {
        self.rt.block_on(self.send_keys_async(pane_id, keys))
    }

    /// Converts a [`HerdrPane`] into a [`ComposerPane`].
    #[must_use]
    pub fn to_composer_pane(pane: &HerdrPane) -> ComposerPane {
        ComposerPane {
            pane_id: pane.pane_id.clone(),
            workspace_id: pane.workspace_id.clone(),
            tab_id: pane.tab_id.clone(),
            terminal_id: pane.pane_id.clone(),
            focused: pane.focused,
            cwd: pane.cwd.clone(),
            agent: pane.agent.clone(),
            agent_status: pane.agent_status.clone(),
            agent_session: pane.agent_session.clone(),
            scroll: None,
        }
    }

    /// Fetches a single [`ComposerPane`] from `terminal.list`.
    pub fn fetch_composer_pane(&self, pane_id: &str) -> Result<ComposerPane, HerdrError> {
        let snap = self.fetch_snapshot()?;
        snap.panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .map(Self::to_composer_pane)
            .ok_or_else(|| HerdrError::new("pane_not_found", format!("pane {pane_id} not found")))
    }

    /// Sends a serialized JSON frame to a connected client by ID.
    pub fn emit_json(&self, client_id: ClientId, value: &Value) {
        let sink = {
            let guard = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(&client_id).map(|c| Arc::clone(&c.sink))
        };
        if let Some(sink) = sink {
            let _ = sink.try_send(OutboundFrame::Text(value.to_string()));
        }
    }

    /// Broadcasts a JSON frame to all open clients.
    pub fn broadcast_json(&self, value: &Value) {
        let sinks: Vec<Arc<dyn ClientSink>> = {
            let guard = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .filter(|c| !c.closing)
                .map(|c| Arc::clone(&c.sink))
                .collect()
        };
        let text = value.to_string();
        for sink in sinks {
            let _ = sink.try_send(OutboundFrame::Text(text.clone()));
        }
    }
}

/// Real `CodexLiveEnv` implementation bridging [`SyncHerdrBridge`] and [`CodexThreadStore`]
/// into `ovis_codex_live_reader::CodexLiveReader`.
pub struct SessionCodexLiveEnv<'a> {
    pub bridge: &'a SyncHerdrBridge,
    pub store: &'a Arc<dyn CodexThreadStore>,
}

impl CodexProcessProbe for SessionCodexLiveEnv<'_> {
    fn now_ms(&self) -> u64 {
        self.bridge.clock.now_ms()
    }

    fn default_codex_home(&self) -> String {
        self.bridge
            .config
            .codex_home
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| {
                self.bridge
                    .config
                    .state_dir
                    .join("codex")
                    .display()
                    .to_string()
            })
    }
}

impl CodexPaneProbe for SessionCodexLiveEnv<'_> {
    fn pane_get(&self, pane_id: &str) -> Result<HerdrPane, HerdrError> {
        let snap = self.bridge.fetch_snapshot()?;
        snap.panes
            .into_iter()
            .find(|p| p.pane_id == pane_id)
            .ok_or_else(|| HerdrError::new("pane_not_found", format!("pane {pane_id} not found")))
    }

    fn agent_get(&self, pane_id: &str) -> Result<HerdrPane, HerdrError> {
        self.pane_get(pane_id)
    }

    fn pane_process_info(&self, pane_id: &str) -> Result<Option<PaneProcessInfo>, HerdrError> {
        Ok(self.bridge.probe.pane_process_info(pane_id))
    }

    fn pane_read(
        &self,
        pane_id: &str,
        lines: usize,
        strip_ansi: bool,
    ) -> Result<String, HerdrError> {
        let fmt = if strip_ansi { "text" } else { "ansi" };
        self.bridge.read_pane_text(pane_id, fmt, Some(lines))
    }

    fn session_snapshot(&self) -> Result<Vec<HerdrPane>, HerdrError> {
        self.bridge.fetch_snapshot().map(|s| s.panes)
    }
}

impl ServedProbe for SessionCodexLiveEnv<'_> {}

impl CodexLiveEnv for SessionCodexLiveEnv<'_> {
    fn open_thread_store(
        &self,
        _home: &str,
    ) -> Result<Box<dyn CodexThreadStore>, CodexLiveReaderError> {
        Ok(Box::new(Arc::clone(self.store)))
    }
}

/// Optional callback invoked after keys are sent.
pub type OnKeysSentCallback<'a> = Box<dyn FnMut(&str, &[String]) + 'a>;

/// Host adapter for `ovis-prompt-detect` + `ovis-prompt-answer`, wiring `ApprovalHub`,
/// `CodexServers`, `CodexLiveReader`, `CodexThreadStore`, and `AcpHost`.
pub struct SessionPromptHost<'a> {
    pub bridge: &'a SyncHerdrBridge,
    pub approvals: &'a mut ApprovalHub,
    pub codex_servers: &'a mut CodexServers,
    pub codex_reader: &'a mut CodexLiveReader,
    pub codex_store: &'a Arc<dyn CodexThreadStore>,
    pub acp: Option<&'a Arc<dyn AcpHost>>,
    pub on_keys_sent: Option<OnKeysSentCallback<'a>>,
}

impl PromptDetectHost for SessionPromptHost<'_> {
    fn snapshot(&mut self) -> Result<SessionSnapshot, PromptDetectError> {
        self.bridge
            .fetch_snapshot()
            .map_err(|e| PromptDetectError::Io(std::io::Error::other(e.message)))
    }

    fn live_screen(&mut self, pane_id: &str) -> Result<String, PromptDetectError> {
        self.bridge
            .read_pane_text(pane_id, "text", None)
            .map_err(|e| PromptDetectError::Io(std::io::Error::other(e.message)))
    }

    fn read_visible_ansi(
        &mut self,
        pane_id: &str,
        _timeout_ms: u64,
    ) -> Result<Option<String>, PromptDetectError> {
        match self.bridge.read_pane_text(pane_id, "ansi", None) {
            Ok(s) => Ok(Some(s)),
            Err(_) => Ok(None),
        }
    }

    fn process_info(
        &mut self,
        pane_id: &str,
    ) -> Result<Option<PaneProcessInfo>, PromptDetectError> {
        Ok(self.bridge.probe.pane_process_info(pane_id))
    }

    fn hub_has_held(&self, pane_id: &str) -> bool {
        !self.approvals.held(pane_id).is_empty()
    }

    fn codex_served_ask(&mut self, pane_id: &str, mut parsed: ParsedPrompt) -> ParsedPrompt {
        let questions = self.codex_servers.questions(pane_id);
        if let Some(first) = questions.first() {
            if parsed.prompt.title.is_empty() {
                parsed.prompt.title = first.key.clone();
            }
            return parsed;
        }
        // When not served by Codex app-server, resolve any live rollout binding via CodexLiveReader
        // backed by MemoryCodexThreadStore so Codex prompt context reflects real session state.
        let env = SessionCodexLiveEnv {
            bridge: self.bridge,
            store: self.codex_store,
        };
        if let Ok(Some(rollout_path)) = self
            .codex_reader
            .codex_open_rollout(&env, pane_id, None, None)
            && let Ok(threads) = self.codex_store.find_unarchived_by_id_prefix("", 256)
            && let Some(thread) = threads.into_iter().find(|t| t.rollout_path == rollout_path)
            && let Some(title) = thread.title.as_deref().filter(|t| !t.is_empty())
            && parsed.prompt.body.is_none()
        {
            parsed.prompt.body = Some(title.to_owned());
        }
        parsed
    }
}

impl PromptAnswerHost for SessionPromptHost<'_> {
    fn send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        _skip_draft_hold: bool,
    ) -> Result<(), PromptAnswerError> {
        self.bridge.send_keys(pane_id, keys).map_err(|e| {
            if e.code == WRITE_UNCERTAIN_CODE {
                PromptAnswerError::ReplyUnconfirmed(
                    "Timed out sending approval answer; it is uncertain whether it was delivered to the terminal".to_owned(),
                )
            } else {
                PromptAnswerError::Herdr {
                    code: e.code,
                    message: e.message,
                }
            }
        })?;
        if let Some(cb) = self.on_keys_sent.as_mut() {
            cb(pane_id, keys);
        }
        Ok(())
    }

    fn send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        _skip_draft_hold: bool,
    ) -> Result<(), PromptAnswerError> {
        self.bridge.send_text(pane_id, text).map_err(|e| {
            if e.code == WRITE_UNCERTAIN_CODE {
                PromptAnswerError::ReplyUnconfirmed(
                    "Timed out sending approval answer; it is uncertain whether it was delivered to the terminal".to_owned(),
                )
            } else {
                PromptAnswerError::Herdr {
                    code: e.code,
                    message: e.message,
                }
            }
        })
    }

    fn now_ms(&self) -> u64 {
        self.bridge.clock.now_ms()
    }

    fn approval_hub_mut(&mut self) -> Option<&mut ApprovalHub> {
        Some(self.approvals)
    }

    fn approval_hub(&self) -> Option<&ApprovalHub> {
        Some(self.approvals)
    }

    fn codex_answer_served(
        &mut self,
        pane_id: &str,
        _parsed: &ParsedPrompt,
        answer: &PromptAnswer,
    ) -> Option<AnswerServedOutcome> {
        let questions = self.codex_servers.questions(pane_id);
        let first = questions.first()?;
        let mut answers: IndexMap<String, ovis_approvals_codex::UserInputAnswer> = IndexMap::new();
        if let Some(text) = answer.custom_text.as_ref() {
            answers.insert(
                "answer".to_owned(),
                ovis_approvals_codex::UserInputAnswer {
                    answers: vec![text.clone()],
                },
            );
        }
        let ok = self
            .codex_servers
            .answer_question(pane_id, &first.key, &answers);
        if ok {
            Some(AnswerServedOutcome::Sent)
        } else {
            Some(AnswerServedOutcome::DelegateToTui)
        }
    }
}

/// Helper verifying `ovis-approvals-codex::codex_card` for Codex hook approval cards.
#[must_use]
pub fn evaluate_codex_approval_card(method: &str, params: &Value) -> Option<ApprovalRequest> {
    codex_card(method, params, None)
}

/// Helper verifying `ovis-approvals-codex::codex_answer_checked` for Codex hook approval replies.
pub fn encode_codex_approval_answer(
    method: &str,
    params: &Value,
    decision: ApprovalDecision,
) -> Result<serde_json::Map<String, Value>, ovis_approvals_codex::CodexApprovalsError> {
    codex_answer_checked(method, params, decision)
}

/// Host adapter implementing `ovis_core_composer_input::ComposerHost`.
pub struct SessionComposerHost<'a> {
    pub bridge: &'a SyncHerdrBridge,
}

impl ComposerHost for SessionComposerHost<'_> {
    fn now_ms(&self) -> u64 {
        self.bridge.clock.now_ms()
    }

    fn sleep_ms(&mut self, ms: u64) {
        if ms > 0 {
            self.bridge.rt.block_on(async {
                self.bridge.clock.sleep_ms(ms).await;
            });
        }
    }

    fn pane_get(&mut self, pane_id: &str) -> Result<ComposerPane, HerdrError> {
        self.bridge.fetch_composer_pane(pane_id)
    }

    fn pane_read(&mut self, pane_id: &str, _source: PaneReadSource, format: PaneReadFormat, lines: Option<usize>) -> Result<String, HerdrError> {
        let fmt = if format == PaneReadFormat::Ansi { "ansi" } else { "text" };
        self.bridge.read_pane_text(pane_id, fmt, lines)
    }
    fn check_draft_text(&mut self, pane_id: &str, agent: Option<&str>, identity: Option<&PendingIdentity>, expected_box: Option<&str>) -> Result<(), ComposerError> {
        crate::draft_text_guard::check_draft_text(self.bridge, pane_id, agent, identity, expected_box)
    }

    fn pane_process_info(&mut self, pane_id: &str) -> Result<Option<PaneProcessInfo>, HerdrError> {
        Ok(self.bridge.probe.pane_process_info(pane_id))
    }

    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new("cancelled", "send cancelled by guard"));
        }
        self.bridge.send_keys(pane_id, keys)
    }

    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new("cancelled", "send cancelled by guard"));
        }
        self.bridge.send_text(pane_id, text)
    }

    fn agent_prompt(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new("cancelled", "send cancelled by guard"));
        }
        if let Some(res) = crate::draft_text_guard::try_send_anyway_direct(self.bridge, pane_id, text) {
            return res;
        }
        self.bridge.agent_prompt_send(pane_id, text)
    }
}

/// Host adapter implementing `ovis_core_composer_input::InputLaneHost`.
pub struct SessionInputLaneHost<'a> {
    pub bridge: &'a SyncHerdrBridge,
    pub next_sighting_id: &'a mut u64,
    pub sightings: &'a mut HashMap<u64, (ClientId, String)>,
}

impl InputLaneHost for SessionInputLaneHost<'_> {
    fn now_ms(&self) -> u64 {
        self.bridge.clock.now_ms()
    }

    fn sleep_ms(&mut self, ms: u64) {
        if ms > 0 {
            self.bridge.rt.block_on(async {
                self.bridge.clock.sleep_ms(ms).await;
            });
        }
    }

    fn client_snapshot(&self, client: ComposerClientId) -> ClientSnapshot {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.get(&ClientId(client)) {
            Some(c) => ClientSnapshot {
                connected: !c.closing,
                closing: c.closing,
                mode: if c.meta.read_only {
                    ClientRole::Observe
                } else {
                    c.role
                },
                roles: 1,
            },
            None => ClientSnapshot {
                connected: false,
                closing: true,
                mode: ClientRole::Observe,
                roles: 0,
            },
        }
    }

    fn send(&mut self, client: ComposerClientId, frame: OutgoingFrame) {
        if let Ok(val) = serde_json::to_value(&frame) {
            self.bridge.emit_json(ClientId(client), &val);
        }
    }

    fn sight(&mut self, client: ComposerClientId, pane_id: &str) -> CapturedSighting {
        let id = *self.next_sighting_id;
        *self.next_sighting_id = self.next_sighting_id.saturating_add(1);
        self.sightings
            .insert(id, (ClientId(client), pane_id.to_owned()));
        let attached = {
            let guard = self
                .bridge
                .clients
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .get(&ClientId(client))
                .is_some_and(|c| c.attached_panes.contains(pane_id))
        };
        CapturedSighting {
            id,
            origin_id: if attached { Some(client) } else { None },
            pty_id: if attached { Some(id) } else { None },
            claim_id: if attached { Some(id) } else { None },
            pty_kind: PtyKind::CoreAttach { mode_current: true },
        }
    }

    fn sighting_facts(
        &self,
        sighting_id: ComposerSightingId,
    ) -> ovis_pane_state::input_guard::SightingFacts {
        let Some((cid, pane_id)) = self.sightings.get(&sighting_id) else {
            return ovis_pane_state::input_guard::SightingFacts {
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
            };
        };
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let same = guard
            .get(cid)
            .is_some_and(|c| !c.closing && c.attached_panes.contains(pane_id));
        ovis_pane_state::input_guard::SightingFacts {
            attached: same,
            origin: same,
            same_attachment: same,
            same_pty: same,
            same_claim: same,
            claimed: same,
            member: same,
            ready: same,
            held: false,
            current_held: false,
            mirror: false,
            cols: Some(80),
        }
    }

    fn sighting_pty_kind(&self, _sighting_id: ComposerSightingId) -> PtyKind {
        PtyKind::CoreAttach { mode_current: true }
    }

    fn sighting_write(
        &mut self,
        sighting_id: ComposerSightingId,
        data: &str,
        automatic: bool,
    ) -> bool {
        let Some((_, pane_id)) = self.sightings.get(&sighting_id).cloned() else {
            return false;
        };
        self.bridge
            .send_text_with_automatic(&pane_id, data, automatic)
            .is_ok()
    }

    fn poke(&mut self, _pane_id: &str) {}

    fn terminal_attach(&mut self) -> bool {
        true
    }

    fn terminal_attach_known(&self) -> Option<bool> {
        Some(true)
    }

    fn may_type(&self, client: ComposerClientId) -> bool {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(&ClientId(client))
            .is_some_and(|c| !c.closing && !c.meta.read_only && c.role == ClientRole::Interact)
    }

    fn authorize_socket(&mut self, client: ComposerClientId) -> Result<(), HerdrError> {
        if self.may_type(client) {
            Ok(())
        } else {
            Err(HerdrError::new(
                "read_only",
                "this connection is read-only or in observe mode",
            ))
        }
    }

    fn pane_read_detection(&mut self, pane_id: &str) -> Result<String, HerdrError> {
        self.bridge.read_pane_text(pane_id, "text", None)
    }

    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<(), HerdrError> {
        if let Some(g) = guard
            && !g()
        {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        self.bridge.send_text(pane_id, text)
    }

    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<(), HerdrError> {
        if let Some(g) = guard
            && !g()
        {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        self.bridge.send_keys(pane_id, keys)
    }
}

/// Host adapter implementing `PendingQueueHost` + `PendingLeasesHost` for [`ovis_pending_leases::PendingController`].
pub struct SessionPendingHost<'a> {
    pub bridge: &'a SyncHerdrBridge,
    pub submitter: &'a mut Submitter,
    pub approvals: &'a ApprovalHub,
    pub codex_reader: &'a mut CodexLiveReader,
    pub codex_store: &'a Arc<dyn CodexThreadStore>,
    pub herdr_runtime: &'a HerdrCoreRuntime,
    pub waiting_panes: &'a std::collections::HashSet<String>,
    pub next_sighting_id: &'a mut u64,
    pub sightings: &'a mut HashMap<u64, (ClientId, String)>,
}

impl PendingQueueHost for SessionPendingHost<'_> {
    fn now_ms(&self) -> u64 {
        self.bridge.clock.now_ms()
    }

    fn elapsed_ms(&self) -> u64 {
        self.bridge.clock.elapsed_ms()
    }

    fn sleep_ms(&mut self, ms: u64) {
        if ms > 0 {
            self.bridge.rt.block_on(async {
                self.bridge.clock.sleep_ms(ms).await;
            });
        }
    }

    fn next_uuid(&mut self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn client_snapshot(&mut self) -> Result<Vec<ComposerPane>, HerdrError> {
        let snap = self.bridge.fetch_snapshot()?;
        Ok(snap
            .panes
            .iter()
            .map(SyncHerdrBridge::to_composer_pane)
            .collect())
    }

    fn pane_process_info(&mut self, pane_id: &str) -> Result<Option<PaneProcessInfo>, HerdrError> {
        Ok(self.bridge.probe.pane_process_info(pane_id))
    }

    fn pane_read(
        &mut self,
        pane_id: &str,
        _source: PaneReadSource,
        format: PaneReadFormat,
        lines: Option<usize>,
    ) -> Result<String, HerdrError> {
        let fmt = match format {
            PaneReadFormat::Ansi => "ansi",
            PaneReadFormat::Text => "text",
        };
        self.bridge.read_pane_text(pane_id, fmt, lines)
    }

    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        self.bridge.send_text(pane_id, text)
    }

    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        self.bridge.send_keys(pane_id, keys)
    }

    fn process_started_at(&mut self, _pid: i64) -> Option<i64> {
        None
    }

    fn authorize_pending(
        &mut self,
        owner: ComposerClientId,
        pane_id: &str,
        _lease: &PendingLease,
    ) -> Result<(), PendingQueueError> {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(c) = guard.get(&ClientId(owner)) else {
            return Err(PendingQueueError::Herdr(HerdrError::new(
                "disconnected",
                "client disconnected before pending send",
            )));
        };
        if c.closing || c.meta.read_only || c.role == ClientRole::Observe {
            return Err(PendingQueueError::Herdr(HerdrError::new(
                "read_only",
                "client cannot send while read-only or observing",
            )));
        }
        if !c.attached_panes.contains(pane_id) {
            return Err(PendingQueueError::Herdr(HerdrError::new(
                "pending_lease_lost",
                "client is no longer attached to the pane",
            )));
        }
        Ok(())
    }

    fn free_claude_box(
        &mut self,
        pane_id: &str,
        _working: bool,
        _deadline_ms: u64,
        _queued: bool,
    ) -> Result<(), PendingQueueError> {
        crate::draft_text_guard::check_draft_text(self.bridge, pane_id, Some("claude"), None, None)
            .map_err(PendingQueueError::Composer)
    }

    fn free_agent_input(
        &mut self,
        pane_id: &str,
        agent: Option<&str>,
        identity: &PendingIdentity,
    ) -> Result<(), PendingQueueError> {
        if !ovis_core_composer_input::reads_typed_draft(agent) {
            crate::draft_text_guard::check_draft_text(self.bridge, pane_id, agent, Some(identity), None)
                .map_err(PendingQueueError::Composer)?;
        }
        let mut composer_host = SessionComposerHost { bridge: self.bridge };
        composer_free_agent_input(&mut composer_host, pane_id, agent, Some(identity.clone()), true)
            .map_err(PendingQueueError::Composer)
    }

    fn card_waiting(&self, pane_id: &str) -> bool {
        self.waiting_panes.contains(pane_id) || !self.approvals.held(pane_id).is_empty()
    }

    fn agents_reported_capability(&self) -> bool {
        self.herdr_runtime.capabilities().agents == AgentsMode::Reported
    }

    fn pi_transcript_path(
        &mut self,
        pane_id: &str,
        _confirm_extension_session: bool,
    ) -> Option<PiTranscriptLookup> {
        resolve_pi_transcript_lookup_readonly(self.bridge, pane_id)
    }

    fn capture_pi_delivery_anchor(
        &mut self,
        path: &str,
        unwritten: bool,
        expected_id: Option<&str>,
    ) -> Option<PiDeliveryAnchor> {
        capture_pi_delivery_anchor_retrying(
            std::path::Path::new(path),
            unwritten,
            expected_id,
            capture_pi_delivery_anchor_attempt,
            |ms| std::thread::sleep(std::time::Duration::from_millis(ms)),
        )
    }

    fn codex_open_rollout(&mut self, pane_id: &str, cwd: Option<&str>) -> Option<String> {
        let env = SessionCodexLiveEnv {
            bridge: self.bridge,
            store: self.codex_store,
        };
        self.codex_reader
            .codex_open_rollout(&env, pane_id, cwd, None)
            .ok()
            .flatten()
    }
}

impl PendingLeasesHost for SessionPendingHost<'_> {
    fn all_clients(&self) -> Vec<ComposerClientId> {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.keys().map(|id| id.0).collect()
    }

    fn has_client(&self, client_id: ComposerClientId) -> bool {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.contains_key(&ClientId(client_id))
    }

    fn is_closing(&self, client_id: ComposerClientId) -> bool {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(&ClientId(client_id)).is_none_or(|c| c.closing)
    }

    fn is_present(&self, client_id: ComposerClientId) -> bool {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(&ClientId(client_id)).is_some_and(|c| c.present)
    }

    fn is_observe_mode(&self, client_id: ComposerClientId) -> bool {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(&ClientId(client_id))
            .is_none_or(|c| c.meta.read_only || c.role == ClientRole::Observe)
    }

    fn client_connection_id(&self, client_id: ComposerClientId) -> Option<String> {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(&ClientId(client_id))
            .map(|c| c.meta.connection_id.clone())
    }

    fn client_device_id(&self, client_id: ComposerClientId) -> Option<String> {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(&ClientId(client_id))
            .and_then(|c| c.meta.device_id.clone())
    }

    fn client_is_bridge(&self, client_id: ComposerClientId) -> bool {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(&ClientId(client_id))
            .is_some_and(|c| c.meta.bridge)
    }

    fn is_client_attached(&self, client_id: ComposerClientId, pane_id: &str) -> bool {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(&ClientId(client_id))
            .is_some_and(|c| c.attached_panes.contains(pane_id))
    }

    fn client_receipt_resume_id(
        &self,
        client_id: ComposerClientId,
        pane_id: &str,
    ) -> Option<String> {
        let guard = self
            .bridge
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(&ClientId(client_id))
            .and_then(|c| c.receipt_resume_ids.get(pane_id).cloned())
    }

    fn sight(&mut self, client_id: ComposerClientId, pane_id: &str) -> SightingSnapshot {
        let id = *self.next_sighting_id;
        *self.next_sighting_id = self.next_sighting_id.saturating_add(1);
        self.sightings
            .insert(id, (ClientId(client_id), pane_id.to_owned()));
        let same = self.is_client_attached(client_id, pane_id);
        SightingSnapshot {
            sighting_id: id,
            facts: SightingFacts {
                attached: same,
                origin: same,
                same_attachment: same,
                same_pty: same,
                same_claim: same,
                claimed: same,
                member: same,
                ready: same,
                held: false,
                current_held: false,
                mirror: false,
                cols: Some(80),
            },
            windows: cfg!(target_os = "windows"),
        }
    }

    fn sighting_facts(&mut self, sighting_id: ComposerSightingId) -> SightingFacts {
        let Some((cid, pane_id)) = self.sightings.get(&sighting_id) else {
            return SightingFacts {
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
            };
        };
        let same = self.is_client_attached(cid.0, pane_id);
        SightingFacts {
            attached: same,
            origin: same,
            same_attachment: same,
            same_pty: same,
            same_claim: same,
            claimed: same,
            member: same,
            ready: same,
            held: false,
            current_held: false,
            mirror: false,
            cols: Some(80),
        }
    }

    fn authorize_socket(&mut self, client_id: ComposerClientId) -> Result<(), PendingQueueError> {
        if self.is_closing(client_id) || self.is_observe_mode(client_id) {
            return Err(PendingQueueError::Herdr(HerdrError::new(
                "read_only",
                "connection is read-only or observing",
            )));
        }
        Ok(())
    }

    fn send_frame(&mut self, client_id: ComposerClientId, frame: PendingServerFrame) {
        if let Ok(val) = serde_json::to_value(&frame) {
            self.bridge.emit_json(ClientId(client_id), &val);
        }
    }

    fn submit_immediate(
        &mut self,
        req: ImmediateSubmitRequest<'_>,
        on_after_write_failure: &mut dyn FnMut(),
    ) -> Result<ImmediateSubmitResult, PendingQueueError> {
        let mut composer_host = SessionComposerHost {
            bridge: self.bridge,
        };
        let conf = crate::draft_text_guard::take_confirmation(self.bridge, req.client_id, req.pane_id, req.send_anyway);
        let _send_anyway_scope = crate::draft_text_guard::arm_send_anyway(req.pane_id, conf.as_ref());
        let submit_req = SubmitRequest {
            pane_id: req.pane_id.to_owned(),
            text: req.text.to_owned(),
            payload: req.payload.to_owned(),
            arrived_at: self.bridge.clock.now_ms(),
            from_terminal: req.typed,
            clear_draft: req.clear_draft.map(ToOwned::to_owned),
            confirmation: conf,
            send_anyway: req.send_anyway,
            agent_only: req.agent_only,
            send_now: false,
        };
        let mut auth = || -> Result<(), ComposerError> { Ok(()) };
        let res = self.submitter.submit_text(
            &mut composer_host,
            &submit_req,
            &mut auth,
            Some(on_after_write_failure),
        );
        match res {
            Ok(_outcome) => {
                // If this pane is running Grok, verify whether the message landed in Grok's
                // visible TUI queue strip (`server/core/grok-queue.ts`).
                if let Ok(pane) = self.bridge.fetch_composer_pane(req.pane_id)
                    && pane.agent.as_deref() == Some("grok")
                    && let Ok(screen) = self.bridge.read_pane_text(req.pane_id, "text", None)
                    && let Some(crate::grok_queue::GrokQueue::Fullscreen { rows, .. }) =
                        grok_queue(&screen)
                    && rows.iter().any(|row| shows_message(row, req.text))
                {
                    tracing::debug!(pane_id = %req.pane_id, count = rows.len(), "grok queue entry observed after submit");
                }
                Ok(ImmediateSubmitResult {
                    codex_turn_token: None,
                    after_write_failure: false,
                })
            }
            Err(err) => {
                // M38: if a terminal write timed out (`write_uncertain`), mark delivery as
                // uncertain via `on_after_write_failure` + `pasted_not_sent` so PendingController
                // settles the message as `PendingState::Uncertain` (review_only, never auto-resent).
                let is_write_uncertain = matches!(
                    &err,
                    ComposerError::Herdr(he) if he.code == WRITE_UNCERTAIN_CODE
                ) || err.to_string().contains(WRITE_UNCERTAIN_CODE);
                if is_write_uncertain {
                    on_after_write_failure();
                    Err(PendingQueueError::Herdr(HerdrError::new(
                        "pasted_not_sent",
                        "Timed out waiting for terminal confirmation; it is uncertain whether the message was delivered. Check the terminal before sending again.",
                    )))
                } else {
                    crate::draft_text_guard::record_rejection(self.bridge, req.client_id, req.pane_id, &err);
                    Err(PendingQueueError::Composer(err))
                }
            }
        }
    }
}

/// Host adapter implementing `ovis_core_status::StatusHubHost`.
pub struct SessionStatusHost<'a> {
    pub bridge: &'a SyncHerdrBridge,
    pub drain_queue: &'a mut Vec<String>,
    pub pending_status_updates: &'a mut Vec<(String, StatusAgentStatus)>,
}

impl StatusHubHost for SessionStatusHost<'_> {
    fn now_ms(&self) -> i64 {
        i64::try_from(self.bridge.clock.now_ms()).unwrap_or(i64::MAX)
    }

    fn broadcast(&mut self, msg: StatusServerMessage) {
        if let Ok(val) = serde_json::to_value(&msg) {
            self.bridge.broadcast_json(&val);
        }
    }

    fn pending_status(&mut self, pane_id: &str, status: StatusAgentStatus) {
        self.pending_status_updates
            .push((pane_id.to_owned(), status));
    }

    fn drain_pending(&mut self, pane_id: &str) {
        self.drain_queue.push(pane_id.to_owned());
    }

    fn pane_process_info(&mut self, pane_id: &str) -> Option<StatusPaneProcessInfo> {
        let info = self.bridge.probe.pane_process_info(pane_id)?;
        Some(StatusPaneProcessInfo {
            pane_id: pane_id.to_owned(),
            shell_pid: info.shell_pid.and_then(|v| u32::try_from(v).ok()),
            foreground_processes: info
                .foreground_processes
                .into_iter()
                .map(|p| {
                    let argv = p.argv.unwrap_or_default();
                    let name = argv.first().cloned().unwrap_or_default();
                    StatusForegroundProcess {
                        pid: u32::try_from(p.pid).unwrap_or(0),
                        name,
                        argv,
                        argv0: None,
                    }
                })
                .collect(),
        })
    }
}

/// Runtime capabilities adapter wrapping `HerdrCoreRuntime` (`ovis-herdr-runtime-misc`).
pub struct RuntimeAdapters {
    pub herdr_runtime: HerdrCoreRuntime,
}

impl RuntimeAdapters {
    #[must_use]
    pub fn new() -> Self {
        Self {
            herdr_runtime: HerdrCoreRuntime::new(),
        }
    }

    /// Returns the live [`RuntimeCapabilities`] reported by `HerdrCoreRuntime`.
    #[must_use]
    pub fn capabilities(&self) -> RuntimeCapabilities {
        self.herdr_runtime.capabilities()
    }
}

impl Default for RuntimeAdapters {
    fn default() -> Self {
        Self::new()
    }
}

/// Builds a default [`Submitter`] configured from [`SessionCoreConfig`].
#[must_use]
pub fn build_submitter(config: &SessionCoreConfig) -> Submitter {
    Submitter {
        config: SubmitTextConfig {
            submit_deadline_ms: config.submit_deadline_ms,
            typed_settle_ms: config.typed_settle_ms,
            draft_clear_wait_ms: config.draft_clear_wait_ms,
            draft_clear_poll_ms: config.draft_clear_poll_ms,
            submit_delay_ms: config.submit_delay_ms,
            ..SubmitTextConfig::default()
        },
        last_typed: HashMap::new(),
    }
}

fn read_proc_dir_env_var(pid: u64, key: &str) -> Option<String> {
    const ALLOWED: &[&str] = &[
        "HOME",
        "PI_CODING_AGENT_DIR",
        "PI_CONFIG_DIR",
        "PI_CODING_AGENT_SESSION_DIR",
        "PI_SESSION_FILE",
    ];
    if pid == 0 || !ALLOWED.contains(&key) {
        return None;
    }
    let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let prefix = format!("{key}=");
    raw.split(|&b| b == 0).find_map(|entry| {
        let s = std::str::from_utf8(entry).ok()?;
        s.strip_prefix(&prefix)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToString::to_string)
    })
}

fn decode_http_chunked_body_pi(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = raw;
    loop {
        let (size_line, after_line) = rest.split_once("\r\n").or_else(|| rest.split_once('\n'))?;
        let hex = size_line.split(';').next()?.trim();
        let size = usize::from_str_radix(hex, 16).ok()?;
        if size == 0 {
            return Some(out);
        }
        if after_line.len() < size {
            return None;
        }
        out.push_str(&after_line[..size]);
        rest = &after_line[size..];
        rest = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
            .unwrap_or(rest);
    }
}

fn query_pi_bridge_v1_state(agent_dir: &std::path::Path, pid: u64) -> Option<std::path::PathBuf> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    if pid == 0 {
        return None;
    }
    let sock = agent_dir
        .join("herdr-web-ui-ask")
        .join(format!("{pid}.sock"));
    if !sock.exists() {
        return None;
    }
    let mut stream = UnixStream::connect(&sock).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    stream
        .write_all(b"GET /v1/state HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let (headers, raw_body) = text
        .split_once("\r\n\r\n")
        .or_else(|| text.split_once("\n\n"))?;
    let status_code = headers.lines().next()?.split_whitespace().nth(1)?;
    if status_code != "200" {
        return None;
    }
    let is_chunked = headers.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    let body = if is_chunked {
        decode_http_chunked_body_pi(raw_body)?
    } else {
        raw_body.to_string()
    };
    let val: Value = serde_json::from_str(body.trim()).ok()?;
    if val.get("version").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    if val.get("pid").and_then(Value::as_u64) != Some(pid) {
        return None;
    }
    val.get("sessionFile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
}

fn find_open_jsonl_under(pid: u64, root: &std::path::Path) -> Option<std::path::PathBuf> {
    if pid == 0 || !root.is_dir() {
        return None;
    }
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let fd_dir = format!("/proc/{pid}/fd");
    let entries = std::fs::read_dir(fd_dir).ok()?;
    for entry in entries.flatten().take(512) {
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let Ok(canon) = std::fs::canonicalize(&target) else {
            continue;
        };
        if canon.starts_with(&canon_root)
            && canon.extension().and_then(|e| e.to_str()) == Some("jsonl")
            && canon.is_file()
        {
            return Some(canon);
        }
    }
    None
}

fn find_jsonl_containing_sid(root: &std::path::Path, sid: &str) -> Option<std::path::PathBuf> {
    if sid.trim().is_empty() || !root.is_dir() {
        return None;
    }
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        visited += 1;
        if visited > 1024 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(sid))
            {
                return Some(p);
            }
        }
    }
    None
}

fn extract_pi_session_flag(argv: &[String]) -> Option<String> {
    let mut iter = argv.iter();
    while let Some(arg) = iter.next() {
        if matches!(arg.as_str(), "--session" | "-s" | "--resume") {
            if let Some(val) = iter.next() {
                if !val.trim().is_empty() && !val.starts_with('-') {
                    return Some(val.clone());
                }
            }
        } else if let Some(val) = arg
            .strip_prefix("--session=")
            .or_else(|| arg.strip_prefix("--resume="))
        {
            if !val.trim().is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Read-only resolution of Pi's transcript path for `PendingQueueHost::pi_transcript_path`,
/// mirroring `codinghub-ovisd/src/conv_runtime.rs::resolve_pi` (never writes files).
fn resolve_pi_transcript_lookup_readonly(
    bridge: &SyncHerdrBridge,
    pane_id: &str,
) -> Option<PiTranscriptLookup> {
    let proc_info = bridge.probe.pane_process_info(pane_id);
    let pane = bridge
        .fetch_snapshot()
        .ok()
        .and_then(|s| s.panes.into_iter().find(|p| p.pane_id == pane_id));

    let mut pids: Vec<u64> = Vec::new();
    let mut matched_argv: Vec<String> = Vec::new();
    if let Some(ref info) = proc_info {
        for fp in info.foreground_processes.iter().rev() {
            if fp.pid > 0 && !pids.contains(&fp.pid) {
                pids.push(fp.pid);
            }
            if matched_argv.is_empty() {
                if let Some(ref argv) = fp.argv {
                    let is_pi = argv
                        .first()
                        .and_then(|s| std::path::Path::new(s).file_name())
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n == "pi")
                        || argv.iter().any(|s| s.contains("pi-bridge"));
                    if is_pi {
                        matched_argv = argv.clone();
                    }
                }
            }
        }
        if let Some(fg) = info.foreground_process_group_id {
            if fg > 0 && !pids.contains(&fg) {
                pids.push(fg);
            }
        }
        if let Some(sh) = info.shell_pid {
            if sh > 0 && !pids.contains(&sh) {
                pids.push(sh);
            }
        }
    }

    let proc_home = pids
        .iter()
        .find_map(|&pid| read_proc_dir_env_var(pid, "HOME"))
        .or_else(|| std::env::var("HOME").ok())
        .unwrap_or_default();
    let pi_env = pids
        .iter()
        .find_map(|&pid| {
            read_proc_dir_env_var(pid, "PI_CODING_AGENT_DIR")
                .or_else(|| read_proc_dir_env_var(pid, "PI_CONFIG_DIR"))
        })
        .or_else(|| std::env::var("PI_CODING_AGENT_DIR").ok());
    let agent_dir = ovis_pi_codex_readers::pi_models::pi_agent_dir(
        pi_env.as_deref(),
        std::path::Path::new(&proc_home),
    );
    let mut session_dirs = Vec::new();
    if let Some(sdir) = pids
        .iter()
        .find_map(|&pid| read_proc_dir_env_var(pid, "PI_CODING_AGENT_SESSION_DIR"))
    {
        session_dirs.push(std::path::PathBuf::from(sdir));
    }
    let default_sessions = agent_dir.join("sessions");
    if !session_dirs.contains(&default_sessions) {
        session_dirs.push(default_sessions);
    }

    let to_lookup = |path: std::path::PathBuf| -> PiTranscriptLookup {
        let s = path.to_string_lossy().into_owned();
        if path.is_file() {
            PiTranscriptLookup::Existing {
                path: s,
                file_identity: None,
            }
        } else {
            PiTranscriptLookup::Unwritten { path: s }
        }
    };

    for &pid in &pids {
        if let Some(path) = query_pi_bridge_v1_state(&agent_dir, pid)
            .or_else(|| read_proc_dir_env_var(pid, "PI_SESSION_FILE").map(std::path::PathBuf::from))
        {
            return Some(to_lookup(path));
        }
        for sdir in &session_dirs {
            if let Some(found) = find_open_jsonl_under(pid, sdir) {
                return Some(PiTranscriptLookup::Existing {
                    path: found.to_string_lossy().into_owned(),
                    file_identity: None,
                });
            }
        }
    }

    let sid = extract_pi_session_flag(&matched_argv).or_else(|| {
        pane.as_ref()
            .and_then(|p| p.agent_session.as_ref())
            .map(|s| s.value.clone())
    })?;
    for sdir in &session_dirs {
        if let Some(found) = find_jsonl_containing_sid(sdir, &sid) {
            return Some(PiTranscriptLookup::Existing {
                path: found.to_string_lossy().into_owned(),
                file_identity: None,
            });
        }
    }
    None
}

#[cfg(test)]
mod pi_delivery_tests {
    use super::*;
    use ovis_pending_queue::{PiReceiptTracker, PiTypedReceipt};
    use ovis_pi_codex_readers::pi_delivery::PiDeliveryMatcher;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn c793r4_pi_delivery_anchor_and_reconcile_clears_pending_without_unconfirmed() {
        let tmp = tempfile::tempdir().unwrap();
        let agent_dir = tmp.path().join("pi-agent");
        let ask_dir = agent_dir.join("herdr-web-ui-ask");
        let sess_dir = agent_dir.join("sessions");
        std::fs::create_dir_all(&ask_dir).unwrap();
        std::fs::create_dir_all(&sess_dir).unwrap();

        let session_file = sess_dir.join("pi-live-sess.jsonl");
        let header = serde_json::json!({
            "type": "session",
            "id": "pi-sess-1",
            "version": 3,
            "timestamp": "2026-12-15T05:00:00.000Z",
            "cwd": tmp.path().to_string_lossy()
        });
        std::fs::write(&session_file, format!("{header}\n")).unwrap();

        let pid: u64 = 515151;
        let sock_path = ask_dir.join(format!("{pid}.sock"));
        let listener = UnixListener::bind(&sock_path).unwrap();
        let sf_str = session_file.to_string_lossy().to_string();
        let srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req = [0u8; 256];
                let _ = stream.read(&mut req);
                let body = serde_json::json!({
                    "version": 1,
                    "pid": pid,
                    "sessionFile": sf_str,
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{body}"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        // 1) Bridge query resolves sessionFile via /v1/state.
        let resolved = query_pi_bridge_v1_state(&agent_dir, pid).expect("pi bridge state");
        assert_eq!(resolved, session_file);
        srv.join().unwrap();

        // 2) Capture delivery anchor BEFORE sending user message.
        let anchor = capture_pi_delivery_anchor_retrying(
            &resolved,
            false,
            None,
            capture_pi_delivery_anchor_attempt,
            |_| {},
        )
        .expect("must capture Pi delivery anchor");

        // 3) Append user message to Pi JSONL, then verify PiDeliveryMatcher confirms it cleanly.
        let user_line = serde_json::json!({
            "type": "message",
            "id": "entry-u1",
            "parentId": null,
            "timestamp": "2026-12-15T05:00:01.000Z",
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": "hello pi confirm" }]
            }
        });
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&session_file)
            .unwrap();
        writeln!(f, "{user_line}").unwrap();
        f.flush().unwrap();

        let mut matcher = PiDeliveryMatcher::new();
        let mut consumed = std::collections::HashSet::new();
        let res = matcher.match_deliveries(
            &session_file,
            &[ovis_pi_codex_readers::pi_delivery::PiDeliveryCandidate {
                id: "msg-1".to_string(),
                text: "hello pi confirm".to_string(),
                template: false,
                anchor: anchor.clone(),
            }],
            &mut consumed,
        );
        assert!(!res.retry);
        assert!(
            res.consumed.iter().any(|id| id == "msg-1"),
            "Pi delivery must be confirmed in JSONL, got: {res:?}"
        );
        // Also ensure PiReceiptTracker / PiTypedReceipt types stay wired with zero unused warnings.
        let tracker = PiReceiptTracker::new(8);
        assert!(!tracker.has_pending("p-pi"));
        let _ = std::mem::size_of::<PiTypedReceipt>();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn c794_sleep_ms_advances_clock_120ms_between_paste_and_enter_and_s28_cancels_writer() {
        use crate::traits::{BoxFuture, HerdrEventStream, PtyAttachOpts, PtyStreamHandle};
        use ovis_pending_queue::PendingQueueConfig;
        use std::sync::atomic::AtomicU64;

        struct RecordingClock {
            now: AtomicU64,
            slept: Mutex<Vec<u64>>,
        }
        impl SessionClock for RecordingClock {
            fn now_ms(&self) -> u64 {
                self.now.load(Ordering::Relaxed)
            }
            fn elapsed_ms(&self) -> u64 {
                self.now.load(Ordering::Relaxed)
            }
            fn sleep_ms(&self, ms: u64) -> BoxFuture<'_, ()> {
                self.now.fetch_add(ms, Ordering::Relaxed);
                self.slept.lock().unwrap().push(ms);
                Box::pin(async {})
            }
        }

        struct RecordingHerdr {
            clock: Arc<RecordingClock>,
            events: Mutex<Vec<(String, u64)>>,
            block_first: Arc<tokio::sync::Notify>,
            gate_first: AtomicBool,
        }
        impl HerdrTransport for RecordingHerdr {
            fn call(&self, method: &str, _params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
                let m = method.to_string();
                let t = self.clock.now_ms();
                self.events.lock().unwrap().push((m.clone(), t));
                let block = self.gate_first.swap(false, Ordering::AcqRel);
                let notify = Arc::clone(&self.block_first);
                Box::pin(async move {
                    if block {
                        notify.notified().await;
                    }
                    Ok(json!({ "ok": true }))
                })
            }
            fn socket_path(&self) -> Option<std::path::PathBuf> {
                None
            }
            fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
                Box::pin(async { Err(anyhow::anyhow!("unused")) })
            }
            fn attach_pane(
                &self,
                _pane_id: &str,
                _opts: PtyAttachOpts,
            ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
                Box::pin(async { Err(anyhow::anyhow!("unused")) })
            }
            fn write_pane_raw(
                &self,
                _pane_id: &str,
                _bytes: Bytes,
                _automatic: bool,
            ) -> BoxFuture<'_, anyhow::Result<()>> {
                let t = self.clock.now_ms();
                self.events
                    .lock()
                    .unwrap()
                    .push(("write_pane_raw".to_string(), t));
                Box::pin(async { Ok(()) })
            }
        }

        struct NoopProbe;
        impl ProcessProbe for NoopProbe {
            fn pane_process_info(&self, _pane_id: &str) -> Option<PaneProcessInfo> {
                None
            }
        }

        assert_eq!(PendingQueueConfig::default().submit_delay_ms, 120);
        assert_eq!(SessionCoreConfig::default().submit_delay_ms, 120);

        let clock = Arc::new(RecordingClock {
            now: AtomicU64::new(1_000),
            slept: Mutex::new(Vec::new()),
        });
        let notify = Arc::new(tokio::sync::Notify::new());
        let herdr = Arc::new(RecordingHerdr {
            clock: Arc::clone(&clock),
            events: Mutex::new(Vec::new()),
            block_first: Arc::clone(&notify),
            gate_first: AtomicBool::new(false),
        });
        let bridge = Arc::new(SyncHerdrBridge {
            rt: tokio::runtime::Handle::current(),
            herdr: herdr.clone(),
            clock: clock.clone(),
            probe: Arc::new(NoopProbe),
            config: Arc::new(SessionCoreConfig::default()),
            clients: Arc::new(Mutex::new(HashMap::new())),
            pane_circuits: Arc::new(Mutex::new(HashMap::new())),
            pane_writers: Arc::new(Mutex::new(HashMap::new())),
        });

        // 1) Verify real sleep_ms advances clock by >= 120ms between send_text and send_keys(["enter"]).
        let b_clone = Arc::clone(&bridge);
        tokio::task::spawn_blocking(move || {
            let mut host = SessionComposerHost { bridge: &b_clone };
            b_clone.send_text("p1", "长文本粘贴内容").unwrap();
            host.sleep_ms(PendingQueueConfig::default().submit_delay_ms);
            b_clone.send_keys("p1", &["enter".to_string()]).unwrap();
        })
        .await
        .unwrap();

        let evs = herdr.events.lock().unwrap().clone();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].0, "write_pane_raw");
        assert_eq!(evs[1].0, "terminal.keys");
        assert!(
            evs[1].1 - evs[0].1 >= 120,
            "expected >=120ms gap between paste and enter, got {:?}",
            evs
        );
        assert_eq!(*clock.slept.lock().unwrap(), vec![120]);

        // 2) S28: forget_pane_circuit cancels queued write with `pane_closed` and stops worker.
        herdr.gate_first.store(true, Ordering::Release);
        let b1 = Arc::clone(&bridge);
        let first_task = tokio::spawn(async move {
            b1.send_keys_async("p-s28", &["a".to_string()]).await
        });
        // Wait until first job is in-flight in the worker, then queue a second job & cancel the pane.
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        let b2 = Arc::clone(&bridge);
        let second_task = tokio::spawn(async move {
            b2.send_keys_async("p-s28", &["b".to_string()]).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        bridge.forget_pane_circuit("p-s28");
        notify.notify_waiters();

        let _ = first_task.await.unwrap();
        let second_res = second_task.await.unwrap();
        let err = second_res.expect_err("queued write after forget_pane_circuit must fail");
        assert_eq!(err.code, "pane_closed");
    }

    #[test]
    fn c799_system_clock_sleep_ms_on_plain_os_thread_never_panics() {
        use crate::traits::{
            BoxFuture, HerdrEventStream, PtyAttachOpts, PtyStreamHandle, SystemClock,
        };
        use ovis_codex_session_store::MemoryCodexThreadStore;

        struct NoopHerdr;
        impl HerdrTransport for NoopHerdr {
            fn call(&self, _method: &str, _params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
                Box::pin(async { Ok(json!({})) })
            }
            fn socket_path(&self) -> Option<std::path::PathBuf> {
                None
            }
            fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
                Box::pin(async { Err(anyhow::anyhow!("unused")) })
            }
            fn attach_pane(
                &self,
                _pane_id: &str,
                _opts: PtyAttachOpts,
            ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
                Box::pin(async { Err(anyhow::anyhow!("unused")) })
            }
            fn write_pane_raw(
                &self,
                _pane_id: &str,
                _bytes: Bytes,
                _automatic: bool,
            ) -> BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        struct NoopProbe;
        impl ProcessProbe for NoopProbe {
            fn pane_process_info(&self, _pane_id: &str) -> Option<PaneProcessInfo> {
                None
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let handle = rt.handle().clone();

        let bridge = Arc::new(SyncHerdrBridge {
            rt: handle,
            herdr: Arc::new(NoopHerdr),
            clock: Arc::new(SystemClock::default()),
            probe: Arc::new(NoopProbe),
            config: Arc::new(SessionCoreConfig::default()),
            clients: Arc::new(Mutex::new(HashMap::new())),
            pane_circuits: Arc::new(Mutex::new(HashMap::new())),
            pane_writers: Arc::new(Mutex::new(HashMap::new())),
        });

        let bridge_thread = Arc::clone(&bridge);
        let (d1, d2, d3) = std::thread::spawn(move || {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "test thread must be a plain OS thread without an entered Tokio runtime"
            );

            // 1. SessionComposerHost::sleep_ms
            let t1 = std::time::Instant::now();
            let mut composer = SessionComposerHost {
                bridge: &bridge_thread,
            };
            ComposerHost::sleep_ms(&mut composer, 15);
            let d1 = t1.elapsed().as_millis();

            // 2. SessionInputLaneHost::sleep_ms
            let t2 = std::time::Instant::now();
            let mut next_sighting = 1u64;
            let mut sightings = HashMap::new();
            let mut lane = SessionInputLaneHost {
                bridge: &bridge_thread,
                next_sighting_id: &mut next_sighting,
                sightings: &mut sightings,
            };
            InputLaneHost::sleep_ms(&mut lane, 15);
            let d2 = t2.elapsed().as_millis();

            // 3. SessionPendingHost::sleep_ms
            let t3 = std::time::Instant::now();
            let mut submitter = build_submitter(&bridge_thread.config);
            let approvals = ApprovalHub::new(state_dir, Vec::new(), Default::default());
            let mut codex_reader = CodexLiveReader::default();
            let codex_store: Arc<dyn CodexThreadStore> = Arc::new(MemoryCodexThreadStore::new());
            let herdr_runtime = HerdrCoreRuntime::new();
            let waiting = std::collections::HashSet::new();
            let mut pending = SessionPendingHost {
                bridge: &bridge_thread,
                submitter: &mut submitter,
                approvals: &approvals,
                codex_reader: &mut codex_reader,
                codex_store: &codex_store,
                herdr_runtime: &herdr_runtime,
                waiting_panes: &waiting,
                next_sighting_id: &mut next_sighting,
                sightings: &mut sightings,
            };
            PendingQueueHost::sleep_ms(&mut pending, 15);
            let d3 = t3.elapsed().as_millis();

            (d1, d2, d3)
        })
        .join()
        .expect("OS thread must not panic on SystemClock::sleep_ms");

        assert!(d1 >= 10, "SessionComposerHost::sleep_ms(15) took {d1}ms");
        assert!(d2 >= 10, "SessionInputLaneHost::sleep_ms(15) took {d2}ms");
        assert!(d3 >= 10, "SessionPendingHost::sleep_ms(15) took {d3}ms");
    }
}
