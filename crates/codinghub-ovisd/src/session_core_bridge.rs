//! Real OS/herdr/Codex-store/approvals trait bridge connecting `codinghub-ovisd` to
//! `ovis-session-core::SessionCore`.
//!
//! Zero mock or in-memory test doubles on the production path:
//! - `HerdrTransport` -> real `HerdrUdsClient` (via `crate::state::HerdrTransport`)
//! - `CodexThreadStore` -> real `FsCodexThreadStore` (`$CODEX_HOME/state_5.sqlite` + `sessions/**/*.jsonl`)
//! - `ProcessProbe` -> real `herdr` `terminal.list` + `RealOsProcessProbe` (`/proc` foreground jobs)
//! - `SessionClock` -> `ovis_session_core::SystemClock`
//! - `SessionFs` -> `ovis_session_core::RealSessionFs`
//! - `ApprovalHub` -> `RealProcessOwnerHost` + `codinghub_relay_command()` rooted in `config.approvals_dir`
//! - `CodexServers` -> `CodexServersOptions { tmp: Some(config.approvals_dir.join("codex")), .. }`

use crate::approvals_runtime::codinghub_relay_command;
use crate::codex_store::FsCodexThreadStore;
use crate::process_probe::{RealOsProcessProbe, RealProcessOwnerHost};
use crate::state::{BackendConfig, HerdrTransport as OvisdHerdrTransport, PtyAttachOpts, PtyInbound};
use anyhow::Result;
use axum::body::Bytes;
use ovis_approvals_codex::CodexServersOptions;
use ovis_approvals_hub::HubOptions;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_session_core::{
    AcpChildView, AcpChildrenSnapshot, AcpHost, BoxFuture, ClientSink as CoreClientSink,
    HerdrEventStream as CoreHerdrEventStream, HerdrTransport as CoreHerdrTransport,
    HttpReply as CoreHttpReply, HubActionSink, OutboundFrame as CoreOutboundFrame,
    ProcessProbe as CoreProcessProbe, PtyAttachOpts as CorePtyAttachOpts,
    PtyInbound as CorePtyInbound, PtyStreamHandle as CorePtyStreamHandle, RealSessionFs,
    SendOutcome as CoreSendOutcome, SessionCore, SessionCoreConfig, SessionCoreDeps, SystemClock,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Bridges `codinghub-ovisd`'s [`OvisdHerdrTransport`] into [`CoreHerdrTransport`].
pub struct HerdrTransportBridge {
    inner: Arc<dyn OvisdHerdrTransport>,
    probe: Arc<LiveProcessProbeBridge>,
}

impl HerdrTransportBridge {
    #[must_use]
    pub fn new(inner: Arc<dyn OvisdHerdrTransport>, probe: Arc<LiveProcessProbeBridge>) -> Self {
        Self { inner, probe }
    }
}

impl CoreHerdrTransport for HerdrTransportBridge {
    fn call(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>> {
        let inner = Arc::clone(&self.inner);
        let probe = Arc::clone(&self.probe);
        let method_owned = method.to_string();
        Box::pin(async move {
            if method_owned == "terminal.keys" {
                if let (Some(pane_id), Some(keys_arr)) = (
                    params.get("terminal").and_then(Value::as_str),
                    params.get("keys").and_then(Value::as_array),
                ) {
                    let normalized: Vec<String> = keys_arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|k| {
                            let hc = ovis_herdr_layout::snapshot::hc_key_name(k);
                            if hc == "return" {
                                "enter".to_string()
                            } else {
                                hc
                            }
                        })
                        .collect();
                    if !normalized.is_empty() {
                        inner
                            .call(
                                "terminal.keys",
                                serde_json::json!({ "terminal": pane_id, "keys": normalized }),
                            )
                            .await?;
                    }
                    return Ok(serde_json::json!({ "ok": true }));
                }
            }
            let res = inner.call(&method_owned, params).await?;
            if method_owned == "terminal.list" {
                probe.update_from_terminal_list(&res);
            }
            Ok(res)
        })
    }

    fn socket_path(&self) -> Option<PathBuf> {
        self.inner.socket_path()
    }

    fn subscribe_events(&self) -> BoxFuture<'_, Result<CoreHerdrEventStream>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let stream = inner.subscribe_events().await?;
            Ok(CoreHerdrEventStream { rx: stream.rx })
        })
    }

    fn attach_pane(
        &self,
        pane_id: &str,
        opts: CorePtyAttachOpts,
    ) -> BoxFuture<'_, Result<CorePtyStreamHandle>> {
        let inner = Arc::clone(&self.inner);
        let pane_owned = pane_id.to_string();
        Box::pin(async move {
            let handle = inner
                .attach_pane(
                    &pane_owned,
                    PtyAttachOpts {
                        cols: opts.cols,
                        rows: opts.rows,
                        read_only: opts.read_only,
                        takeover: false,
                    },
                )
                .await?;
            let (core_in_tx, mut core_in_rx) = tokio::sync::mpsc::channel::<CorePtyInbound>(128);
            let ovisd_in_tx = handle.input_tx;
            tokio::spawn(async move {
                while let Some(msg) = core_in_rx.recv().await {
                    let mapped = match msg {
                        CorePtyInbound::Data(b) => PtyInbound::Data(b),
                        CorePtyInbound::Resize { cols, rows } => PtyInbound::Resize { cols, rows },
                        CorePtyInbound::Detach => PtyInbound::Detach,
                    };
                    if ovisd_in_tx.send(mapped).await.is_err() {
                        break;
                    }
                }
            });
            Ok(CorePtyStreamHandle {
                output_rx: handle.output_rx,
                input_tx: core_in_tx,
            })
        })
    }

    fn write_pane_raw(
        &self,
        pane_id: &str,
        bytes: Bytes,
        automatic: bool,
    ) -> BoxFuture<'_, Result<()>> {
        let inner = Arc::clone(&self.inner);
        let pane_owned = pane_id.to_string();
        Box::pin(async move { inner.write_pane_raw(&pane_owned, bytes, automatic).await })
    }
}

