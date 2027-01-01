//! Multi-pane Codex app-server launch and lifecycle manager
//! (1:1 port of `class CodexServers` and its `served*` accessors in `server/approvals/codex.ts`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use ovis_approvals_ext::codex_status::{CodexAsk, ServedStatus};
use ovis_approvals_hub::{ApprovalHub, HubClock, SystemClock};

use crate::connection::{
    CodexCallbacks, CodexConnection, DoneQuestion, NoopCodexCallbacks, TurnEnd, UserInputAnswer,
};
use crate::fs_checks::{private_folder_with_fs, server_socket_with_fs, CodexFs, OsCodexFs};
use crate::protocol::{
    is_plain_path, launcher_script, outside_version_warning, parse_version, server_args,
    supports_codex_server, CONNECT_MS, DONE_MS, LAUNCH_PREFIX, SOCKET_NAME,
};

/// Configuration options for [`CodexServers`].
pub struct CodexServersOptions {
    /// Custom base temp directory for launch folders (defaults to `fs.temp_dir()`).
    pub tmp: Option<PathBuf>,
    /// Timeout (ms) while waiting for the server socket to appear (defaults to [`CONNECT_MS`]).
    pub connect_ms: u64,
    /// Injectable filesystem implementation (defaults to [`OsCodexFs`]).
    pub fs: Arc<dyn CodexFs>,
    /// Injectable clock for answered-question TTLs (defaults to [`SystemClock`]).
    pub clock: Arc<dyn HubClock>,
    /// Callbacks for status changes, conversation deltas, and outside-version warnings.
    pub callbacks: Arc<dyn CodexCallbacks>,
}

impl Default for CodexServersOptions {
    fn default() -> Self {
        Self {
            tmp: None,
            connect_ms: CONNECT_MS,
            fs: Arc::new(OsCodexFs),
            clock: Arc::new(SystemClock),
            callbacks: Arc::new(NoopCodexCallbacks),
        }
    }
}

struct ServedPane {
    dir: PathBuf,
    socket: PathBuf,
    waiting: bool,
    connection: Option<CodexConnection>,
    done: Arc<Mutex<Vec<DoneQuestion>>>,
}

/// Manages Codex app-server launches and their [`CodexConnection`] state machines per pane.
pub struct CodexServers {
    panes: HashMap<String, ServedPane>,
    told_outside: HashSet<String>,
    stopped: bool,
    options: CodexServersOptions,
}

impl CodexServers {
    /// Creates a new [`CodexServers`] manager with `options`.
    #[must_use]
    pub fn new(options: CodexServersOptions) -> Self {
        Self {
            panes: HashMap::new(),
            told_outside: HashSet::new(),
            stopped: false,
            options,
        }
    }

    /// Creates a [`CodexServers`] manager using default OS filesystem, system clock, and no-op callbacks.
    #[must_use]
    pub fn with_defaults() -> Self {
        Self::new(CodexServersOptions::default())
    }

    /// Returns the configured socket wait timeout in milliseconds.
    #[must_use]
    pub fn connect_ms(&self) -> u64 {
        self.options.connect_ms
    }

    fn tell_outside(&mut self, version: &str) {
        if self.told_outside.insert(version.to_owned()) {
            let msg = outside_version_warning(version);
            self.options.callbacks.on_outside_version(version, &msg);
        }
    }

    /// Writes a per-launch POSIX launcher script for `pane_id` when `version` is within the
    /// measured range and `args` are supported; returns the launcher path or `None`.
    pub fn launch(
        &mut self,
        pane_id: &str,
        args: Option<&[String]>,
        version: Option<&str>,
        hub: &mut ApprovalHub,
    ) -> Option<PathBuf> {
        self.forget(pane_id, hub);
        let ver = version?;
        if self.stopped {
            return None;
        }
        if !supports_codex_server(ver) {
            let label = parse_version(ver).unwrap_or_else(|| ver.to_owned());
            self.tell_outside(&label);
            return None;
        }
        let raw_args = args.unwrap_or(&[]);
        let split = server_args(raw_args)?;
        let base_tmp = self
            .options
            .tmp
            .clone()
            .unwrap_or_else(|| self.options.fs.temp_dir());
        let tmp = private_folder_with_fs(&base_tmp, &*self.options.fs)?;
        let dir = self.options.fs.mkdtemp(&tmp, LAUNCH_PREFIX).ok()?;
        let socket = dir.join(SOCKET_NAME);
        let program = dir.join("launch");

        let socket_str = socket.to_str();
        let dir_str = dir.to_str();
        let write_ok = match (dir_str, socket_str) {
            (Some(d), Some(s)) if is_plain_path(s) => {
                launcher_script(d, &split.server, &split.tui, raw_args)
                    .ok()
                    .and_then(|script| self.options.fs.write_file(&program, &script, 0o700).ok())
                    .is_some()
            }
            _ => false,
        };
        if !write_ok {
            let _ = self.options.fs.remove_dir_all(&dir);
            return None;
        }

        self.panes.insert(
            pane_id.to_owned(),
            ServedPane {
                dir,
                socket,
                waiting: true,
                connection: None,
                done: Arc::new(Mutex::new(Vec::new())),
            },
        );
        Some(program)
    }

