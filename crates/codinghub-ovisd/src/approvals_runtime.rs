//! Real async Unix-domain socket runtimes for `hub.sock` ([`ApprovalHub`]) and `codex.sock`
//! ([`CodexServers`]), plus the standalone `codinghub-ovisd approval-hook` relay client.
//!
//! All approval sockets, keys, launcher scripts, and settings files are strictly isolated inside
//! `BackendConfig::approvals_dir` (`0o700` dir, `0o600` sockets) and never touch Ovis directories.

use crate::process_probe::RealProcessOwnerHost;
use crate::socket_guard::{bind_unix_socket_safely, UnixSocketGuard};
use anyhow::{Context, Result};
use indexmap::IndexMap;
use ovis_approvals_codex::{CodexAsk, CodexServers, CodexServersOptions, ServedStatus, UserInputAnswer};
use ovis_approvals_hub::{
    approval_adapters, format_request_line, line_object, new_nonce, relay_options, unseal_str,
    ApprovalAdapter, ApprovalDecision, ApprovalDialog, ApprovalHub, HeldApproval, HubOptions,
    RelaySide, SocketAction, SocketId, EVENT_MAX, INITIAL_TIMEOUT_MS, LINE_MAX,
};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;

enum SocketCmd {
    WriteAndClose(String),
    Destroy,
}

/// Returns the relay command pointing back to this `codinghub-ovisd` binary (`approval-hook` mode)
/// so Claude/Pi/OMP/Copilot hooks never depend on `ovis-server`.
#[must_use]
pub fn codinghub_relay_command() -> Vec<String> {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(ToString::to_string))
        .unwrap_or_else(|| "codinghub-ovisd".to_string());
    vec![exe, "approval-hook".to_string()]
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("failed to create approvals dir {}", dir.display()))?;
    #[cfg(unix)]
    {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to chmod 0700 {}", dir.display()))?;
    }
    Ok(())
}

/// Async `hub.sock` listener and lifecycle driver wrapping [`ApprovalHub`].
#[allow(dead_code)]
pub struct ApprovalHubRuntime {
    approvals_dir: PathBuf,
    hub: Arc<Mutex<ApprovalHub>>,
    sockets: Arc<Mutex<HashMap<SocketId, mpsc::Sender<SocketCmd>>>>,
    listener_task: Mutex<Option<JoinHandle<()>>>,
    socket_guard: Mutex<Option<UnixSocketGuard>>,
}

#[allow(dead_code)]
impl ApprovalHubRuntime {
    /// Creates a new [`ApprovalHubRuntime`] rooted in `approvals_dir`.
    /// Does not bind `hub.sock` or perform disk writes until [`Self::start`] or [`Self::prepare_launch_args`].
    #[must_use]
    pub fn new(approvals_dir: PathBuf) -> Arc<Self> {
        let adapters: Vec<Arc<dyn ApprovalAdapter>> = approval_adapters();
        let options = HubOptions {
            process_owner: Some(Arc::new(RealProcessOwnerHost::new())),
            relay: Some(codinghub_relay_command()),
            ..Default::default()
        };
        let hub = ApprovalHub::new(approvals_dir.clone(), adapters, options);
        Arc::new(Self {
            approvals_dir,
            hub: Arc::new(Mutex::new(hub)),
            sockets: Arc::new(Mutex::new(HashMap::new())),
            listener_task: Mutex::new(None),
            socket_guard: Mutex::new(None),
        })
    }

    /// Returns the underlying `ApprovalHub` mutex (for upcoming `ovis-session-core` integration).
    #[must_use]
    pub fn hub(&self) -> Arc<Mutex<ApprovalHub>> {
        Arc::clone(&self.hub)
    }