/// Live OS + `herdr-core` process probe implementing `ovis_session_core::ProcessProbe`.
pub struct LiveProcessProbeBridge {
    os_probe: RealOsProcessProbe,
    panes: Mutex<HashMap<String, PaneProcessInfo>>,
}

impl LiveProcessProbeBridge {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            os_probe: RealOsProcessProbe::new(),
            panes: Mutex::new(HashMap::new()),
        })
    }

    /// Updates cached per-pane process trees from a `herdr-core` `terminal.list` response
    /// and enriches foreground jobs from live `/proc`.
    pub fn update_from_terminal_list(&self, list_val: &Value) {
        let Some(terminals) = list_val.get("terminals").and_then(Value::as_array) else {
            return;
        };
        let mut next = HashMap::with_capacity(terminals.len());
        for term in terminals {
            let pane_id = term
                .get("address")
                .or_else(|| term.get("id"))
                .or_else(|| term.get("pane_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if pane_id.is_empty() {
                continue;
            }
            let cwd = term
                .get("cwd")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let fg = term.get("foreground");
            let fg_pid = fg.and_then(|f| f.get("pid")).and_then(Value::as_u64);
            let fg_name = fg
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let fg_cwd = fg
                .and_then(|f| f.get("cwd"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let mut fg_argv: Vec<String> = fg
                .and_then(|f| f.get("argv"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let term_pid = term.get("pid").and_then(Value::as_u64);
            let term_argv: Vec<String> = term
                .get("argv")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if fg_argv.is_empty() {
                if let Some(pid) = fg_pid {
                    if let Some(a) = self.os_probe.read_cmdline(pid) {
                        fg_argv = a;
                    }
                }
            }
            if fg_argv.is_empty() && !term_argv.is_empty() {
                fg_argv = term_argv;
            }
            if fg_argv.is_empty() {
                if let Some(pid) = term_pid {
                    if let Some(a) = self.os_probe.read_cmdline(pid) {
                        fg_argv = a;
                    }
                }
            }
            let mut fg_processes = Vec::new();
            if let Some(pid) = fg_pid.or(term_pid) {
                let name = fg_name.unwrap_or_else(|| {
                    fg_argv
                        .first()
                        .and_then(|s| Path::new(s).file_name())
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string()
                });
                fg_processes.push(PaneProcessInfoProcess {
                    pid,
                    name,
                    argv0: fg_argv.first().cloned(),
                    argv: (!fg_argv.is_empty()).then_some(fg_argv),
                    cmdline: None,
                    cwd: fg_cwd.or(cwd),
                });
            }
            let mut info = PaneProcessInfo {
                pane_id: pane_id.to_string(),
                shell_pid: term_pid,
                foreground_process_group_id: fg_pid,
                tty: None,
                foreground_processes: fg_processes,
            };
            if fg_pid.is_none() {
                self.os_probe.enrich_pane_process_info(&mut info);
            }
            next.insert(pane_id.to_string(), info);
        }
        if let Ok(mut guard) = self.panes.lock() {
            *guard = next;
        }
    }
}

impl CoreProcessProbe for LiveProcessProbeBridge {
    fn pane_process_info(&self, pane_id: &str) -> Option<PaneProcessInfo> {
        self.panes.lock().ok()?.get(pane_id).cloned()
    }
}

/// Bridges `session_hub::ClientSink` into `ovis_session_core::ClientSink`.
pub struct ClientSinkBridge(pub Arc<dyn crate::session_hub::ClientSink>);

impl CoreClientSink for ClientSinkBridge {
    fn try_send(&self, frame: CoreOutboundFrame) -> CoreSendOutcome {
        let mapped = match frame {
            CoreOutboundFrame::Text(s) => crate::session_hub::OutboundFrame::Text(s),
            CoreOutboundFrame::Binary(b) => crate::session_hub::OutboundFrame::Binary(b),
            CoreOutboundFrame::Close { code, reason } => {
                crate::session_hub::OutboundFrame::Close { code, reason }
            }
        };
        match self.0.try_send(mapped) {
            crate::session_hub::SendOutcome::Sent => CoreSendOutcome::Sent,
            crate::session_hub::SendOutcome::Backpressured => CoreSendOutcome::Backpressured,
            crate::session_hub::SendOutcome::Closed => CoreSendOutcome::Closed,
        }
    }

    fn buffered_bytes(&self) -> usize {
        self.0.buffered_bytes()
    }

    fn close(&self, code: u16, reason: &str) {
        self.0.close(code, reason);
    }
}

/// Converts `ovis_session_core::HttpReply` to `session_hub::HttpReply`.
#[must_use]
pub fn convert_core_reply(reply: CoreHttpReply) -> crate::session_hub::HttpReply {
    crate::session_hub::HttpReply {
        status: reply.status,
        headers: reply.headers,
        body: reply.body,
    }
}

/// Real local ACP host for standalone `codinghub-ovisd` (returns empty ACP child lists
/// when no ACP child is attached so `/api/pane/turn/*` matches upstream HTTP codes).
pub struct LocalAcpHost;

impl AcpHost for LocalAcpHost {
    fn for_pane(&self, _pane_id: &str) -> Option<AcpChildView> {
        None
    }

    fn children_of(&self, _pane_id: &str) -> BoxFuture<'_, Result<AcpChildrenSnapshot>> {
        Box::pin(async { Ok(AcpChildrenSnapshot::default()) })
    }

    fn hold(&self, pane_id: &str, _session_id: &str) -> BoxFuture<'_, Result<i64>> {
        let pane = pane_id.to_string();
        Box::pin(async move { Err(anyhow::anyhow!("no active ACP turn on pane {pane}")) })
    }

    fn release(
        &self,
        pane_id: &str,
        _session_id: &str,
        _generation: i64,
    ) -> BoxFuture<'_, Result<Value>> {
        let pane = pane_id.to_string();
        Box::pin(async move { Err(anyhow::anyhow!("no active ACP turn on pane {pane}")) })
    }
}

/// Builds a production [`SessionCore`] backed by real OS/herdr/Codex-store/approvals adapters.
pub fn build_production_session_core(
    config: &BackendConfig,
    herdr: Arc<dyn OvisdHerdrTransport>,
    probe: Arc<LiveProcessProbeBridge>,
    hub_action_sink: Option<HubActionSink>,
) -> Result<Arc<SessionCore>> {
    let codex_home = std::env::var("CODEX_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let core_config = SessionCoreConfig {
        pc_id: "local".to_string(),
        state_dir: config.state_dir.clone(),
        approvals_dir: config.approvals_dir.clone(),
        codex_home,
        herdr_config_path: config.herdr_config_path.clone(),
        ..SessionCoreConfig::default()
    };
    let deps = SessionCoreDeps {
        config: core_config,
        herdr: Arc::new(HerdrTransportBridge::new(herdr, Arc::clone(&probe))),
        clock: Arc::new(SystemClock::default()),
        fs: Arc::new(RealSessionFs),
        probe,
        acp: Some(Arc::new(LocalAcpHost)),
        browser: None,
        fap_events: None,
        conversation: None,
    };
    let hub_options = HubOptions {
        process_owner: Some(Arc::new(RealProcessOwnerHost::new())),
        relay: Some(codinghub_relay_command()),
        ..HubOptions::default()
    };
    let codex_options = CodexServersOptions {
        tmp: Some(config.approvals_dir.join("codex")),
        ..CodexServersOptions::default()
    };
    let codex_store = Arc::new(FsCodexThreadStore::from_env());
    SessionCore::new_with_hooks(
        deps,
        Some(codex_store),
        Some(hub_options),
        Some(codex_options),
        hub_action_sink,
    )
}