    /// Polls whether the launched socket for `pane_id` is now a valid [`server_socket_with_fs`]
    /// owned by this account; if so, attaches a [`CodexConnection`] and calls `on_open()`.
    pub fn poll_socket(&mut self, pane_id: &str) -> bool {
        let should_attach = self.panes.get(pane_id).is_some_and(|served| {
            served.waiting
                && served.connection.is_none()
                && server_socket_with_fs(&served.socket, &*self.options.fs)
        });
        if !should_attach {
            return false;
        }
        self.attach_connection(pane_id)
    }

    /// Attaches a [`CodexConnection`] to a launched pane (stopping its socket wait) and calls `on_open()`.
    /// Useful for deterministic sans-IO tests and custom transport drivers.
    pub fn attach_connection(&mut self, pane_id: &str) -> bool {
        let Some(served) = self.panes.get_mut(pane_id) else {
            return false;
        };
        if served.connection.is_some() {
            return false;
        }
        served.waiting = false;
        let mut conn = CodexConnection::new(
            served.socket.to_string_lossy().into_owned(),
            pane_id,
            Arc::clone(&served.done),
            Arc::clone(&self.options.callbacks),
            Arc::clone(&self.options.clock),
        );
        conn.on_open();
        served.connection = Some(conn);
        true
    }

    /// Stops waiting for the socket of `pane_id` (e.g. when `CONNECT_MS` elapses).
    pub fn on_connect_timeout(&mut self, pane_id: &str) {
        if let Some(served) = self.panes.get_mut(pane_id) {
            served.waiting = false;
        }
    }

    /// Moves a launch (and any active connection) from `from` to `to` (`CodexServers.rebind`).
    pub fn rebind(&mut self, from: &str, to: &str, hub: &mut ApprovalHub) {
        if from == to {
            return;
        }
        let Some(mut served) = self.panes.remove(from) else {
            return;
        };
        self.forget(to, hub);
        if let Some(ref mut conn) = served.connection {
            conn.move_to(to);
        }
        self.panes.insert(to.to_owned(), served);
    }

    /// Returns `true` if Ovis launched Codex on its own server in `pane_id`.
    #[must_use]
    pub fn launched_here(&self, pane_id: &str) -> bool {
        self.panes.contains_key(pane_id)
    }

    /// Alias matching `servesCommands(paneId)` in `server/approvals/codex.ts`.
    #[must_use]
    pub fn serves_commands(&self, pane_id: &str) -> bool {
        self.launched_here(pane_id)
    }

    /// Returns the active (non-closed) connection for `pane_id`, if any.
    #[must_use]
    pub fn connection(&self, pane_id: &str) -> Option<&CodexConnection> {
        let conn = self.panes.get(pane_id)?.connection.as_ref()?;
        (!conn.is_closed()).then_some(conn)
    }

    /// Returns a mutable reference to the active (non-closed) connection for `pane_id`, if any.
    pub fn connection_mut(&mut self, pane_id: &str) -> Option<&mut CodexConnection> {
        let conn = self.panes.get_mut(pane_id)?.connection.as_mut()?;
        (!conn.is_closed()).then_some(conn)
    }

    fn matches_launch_argv(served: &ServedPane, argv: &[String]) -> bool {
        let expected = format!("unix://{}", served.socket.to_string_lossy());
        argv.windows(2)
            .any(|pair| pair[0] == "--remote" && pair[1] == expected)
    }

    /// Returns the active connection for `pane_id` only if `argv` matches that launch's `--remote` socket.
    #[must_use]
    pub fn launch_of(&self, pane_id: &str, argv: &[String]) -> Option<&CodexConnection> {
        let served = self.panes.get(pane_id)?;
        let conn = served.connection.as_ref()?;
        if conn.is_closed() || !Self::matches_launch_argv(served, argv) {
            return None;
        }
        Some(conn)
    }