    /// Returns the isolated approvals directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.approvals_dir
    }

    /// Returns the `hub.sock` address.
    #[must_use]
    pub fn address(&self) -> String {
        self.hub
            .lock()
            .map(|h| h.address().to_string())
            .unwrap_or_default()
    }

    /// Creates `approvals_dir` (`0o700`), binds `hub.sock` (`0o600`, refusing symlinks),
    /// resumes any live launches from `launches.json`, and spawns the async accept loop.
    pub fn start(self: &Arc<Self>) -> Result<()> {
        ensure_private_dir(&self.approvals_dir)?;
        let sock_path = PathBuf::from(self.address());

        // Resume persisted launches (checks live process birth via RealProcessOwnerHost)
        // and mark listening BEFORE binding hub.sock so later launch_args() never unlinks it.
        if let Ok(mut hub) = self.hub.lock() {
            hub.resume();
            hub.ensure_listening()
                .map_err(|e| anyhow::anyhow!("approval hub listen prep failed: {e}"))?;
        }

        let (listener, guard) = bind_unix_socket_safely(&sock_path)
            .with_context(|| format!("failed to bind approvals hub.sock at {}", sock_path.display()))?;

        if let Ok(mut g) = self.socket_guard.lock() {
            *g = Some(guard);
        }

        let runtime = Arc::clone(self);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _peer)) = listener.accept().await else {
                    break;
                };
                let maybe_sid = runtime
                    .hub
                    .lock()
                    .ok()
                    .and_then(|mut h| h.accept_connection());
                let Some(sid) = maybe_sid else {
                    drop(stream);
                    continue;
                };
                runtime.spawn_connection(sid, stream);
            }
        });

        if let Ok(mut t) = self.listener_task.lock() {
            if let Some(prev) = t.replace(handle) {
                prev.abort();
            }
        }
        Ok(())
    }

    fn spawn_connection(self: &Arc<Self>, sid: SocketId, stream: UnixStream) {
        let (mut reader, mut writer) = stream.into_split();
        let (tx, mut rx) = mpsc::channel::<SocketCmd>(16);

        if let Ok(mut map) = self.sockets.lock() {
            map.insert(sid, tx);
        }

        // Writer task executes WriteAndClose / Destroy commands from ApprovalHub.
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    SocketCmd::WriteAndClose(payload) => {
                        let _ = writer.write_all(payload.as_bytes()).await;
                        let _ = writer.flush().await;
                        let _ = writer.shutdown().await;
                        break;
                    }
                    SocketCmd::Destroy => {
                        let _ = writer.shutdown().await;
                        break;
                    }
                }
            }
        });

        // Reader task feeds incoming bytes into ApprovalHub and executes returned SocketActions.
        let runtime = Arc::clone(self);
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let mut got_first_chunk = false;
            loop {
                let read_res = if !got_first_chunk {
                    match tokio::time::timeout(
                        Duration::from_millis(INITIAL_TIMEOUT_MS),
                        reader.read(&mut buf),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => {
                            let actions = runtime
                                .hub
                                .lock()
                                .map(|mut h| h.on_socket_initial_timeout(sid))
                                .unwrap_or_default();
                            runtime.execute_actions(actions);
                            break;
                        }
                    }
                } else {
                    reader.read(&mut buf).await
                };

                match read_res {
                    Ok(0) | Err(_) => {
                        let actions = runtime
                            .hub
                            .lock()
                            .map(|mut h| h.on_socket_close(sid))
                            .unwrap_or_default();
                        runtime.execute_actions(actions);
                        break;
                    }
                    Ok(n) => {
                        got_first_chunk = true;
                        let actions = runtime
                            .hub
                            .lock()
                            .map(|mut h| h.on_socket_data(sid, &buf[..n]))
                            .unwrap_or_default();
                        let closed = actions.iter().any(|a| {
                            matches!(
                                a,
                                SocketAction::WriteAndClose { socket_id, .. }
                                    | SocketAction::Destroy { socket_id }
                                    if *socket_id == sid
                            )
                        });
                        runtime.execute_actions(actions);
                        if closed {
                            break;
                        }
                    }
                }
            }
            if let Ok(mut map) = runtime.sockets.lock() {
                map.remove(&sid);
            }
        });
    }

    /// Executes transport side-effects returned by [`ApprovalHub`].
    pub fn execute_actions(self: &Arc<Self>, actions: Vec<SocketAction>) {
        for action in actions {
            match action {
                SocketAction::WriteAndClose { socket_id, payload } => {
                    let tx = self.sockets.lock().ok().and_then(|mut m| m.remove(&socket_id));
                    if let Some(tx) = tx {
                        let _ = tx.try_send(SocketCmd::WriteAndClose(payload));
                    }
                }
                SocketAction::Destroy { socket_id } => {
                    let tx = self.sockets.lock().ok().and_then(|mut m| m.remove(&socket_id));
                    if let Some(tx) = tx {
                        let _ = tx.try_send(SocketCmd::Destroy);
                    }
                }
                SocketAction::StartPendingTimer {
                    pane_id,
                    id,
                    timeout_ms,
                } => {
                    let runtime = Arc::clone(self);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                        let actions = runtime
                            .hub
                            .lock()
                            .map(|mut h| h.on_pending_timeout(&pane_id, &id))
                            .unwrap_or_default();
                        runtime.execute_actions(actions);
                    });
                }
            }
        }
    }

    /// Injects hook arguments for an agent launch pointing into this runtime's `approvals_dir`
    /// (`hub.sock` + `<key>.key` + adapter hook settings).
    pub fn prepare_launch_args(
        &self,
        kind: &str,
        pane_id: &str,
        args: Option<&[String]>,
        version: Option<&str>,
        cwd: Option<&Path>,
    ) -> Option<Vec<String>> {
        let _ = ensure_private_dir(&self.approvals_dir);
        let mut hub = self.hub.lock().ok()?;
        let _ = hub.ensure_listening();
        hub.launch_args(kind, pane_id, args, version, cwd)
    }

    /// Returns all currently held approvals for `pane_id`.
    #[must_use]
    pub fn held(&self, pane_id: &str) -> Vec<HeldApproval> {
        self.hub
            .lock()
            .map(|h| h.held(pane_id))
            .unwrap_or_default()
    }

    /// Answers a bound approval card and executes any resulting socket writes.
    pub fn answer(
        self: &Arc<Self>,
        pane_id: &str,
        dialog: &ApprovalDialog,
        id: &str,
        decision: ApprovalDecision,
    ) -> bool {
        let (ok, actions) = self
            .hub
            .lock()
            .map(|mut h| h.answer(pane_id, dialog, id, decision))
            .unwrap_or((false, Vec::new()));
        self.execute_actions(actions);
        ok
    }

    /// Answers a bound held question and executes any resulting socket writes.
    pub fn answer_question(
        self: &Arc<Self>,
        pane_id: &str,
        dialog: &ApprovalDialog,
        id: &str,
        answer: &str,
    ) -> bool {
        let (ok, actions) = self
            .hub
            .lock()
            .map(|mut h| h.answer_question(pane_id, dialog, id, answer))
            .unwrap_or((false, Vec::new()));
        self.execute_actions(actions);
        ok
    }

    /// Rebinds launches and held approvals when a pane moves.
    pub fn rebind(self: &Arc<Self>, from: &str, to: &str) {
        let actions = self
            .hub
            .lock()
            .map(|mut h| h.rebind(from, to))
            .unwrap_or_default();
        self.execute_actions(actions);
    }

    /// Forgets `pane_id`, releasing held approvals and dropping launch keys.
    pub fn forget(self: &Arc<Self>, pane_id: &str) {
        let actions = self
            .hub
            .lock()
            .map(|mut h| h.forget(pane_id))
            .unwrap_or_default();
        self.execute_actions(actions);
    }

    /// Stops the `hub.sock` listener, settles all pending sockets, and removes `hub.sock`.
    pub fn stop(self: &Arc<Self>) {
        if let Ok(mut t) = self.listener_task.lock() {
            if let Some(handle) = t.take() {
                handle.abort();
            }
        }
        let actions = self
            .hub
            .lock()
            .map(|mut h| h.stop())
            .unwrap_or_default();
        self.execute_actions(actions);
        if let Ok(mut g) = self.socket_guard.lock() {
            let _ = g.take();
        }
    }
}

/// Async `codex.sock` connection driver wrapping [`CodexServers`].
#[allow(dead_code)]
pub struct CodexServersRuntime {
    codex_dir: PathBuf,
    servers: Arc<Mutex<CodexServers>>,
    approvals: Arc<ApprovalHubRuntime>,
    drivers: Arc<Mutex<HashMap<String, (JoinHandle<()>, Arc<Notify>)>>>,
}

#[allow(dead_code)]
impl CodexServersRuntime {
    /// Creates a new [`CodexServersRuntime`] storing per-launch `codex.sock` folders under
    /// `approvals_dir/codex`.
    #[must_use]
    pub fn new(approvals: Arc<ApprovalHubRuntime>) -> Arc<Self> {
        let codex_dir = approvals.dir().join("codex");
        let options = CodexServersOptions {
            tmp: Some(codex_dir.clone()),
            ..Default::default()
        };
        Arc::new(Self {
            codex_dir,
            servers: Arc::new(Mutex::new(CodexServers::new(options))),
            approvals,
            drivers: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Returns the underlying `CodexServers` mutex (for upcoming `ovis-session-core` integration).
    #[must_use]
    pub fn servers(&self) -> Arc<Mutex<CodexServers>> {
        Arc::clone(&self.servers)
    }

    /// Prepares a per-pane Codex app-server launcher script inside `approvals_dir/codex`
    /// and spawns the background poller + `codex.sock` NDJSON driver.
    pub fn launch(
        self: &Arc<Self>,
        pane_id: &str,
        args: Option<&[String]>,
        version: Option<&str>,
    ) -> Option<PathBuf> {
        let _ = ensure_private_dir(self.approvals.dir());
        let _ = ensure_private_dir(&self.codex_dir);
        let program = {
            let mut servers = self.servers.lock().ok()?;
            let mut hub = self.approvals.hub.lock().ok()?;
            servers.launch(pane_id, args, version, &mut hub)?
        };
        self.spawn_socket_driver(pane_id.to_string(), false);
        Some(program)
    }

    /// Attaches directly to an already-prepared pane's `codex.sock` (used for testing or recovery).
    pub fn attach_existing(self: &Arc<Self>, pane_id: &str) -> bool {
        let attached = self
            .servers
            .lock()
            .map(|mut s| s.attach_connection(pane_id))
            .unwrap_or(false);
        if attached {
            self.spawn_socket_driver(pane_id.to_string(), true);
        }
        attached
    }

    fn spawn_socket_driver(self: &Arc<Self>, pane_id: String, already_attached: bool) {
        let notify = Arc::new(Notify::new());
        let notify_for_task = Arc::clone(&notify);
        let runtime = Arc::clone(self);
        let pane_key = pane_id.clone();

        let handle = tokio::spawn(async move {
            if !already_attached {
                let connect_ms = runtime
                    .servers
                    .lock()
                    .map(|s| s.connect_ms())
                    .unwrap_or(15_000);
                let deadline = tokio::time::Instant::now() + Duration::from_millis(connect_ms);
                let mut attached = false;
                while tokio::time::Instant::now() < deadline {
                    if runtime
                        .servers
                        .lock()
                        .map(|mut s| s.poll_socket(&pane_id))
                        .unwrap_or(false)
                    {
                        attached = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                if !attached {
                    if let Ok(mut s) = runtime.servers.lock() {
                        s.on_connect_timeout(&pane_id);
                    }
                    return;
                }
            }

            let Some(socket_path) = runtime
                .servers
                .lock()
                .ok()
                .and_then(|s| s.connection(&pane_id).map(|c| c.socket_path().to_string()))
            else {
                return;
            };

            let Ok(stream) = UnixStream::connect(&socket_path).await else {
                if let (Ok(mut s), Ok(mut h)) =
                    (runtime.servers.lock(), runtime.approvals.hub.lock())
                {
                    if let Some(conn) = s.connection_mut(&pane_id) {
                        conn.close(&mut h);
                    }
                }
                return;
            };

            let (reader_half, mut writer_half) = stream.into_split();
            let mut lines = TokioBufReader::new(reader_half).lines();

            // Flush initial outbound frames (e.g. `initialize`).
            if !runtime.flush_outbound(&pane_id, &mut writer_half).await {
                return;
            }

            loop {
                tokio::select! {
                    _ = notify_for_task.notified() => {
                        if !runtime.flush_outbound(&pane_id, &mut writer_half).await {
                            break;
                        }
                    }
                    line_res = lines.next_line() => {
                        match line_res {
                            Ok(Some(line)) => {
                                let payload = format!("{line}\n");
                                if let (Ok(mut s), Ok(mut h)) =
                                    (runtime.servers.lock(), runtime.approvals.hub.lock())
                                {
                                    if let Some(conn) = s.connection_mut(&pane_id) {
                                        conn.receive(&payload, &mut h);
                                    }
                                }
                                if !runtime.flush_outbound(&pane_id, &mut writer_half).await {
                                    break;
                                }
                            }
                            Ok(None) | Err(_) => {
                                if let (Ok(mut s), Ok(mut h)) =
                                    (runtime.servers.lock(), runtime.approvals.hub.lock())
                                {
                                    if let Some(conn) = s.connection_mut(&pane_id) {
                                        conn.close(&mut h);
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
            }
        });

        if let Ok(mut map) = self.drivers.lock() {
            if let Some((prev, _)) = map.insert(pane_key, (handle, notify)) {
                prev.abort();
            }
        }
    }

    async fn flush_outbound(
        &self,
        pane_id: &str,
        writer: &mut tokio::net::unix::OwnedWriteHalf,
    ) -> bool {
        let frames = self
            .servers
            .lock()
            .ok()
            .and_then(|mut s| s.connection_mut(pane_id).map(|c| c.take_outbound()))
            .unwrap_or_default();
        for frame in frames {
            let Ok(mut text) = serde_json::to_string(&frame) else {
                continue;
            };
            text.push('\n');
            if writer.write_all(text.as_bytes()).await.is_err() {
                return false;
            }
        }
        writer.flush().await.is_ok()
    }

    fn wake_driver(&self, pane_id: &str) {
        if let Ok(map) = self.drivers.lock() {
            if let Some((_, notify)) = map.get(pane_id) {
                notify.notify_one();
            }
        }
    }

    #[must_use]
    pub fn status(&self, pane_id: &str) -> Option<ServedStatus> {
        self.servers.lock().ok()?.status(pane_id)
    }

    #[must_use]
    pub fn questions(&self, pane_id: &str) -> Vec<CodexAsk> {
        self.servers
            .lock()
            .map(|s| s.questions(pane_id))
            .unwrap_or_default()
    }

    pub fn answer_question(
        &self,
        pane_id: &str,
        key: &str,
        answers: &IndexMap<String, UserInputAnswer>,
    ) -> bool {
        let ok = self
            .servers
            .lock()
            .map(|mut s| s.answer_question(pane_id, key, answers))
            .unwrap_or(false);
        if ok {
            self.wake_driver(pane_id);
        }
        ok
    }

    pub fn follow_thread(&self, pane_id: &str, thread_id: &str) {
        if let Ok(mut s) = self.servers.lock() {
            s.follow_thread(pane_id, thread_id);
        }
        self.wake_driver(pane_id);
    }

    pub fn rebind(&self, from: &str, to: &str) {
        if let (Ok(mut s), Ok(mut h)) = (self.servers.lock(), self.approvals.hub.lock()) {
            s.rebind(from, to, &mut h);
        }
        if let Ok(mut map) = self.drivers.lock() {
            if let Some(entry) = map.remove(from) {
                map.insert(to.to_string(), entry);
            }
        }
    }

    pub fn forget(&self, pane_id: &str) {
        if let Ok(mut map) = self.drivers.lock() {
            if let Some((handle, _)) = map.remove(pane_id) {
                handle.abort();
            }
        }
        if let (Ok(mut s), Ok(mut h)) = (self.servers.lock(), self.approvals.hub.lock()) {
            s.forget(pane_id, &mut h);
        }
    }

    pub fn stop(&self) {
        if let Ok(mut map) = self.drivers.lock() {
            for (_, (handle, _)) in map.drain() {
                handle.abort();
            }
        }
        if let (Ok(mut s), Ok(mut h)) = (self.servers.lock(), self.approvals.hub.lock()) {
            s.stop(&mut h);
        }
    }
}

/// Standalone hook relay mode: `codinghub-ovisd approval-hook --socket <path> --launch-file <path>`.
///
/// Reads the hook JSON event from stdin (bounded by `EVENT_MAX`), seals it with the per-launch key
/// in `--launch-file`, sends it over `--socket` (`hub.sock`), unseals the answer line, and prints
/// the raw JSON decision to stdout. Always exits 0 on transport failures so agent hooks degrade
/// cleanly to interactive terminal prompts (matching upstream `relay.ts`).
pub fn run_approval_hook_relay(args: &[String]) -> i32 {
    let Some(opts) = relay_options(args) else {
        return 0;
    };
    let Ok(key_raw) = fs::read_to_string(&opts.launch_file) else {
        return 0;
    };
    let key = key_raw.trim();
    if key.is_empty() {
        return 0;
    }

    let mut event_buf = Vec::new();
    let mut stdin_limited = std::io::stdin().take((EVENT_MAX + 1) as u64);
    if stdin_limited.read_to_end(&mut event_buf).is_err() || event_buf.len() > EVENT_MAX {
        return 0;
    }
    let Ok(event_str) = String::from_utf8(event_buf) else {
        return 0;
    };
    let Ok(nonce) = new_nonce() else {
        return 0;
    };
    let pid = Some(u64::from(std::process::id()));
    let Ok(line) = format_request_line(key, &nonce, &event_str, pid) else {
        return 0;
    };

    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&opts.socket) else {
        return 0;
    };
    if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
        return 0;
    }

    let mut reader = BufReader::new(stream.take(LINE_MAX as u64));
    let mut reply_line = String::new();
    if reader.read_line(&mut reply_line).is_err() || reply_line.trim().is_empty() {
        return 0;
    }
    let Some(obj) = line_object(reply_line.trim()) else {
        return 0;
    };
    let Some(sealed) = obj.get("sealed").and_then(|v| v.as_str()) else {
        return 0;
    };
    if let Some(plain) = unseal_str(key, RelaySide::Answer, &nonce, sealed, None) {
        let _ = std::io::stdout().write_all(plain.as_bytes());
        let _ = std::io::stdout().flush();
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn hub_sock_receives_sealed_request_and_returns_sealed_answer() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let approvals_dir = tmp.path().join("approvals");
        let runtime = ApprovalHubRuntime::new(approvals_dir.clone());
        runtime.start().expect("start hub.sock");

        let sock_path = PathBuf::from(runtime.address());
        assert!(sock_path.exists(), "hub.sock should exist");
        #[cfg(unix)]
        {
            let mode = fs::metadata(&sock_path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "hub.sock must be 0600");
        }

        // Prepare Claude launch args pointing to our isolated approvals_dir.
        let hooked = runtime
            .prepare_launch_args(
                "claude",
                "pane-1",
                Some(&["--model".to_string(), "opus".to_string()]),
                Some("2.1.300"),
                Some(tmp.path()),
            )
            .expect("claude hooked args");
        assert!(
            hooked.iter().any(|a| a == "--settings"),
            "expected --settings in hooked args: {hooked:?}"
        );

        // Locate the generated .key file inside approvals_dir.
        let key_path = fs::read_dir(&approvals_dir)
            .expect("read dir")
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("key"))
            .expect("generated .key file");
        let key = fs::read_to_string(&key_path).expect("read key");
        let key = key.trim().to_string();

        // Connect as a hook client and send a sealed Claude PermissionRequest.
        let nonce = new_nonce().expect("nonce");
        let event = serde_json::json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash",
            "tool_input": { "command": "git status", "description": "Check repo" }
        })
        .to_string();
        let req_line = format_request_line(&key, &nonce, &event, Some(u64::from(std::process::id())))
            .expect("format request");

        let mut client = UnixStream::connect(&sock_path).await.expect("connect hub.sock");
        client.write_all(req_line.as_bytes()).await.expect("write");
        client.flush().await.expect("flush");

        // Wait until ApprovalHub holds the approval.
        let mut held = Vec::new();
        for _ in 0..40 {
            held = runtime.held("pane-1");
            if !held.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(held.len(), 1, "expected 1 held approval, got {held:?}");
        assert_eq!(held[0].command, "git status");

        // Answer via runtime.answer() and verify the client receives the sealed allow response.
        let dialog = ApprovalDialog::new(Some("git status".to_string()));
        assert!(
            runtime.answer("pane-1", &dialog, &held[0].id, ApprovalDecision::Allow),
            "answer should succeed"
        );

        let mut reader = TokioBufReader::new(client);
        let mut reply = String::new();
        reader.read_line(&mut reply).await.expect("read reply");
        let obj = line_object(reply.trim()).expect("reply json");
        let sealed = obj
            .get("sealed")
            .and_then(|v| v.as_str())
            .expect("sealed field");
        let plain =
            unseal_str(&key, RelaySide::Answer, &nonce, sealed, None).expect("unseal answer");
        let answer_val: serde_json::Value = serde_json::from_str(&plain).expect("json answer");
        assert_eq!(
            answer_val["hookSpecificOutput"]["decision"]["behavior"],
            "allow"
        );

        runtime.stop();
        assert!(!sock_path.exists(), "hub.sock should be removed on stop");
    }

    #[tokio::test]
    async fn codex_sock_driver_connects_and_sends_initialize_frame() {
        let tmp = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).expect("chmod tmp");
        let approvals_dir = tmp.path().join("approvals");
        let approvals = ApprovalHubRuntime::new(approvals_dir.clone());
        let codex = CodexServersRuntime::new(Arc::clone(&approvals));

        // Create a Codex launch folder and script inside approvals_dir/codex.
        let program = codex
            .launch("pane-c", Some(&[]), Some("0.170.0"))
            .expect("codex launcher script");
        let launch_dir = program.parent().expect("launch dir");
        let sock_path = launch_dir.join(ovis_approvals_codex::SOCKET_NAME);

        // Bind a fake codex app-server listener at codex.sock.
        let listener = UnixListener::bind(&sock_path).expect("bind codex.sock");
        #[cfg(unix)]
        {
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).expect("chmod");
        }

        // Wait for CodexServersRuntime's poller to connect and send JSON-RPC `initialize`.
        let (stream, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("accept timeout")
            .expect("accept");
        let mut reader = TokioBufReader::new(stream);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .expect("read timeout")
            .expect("read line");
        let msg: serde_json::Value = serde_json::from_str(line.trim()).expect("json-rpc");
        assert_eq!(msg["method"], "initialize");

        codex.stop();
        approvals.stop();
    }

    #[test]
    fn approval_hook_relay_exits_zero_on_missing_args_or_launch_file() {
        assert_eq!(run_approval_hook_relay(&[]), 0);
        assert_eq!(run_approval_hook_relay(&["--help".to_string()]), 0);

        let tmp = tempfile::tempdir().expect("tempdir");
        let args = vec![
            "--socket".to_string(),
            tmp.path().join("missing.sock").display().to_string(),
            "--launch-file".to_string(),
            tmp.path().join("missing.key").display().to_string(),
        ];
        assert_eq!(run_approval_hook_relay(&args), 0);
    }
}