    /// Mutable counterpart to [`Self::launch_of`].
    pub fn launch_of_mut(
        &mut self,
        pane_id: &str,
        argv: &[String],
    ) -> Option<&mut CodexConnection> {
        let served = self.panes.get_mut(pane_id)?;
        if !Self::matches_launch_argv(served, argv) {
            return None;
        }
        let conn = served.connection.as_mut()?;
        (!conn.is_closed()).then_some(conn)
    }

    /// Returns the target thread ID if `pane_id` + `argv` identify a steerable launch (`steerTarget`).
    #[must_use]
    pub fn steer_target_thread(&self, pane_id: &str, argv: &[String]) -> Option<String> {
        let conn = self.launch_of(pane_id, argv)?;
        conn.status().map(|s| s.thread_id)
    }

    /// Returns the last turn end state for `pane_id` (`servedTurnEnd`).
    #[must_use]
    pub fn turn_end(&self, pane_id: &str) -> Option<TurnEnd> {
        self.connection(pane_id)?.turn_end()
    }

    /// Returns the served status for `pane_id` (`servedStatus`).
    #[must_use]
    pub fn status(&self, pane_id: &str) -> Option<ServedStatus> {
        self.connection(pane_id)?.status()
    }

    /// Returns currently open questions for `pane_id` (`servedQuestions`).
    #[must_use]
    pub fn questions(&self, pane_id: &str) -> Vec<CodexAsk> {
        self.connection(pane_id)
            .map(CodexConnection::questions)
            .unwrap_or_default()
    }

    /// Returns questions answered within the last [`DONE_MS`] for `pane_id` (`servedAnswered`),
    /// even if the connection has since dropped.
    #[must_use]
    pub fn answered(&self, pane_id: &str) -> Vec<CodexAsk> {
        let Some(served) = self.panes.get(pane_id) else {
            return Vec::new();
        };
        let now = self.options.clock.now_ms();
        match served.done.lock() {
            Ok(guard) => guard
                .iter()
                .filter(|d| now - d.at < DONE_MS)
                .map(|d| d.ask.clone())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Returns `true` if `pane_id`'s server is known to wait on no question (`servedWaitsOnNone`).
    #[must_use]
    pub fn waits_on_none(&self, pane_id: &str) -> bool {
        self.connection(pane_id)
            .is_some_and(CodexConnection::waits_on_none)
    }

    /// Answers an open question on `pane_id` (`answerServedQuestion`).
    pub fn answer_question(
        &mut self,
        pane_id: &str,
        key: &str,
        answers: &IndexMap<String, UserInputAnswer>,
    ) -> bool {
        self.connection_mut(pane_id)
            .is_some_and(|c| c.answer(key, answers))
    }

    /// Instructs `pane_id`'s connection to follow a transcript-bound thread (`followServedThread`).
    pub fn follow_thread(&mut self, pane_id: &str, thread_id: &str) {
        if let Some(conn) = self.connection_mut(pane_id) {
            conn.observe(thread_id);
        }
    }

    /// Forgets `pane_id` and closes its connection, releasing any held approvals (`CodexServers.forget`).
    pub fn forget(&mut self, pane_id: &str, hub: &mut ApprovalHub) {
        if let Some(mut served) = self.panes.remove(pane_id) {
            served.waiting = false;
            if let Some(ref mut conn) = served.connection {
                conn.close(hub);
            }
        }
    }

    /// Abandons a launch whose launcher `program` never ran: forgets `pane_id` if still on that
    /// launch folder, and removes the launch folder if it is under the configured private temp dir.
    pub fn abandon(&mut self, pane_id: &str, program: &Path, hub: &mut ApprovalHub) {
        let Some(dir) = program.parent() else {
            return;
        };
        if self.panes.get(pane_id).is_some_and(|s| s.dir == dir) {
            self.forget(pane_id, hub);
        }
        let name_ok = dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(LAUNCH_PREFIX));
        let base_tmp = self
            .options
            .tmp
            .clone()
            .unwrap_or_else(|| self.options.fs.temp_dir());
        let parent_ok = private_folder_with_fs(&base_tmp, &*self.options.fs)
            .is_some_and(|resolved| dir.parent() == Some(resolved.as_path()));
        if name_ok && parent_ok {
            let _ = self.options.fs.remove_dir_all(dir);
        }
    }

    /// Stops this manager, forgetting all panes and rejecting future launches.
    pub fn stop(&mut self, hub: &mut ApprovalHub) {
        self.stopped = true;
        let pane_ids: Vec<String> = self.panes.keys().cloned().collect();
        for pane_id in pane_ids {
            self.forget(&pane_id, hub);
        }
    }
}
