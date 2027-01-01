//! tmux terminal backend, ported from
//! `scripts/subcli/backends/tmux.mjs` (Stage 134 S1a).
//!
//! All tmux invocations are argv arrays through `tmux -L <socket>`
//! (never a shell). A custom socket name isolates test servers
//! completely from the host tmux.

use super::{
    CmdOutput, PaneLocator, PaneProbe, SpawnPaneRequest, TerminalBackend,
    clean_client_env, collect_forward_env, isolated_argv, run_command_timeout,
    tmux_socket_likely_exists, tmux_window_name, LEGACY_TMUX_SOCKET, SUBCLI_TMUX_SESSION,
};
use crate::error::SubcliResult;
use crate::jobs::{is_native_copy_job, opt_str};
use codinghub_rpc_types::subcli::{SubcliAttachInfoResult, SubcliJobMeta};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Pane width applied to every subcli window.
pub const PANE_WIDTH: usize = 200;
/// Pane height applied to every subcli pane.
pub const PANE_HEIGHT: usize = 40;

/// Height for `n` stacked panes (40 each + borders).
pub fn window_height(pane_count: usize) -> usize {
    let n = pane_count.max(1);
    PANE_HEIGHT * n + (n - 1)
}

/// Resolved tmux coordinates for one job meta.
#[derive(Debug, Clone, PartialEq)]
pub struct TmuxCoords {
    /// Socket name.
    pub socket: String,
    /// Session name.
    pub session: String,
    /// Window name.
    pub window: String,
    /// Pane id (`%N`) when recorded.
    pub pane_id: Option<String>,
    /// Legacy (pre-084) coordinate shape.
    pub legacy: bool,
}

/// Resolves job tmux coordinates (legacy `resolveJobTmuxMeta`):
/// explicit meta fields win, then `tmuxTarget`, then legacy socket
/// for old jobs, then the env/default socket. Never fails.
pub fn resolve_job_tmux_meta(
    project_root: &Path,
    meta: &SubcliJobMeta,
    env: &BTreeMap<String, String>,
) -> TmuxCoords {
    let raw_target = opt_str(&meta.tmux_target).unwrap_or("").trim();
    let (mut target_session, mut target_window) = (String::new(), String::new());
    if let Some(sep) = raw_target.find(':')
        && sep > 0 {
            target_session = raw_target[..sep].trim().to_string();
            target_window = raw_target[sep + 1..].trim().to_string();
        }
    let pane_id = opt_str(&meta.tmux_pane_id)
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with('%'));
    let explicit_socket = opt_str(&meta.tmux_socket)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let session = opt_str(&meta.tmux_session)
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if target_session.is_empty() {
                None
            } else {
                Some(target_session.clone())
            }
        })
        .unwrap_or_else(|| SUBCLI_TMUX_SESSION.to_string());
    let window = opt_str(&meta.tmux_window)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if target_window.is_empty() {
                None
            } else {
                Some(target_window.clone())
            }
        })
        .unwrap_or_else(|| tmux_window_name(project_root, &meta.parent_name));
    let legacy = pane_id.is_none()
        && opt_str(&meta.tmux_session).is_none()
        && opt_str(&meta.tmux_window).is_none();
    let socket = if !explicit_socket.is_empty() {
        explicit_socket
    } else if legacy {
        LEGACY_TMUX_SOCKET.to_string()
    } else {
        resolve_tmux_socket(env)
    };
    TmuxCoords {
        socket,
        session,
        window,
        pane_id,
        legacy,
    }
}

/// Socket resolution (`CODINGHUB_SUBCLI_TMUX_SOCKET` or `codinghub`).
pub fn resolve_tmux_socket(env: &BTreeMap<String, String>) -> String {
    env.get("CODINGHUB_SUBCLI_TMUX_SOCKET")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| super::DEFAULT_TMUX_SOCKET.to_string())
}

#[derive(Debug, Clone)]
struct PaneRow {
    pane_id: String,
    job: String,
    pane_pid: Option<i64>,
    dead: bool,
    window: String,
    window_id: String,
}

#[derive(Debug, Clone)]
struct WindowRow {
    window_id: String,
    name: String,
    pane_id: String,
    pane_pid: Option<i64>,
    pane_dead: bool,
}

const PANE_FORMAT: &str = "#{pane_id}\t#{@codinghub_job}\t#{pane_pid}\t#{pane_dead}\t#{window_name}\t#{window_id}";
const WINDOW_FORMAT: &str = "#{window_id}\t#{window_name}\t#{pane_id}\t#{pane_pid}\t#{pane_dead}";

fn parse_pane_line(line: &str) -> Option<PaneRow> {
    let mut parts = line.split('\t');
    let pane_id = parts.next()?.to_string();
    if !pane_id.starts_with('%') {
        return None;
    }
    let job = parts.next().unwrap_or("").to_string();
    let pane_pid = parts.next().and_then(|s| s.trim().parse::<i64>().ok());
    let dead = parts.next().map(|s| s.trim() == "1").unwrap_or(false);
    let window = parts.next().unwrap_or("").to_string();
    let window_id = parts.next().unwrap_or("").to_string();
    Some(PaneRow {
        pane_id,
        job,
        pane_pid: pane_pid.filter(|p| *p > 0),
        dead,
        window,
        window_id,
    })
}

/// tmux backend bound to one socket name.
#[derive(Debug, Clone)]
pub struct TmuxBackend {
    socket: String,
    env: BTreeMap<String, String>,
}

impl TmuxBackend {
    /// Creates a backend. `socket` wins over
    /// `CODINGHUB_SUBCLI_TMUX_SOCKET` from `env`, which wins over
    /// the default `codinghub` socket.
    pub fn new(socket: Option<&str>, env: &BTreeMap<String, String>) -> Self {
        let socket = socket
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| resolve_tmux_socket(env));
        Self {
            socket,
            env: env.clone(),
        }
    }

    /// Backend pinned to an explicit socket name (-L isolation).
    pub fn with_socket(socket: impl Into<String>, env: &BTreeMap<String, String>) -> Self {
        Self {
            socket: socket.into(),
            env: env.clone(),
        }
    }

    /// Socket name in use.
    pub fn socket_name(&self) -> &str {
        &self.socket
    }

    fn run_tmux(&self, args: &[String]) -> CmdOutput {
        let mut full: Vec<String> = vec!["-L".to_string(), self.socket.clone()];
        full.extend(args.iter().cloned());
        let client_env = clean_client_env(&self.env);
        run_command_timeout(
            Path::new("tmux"),
            &full,
            &client_env,
            None,
            Duration::from_secs(5),
        )
    }

    fn socket_exists(&self) -> bool {
        tmux_socket_likely_exists(&self.socket, &self.env)
    }

    fn has_session(&self, session: &str) -> bool {
        if !self.socket_exists() {
            return false;
        }
        self.run_tmux(&["has-session".to_string(), "-t".to_string(), session.to_string()])
            .status
            == Some(0)
    }

    fn list_panes(&self, session: &str) -> Vec<PaneRow> {
        if !self.socket_exists() {
            return Vec::new();
        }
        let res = self.run_tmux(&[
            "list-panes".to_string(),
            "-s".to_string(),
            "-t".to_string(),
            session.to_string(),
            "-F".to_string(),
            PANE_FORMAT.to_string(),
        ]);
        if res.status != Some(0) || res.stdout.is_empty() {
            return Vec::new();
        }
        res.stdout
            .lines()
            .filter_map(parse_pane_line)
            .collect()
    }

    fn list_panes_in_window(&self, target: &str) -> Vec<PaneRow> {
        if !self.socket_exists() {
            return Vec::new();
        }
        let res = self.run_tmux(&[
            "list-panes".to_string(),
            "-t".to_string(),
            target.to_string(),
            "-F".to_string(),
            PANE_FORMAT.to_string(),
        ]);
        if res.status != Some(0) || res.stdout.is_empty() {
            return Vec::new();
        }
        res.stdout
            .lines()
            .filter_map(parse_pane_line)
            .collect()
    }

    fn list_windows(&self, session: &str) -> Vec<WindowRow> {
        if !self.socket_exists() {
            return Vec::new();
        }
        let res = self.run_tmux(&[
            "list-windows".to_string(),
            "-t".to_string(),
            session.to_string(),
            "-F".to_string(),
            WINDOW_FORMAT.to_string(),
        ]);
        if res.status != Some(0) || res.stdout.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for line in res.stdout.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let mut parts = line.split('\t');
            let window_id = parts.next().unwrap_or("").to_string();
            let name = parts.next().unwrap_or("").to_string();
            let pane_id = parts.next().unwrap_or("").to_string();
            let pane_pid = parts
                .next()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .filter(|p| *p > 0);
            let pane_dead = parts.next().map(|s| s.trim() == "1").unwrap_or(false);
            out.push(WindowRow {
                window_id,
                name,
                pane_id,
                pane_pid,
                pane_dead,
            });
        }
        out
    }

    fn start_server_if_needed(&self) {
        if !self.socket_exists() {
            self.run_tmux(&[
                "-f".to_string(),
                "/dev/null".to_string(),
                "start-server".to_string(),
                ";".to_string(),
                "set-option".to_string(),
                "-s".to_string(),
                "exit-empty".to_string(),
                "off".to_string(),
            ]);
        }
    }

    fn coords_from_meta(&self, project_root: &Path, meta: &SubcliJobMeta) -> TmuxCoords {
        let mut coords = resolve_job_tmux_meta(project_root, meta, &self.env);
        // The backend's pinned socket wins when the meta carries no
        // explicit socket (test-isolated servers) — but a legacy
        // (no-coordinate) meta keeps the old `codinghub-subcli`
        // socket and is never rewritten to the new default.
        if !coords.legacy
            && opt_str(&meta.tmux_socket).map(|s| s.trim()).unwrap_or("").is_empty()
        {
            coords.socket = self.socket.clone();
        }
        coords
    }

    /// Coordinates from a locator (legacy `metaLikeFromLocator` +
    /// `resolveJobTmuxMeta`): `locator.target` (`session:window`)
    /// is parsed and honoured, and a locator without any explicit
    /// socket/session/window/pane coords falls back to the legacy
    /// socket.
    fn coords_from_locator(&self, locator: &PaneLocator) -> TmuxCoords {
        let root = locator
            .project_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        let mut target_session = String::new();
        let mut target_window = String::new();
        if let Some(target) = locator.target.as_deref()
            && let Some(sep) = target.find(':')
            && sep > 0
        {
            target_session = target[..sep].trim().to_string();
            let mut window_part = target[sep + 1..].trim();
            if let Some(paren) = window_part.rfind(" (") {
                window_part = window_part[..paren].trim_end();
            }
            target_window = window_part.to_string();
        }
        let pane_id = locator
            .pane_id
            .clone()
            .filter(|s| s.trim().starts_with('%'))
            .map(|s| s.trim().to_string());
        let socket_explicit = locator
            .socket
            .clone()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let session_explicit = locator
            .session
            .clone()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let window_explicit = locator
            .window
            .clone()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let legacy = pane_id.is_none()
            && session_explicit.is_none()
            && window_explicit.is_none();
        let socket = socket_explicit.unwrap_or_else(|| {
            if legacy {
                LEGACY_TMUX_SOCKET.to_string()
            } else {
                self.socket.clone()
            }
        });
        let session = session_explicit
            .filter(|s| !s.is_empty())
            .or(if target_session.is_empty() {
                None
            } else {
                Some(target_session)
            })
            .unwrap_or_else(|| SUBCLI_TMUX_SESSION.to_string());
        let window = window_explicit
            .filter(|s| !s.is_empty())
            .or(if target_window.is_empty() {
                None
            } else {
                Some(target_window)
            })
            .unwrap_or_else(|| {
                tmux_window_name(&root, locator.parent_name.as_deref().unwrap_or(""))
            });
        TmuxCoords {
            socket,
            session,
            window,
            pane_id,
            legacy,
        }
    }

    fn probe_coords(&self, coords: &TmuxCoords, job_id: &str) -> PaneProbe {
        let mut probe = PaneProbe {
            socket: Some(coords.socket.clone()),
            session: Some(coords.session.clone()),
            window_name: Some(coords.window.clone()),
            window: Some(coords.window.clone()),
            pane_id: coords.pane_id.clone(),
            ..PaneProbe::default()
        };
        if let Some(pane_id) = &coords.pane_id {
            // Probe through the coords socket even when this backend
            // is pinned elsewhere (meta coords are authoritative).
            let saved = self.socket.clone();
            let probe_backend = TmuxBackend {
                socket: coords.socket.clone(),
                env: self.env.clone(),
            };
            let _ = saved;
            let panes = probe_backend.list_panes(&coords.session);
            if let Some(hit) = panes.iter().find(|p| &p.pane_id == pane_id) {
                probe.matched = true;
                probe.pane_pid = hit.pane_pid;
                probe.pane_dead = Some(hit.dead);
                probe.job_option = Some(hit.job.clone());
                probe.window_id = Some(hit.window_id.clone());
                if !hit.window.is_empty() {
                    probe.window = Some(hit.window.clone());
                    probe.window_name = Some(hit.window.clone());
                }
                let job_matches = hit.job.is_empty() || job_id.is_empty() || hit.job == job_id;
                probe.alive = !hit.dead && job_matches;
            }
            return probe;
        }
        let wins = TmuxBackend {
            socket: coords.socket.clone(),
            env: self.env.clone(),
        }
        .list_windows(&coords.session);
        if let Some(win) = wins.iter().find(|w| w.name == coords.window) {
            probe.matched = true;
            probe.pane_pid = win.pane_pid;
            probe.pane_dead = Some(win.pane_dead);
            probe.window_id = Some(win.window_id.clone());
            probe.alive = !win.pane_dead;
        }
        probe
    }
}

impl TerminalBackend for TmuxBackend {
    fn backend_name(&self) -> &'static str {
        "tmux"
    }

    fn spawn_pane(&self, req: &SpawnPaneRequest) -> SubcliResult<PaneLocator> {
        let session = SUBCLI_TMUX_SESSION.to_string();
        // Legacy window naming: empty parent falls back to the job
        // id (tmux.mjs spawn), not a fixed "parent".
        let window_parent = if req.parent_name.trim().is_empty() {
            req.job_id.clone()
        } else {
            req.parent_name.clone()
        };
        let window = tmux_window_name(&req.project_root, &window_parent);
        let start_cwd = if req.cwd.as_os_str().is_empty() {
            req.project_root.clone()
        } else {
            req.cwd.clone()
        };
        let mut extra = req.env.clone();
        extra.insert("CODINGHUB_SUBCLI_JOB".to_string(), req.job_id.clone());
        extra.insert(
            "CODINGHUB_PROJECT_ROOT".to_string(),
            req.project_root.to_string_lossy().into_owned(),
        );
        extra.insert(
            "CODINGHUB_SUBCLI_TMUX_SOCKET".to_string(),
            self.socket.clone(),
        );
        let forward_env = collect_forward_env(&self.env, &extra);
        let isolated = isolated_argv(&forward_env, &req.argv);

        self.start_server_if_needed();

        let new_session = |backend: &TmuxBackend| {
            let mut args: Vec<String> = vec![
                "-f".to_string(),
                "/dev/null".to_string(),
                "new-session".to_string(),
                "-d".to_string(),
                "-P".to_string(),
                "-F".to_string(),
                "#{pane_id}".to_string(),
                "-s".to_string(),
                session.clone(),
                "-n".to_string(),
                window.clone(),
                "-x".to_string(),
                PANE_WIDTH.to_string(),
                "-y".to_string(),
                PANE_HEIGHT.to_string(),
                "-c".to_string(),
                start_cwd.to_string_lossy().into_owned(),
            ];
            args.extend(isolated.clone());
            backend.run_tmux(&args)
        };
        let new_window = |backend: &TmuxBackend| {
            let mut args: Vec<String> = vec![
                "new-window".to_string(),
                "-d".to_string(),
                "-P".to_string(),
                "-F".to_string(),
                "#{pane_id}".to_string(),
                "-t".to_string(),
                session.clone(),
                "-n".to_string(),
                window.clone(),
                "-c".to_string(),
                start_cwd.to_string_lossy().into_owned(),
            ];
            args.extend(isolated.clone());
            backend.run_tmux(&args)
        };

        let mut res: Option<CmdOutput> = None;
        for _attempt in 0..3 {
            if !self.has_session(&session) {
                res = Some(new_session(self));
                let r = res.as_ref().expect("res set");
                if r.status == Some(0) {
                    break;
                }
                if r.stderr.to_lowercase().contains("duplicate session") {
                    continue;
                }
                break;
            }
            let wins = self.list_windows(&session);
            let existing = wins.iter().find(|w| w.name == window).cloned();
            match existing {
                None => {
                    res = Some(new_window(self));
                    let r = res.as_ref().expect("res set");
                    if r.status == Some(0) {
                        break;
                    }
                    let err = r.stderr.to_lowercase();
                    if err.contains("can't find session")
                        || err.contains("session not found")
                        || err.contains("no such session")
                    {
                        continue;
                    }
                    break;
                }
                Some(win) => {
                    let target = if !win.window_id.is_empty() {
                        win.window_id.clone()
                    } else if win.pane_id.starts_with('%') {
                        win.pane_id.clone()
                    } else {
                        format!("{session}:{window}")
                    };
                    let panes_before = self.list_panes_in_window(&target);
                    let live = panes_before.iter().find(|p| !p.dead);
                    let target_pane = live
                        .map(|p| p.pane_id.clone())
                        .filter(|p| !p.is_empty())
                        .unwrap_or_else(|| {
                            if win.pane_id.starts_with('%') {
                                win.pane_id.clone()
                            } else {
                                String::new()
                            }
                        });
                    if target_pane.is_empty() {
                        res = Some(CmdOutput {
                            status: Some(1),
                            stdout: String::new(),
                            stderr: "no live pane to split".to_string(),
                        });
                        continue;
                    }
                    let next_count = panes_before.len() + 1;
                    let win_target = if !win.window_id.is_empty() {
                        win.window_id.clone()
                    } else {
                        target_pane.clone()
                    };
                    self.run_tmux(&[
                        "set-window-option".to_string(),
                        "-t".to_string(),
                        win_target.clone(),
                        "window-size".to_string(),
                        "manual".to_string(),
                    ]);
                    self.run_tmux(&[
                        "resize-window".to_string(),
                        "-t".to_string(),
                        win_target.clone(),
                        "-x".to_string(),
                        PANE_WIDTH.to_string(),
                        "-y".to_string(),
                        window_height(next_count).to_string(),
                    ]);
                    let mut args: Vec<String> = vec![
                        "split-window".to_string(),
                        "-v".to_string(),
                        "-d".to_string(),
                        "-P".to_string(),
                        "-F".to_string(),
                        "#{pane_id}".to_string(),
                        "-t".to_string(),
                        target_pane.clone(),
                        "-c".to_string(),
                        start_cwd.to_string_lossy().into_owned(),
                    ];
                    args.extend(isolated.clone());
                    res = Some(self.run_tmux(&args));
                    let r = res.as_ref().expect("res set");
                    if r.status == Some(0) {
                        break;
                    }
                    let err = r.stderr.to_lowercase();
                    if err.contains("can't find")
                        || err.contains("no such")
                        || err.contains("no live pane")
                    {
                        continue;
                    }
                    break;
                }
            }
        }

        let res = res.unwrap_or_default();
        if res.status != Some(0) {
            let detail = if !res.stderr.trim().is_empty() {
                res.stderr.trim().to_string()
            } else if !res.stdout.trim().is_empty() {
                res.stdout.trim().to_string()
            } else {
                format!("exit {:?}", res.status)
            };
            return Err(super::launch_failed(format!(
                "启动 subcli tmux pane 失败 ({} {}:{}): {detail}",
                self.socket, session, window
            )));
        }
        let pane_id = res
            .stdout
            .lines()
            .next()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let pane_id_opt = if pane_id.starts_with('%') && pane_id.len() > 1 {
            Some(pane_id.clone())
        } else {
            None
        };
        if let Some(pid) = &pane_id_opt {
            self.run_tmux(&[
                "set-option".to_string(),
                "-p".to_string(),
                "-t".to_string(),
                pid.clone(),
                "@codinghub_job".to_string(),
                req.job_id.clone(),
            ]);
            self.run_tmux(&[
                "set-option".to_string(),
                "-w".to_string(),
                "-t".to_string(),
                pid.clone(),
                "remain-on-exit".to_string(),
                "off".to_string(),
            ]);
            self.run_tmux(&[
                "set-option".to_string(),
                "-w".to_string(),
                "-t".to_string(),
                pid.clone(),
                "automatic-rename".to_string(),
                "off".to_string(),
            ]);
            self.run_tmux(&[
                "set-window-option".to_string(),
                "-t".to_string(),
                pid.clone(),
                "window-size".to_string(),
                "manual".to_string(),
            ]);
            let count = self.list_panes_in_window(pid).len().max(1);
            self.run_tmux(&[
                "resize-window".to_string(),
                "-t".to_string(),
                pid.clone(),
                "-x".to_string(),
                PANE_WIDTH.to_string(),
                "-y".to_string(),
                window_height(count).to_string(),
            ]);
            self.run_tmux(&[
                "select-layout".to_string(),
                "-t".to_string(),
                pid.clone(),
                "even-vertical".to_string(),
            ]);
        }
        let target = match &pane_id_opt {
            Some(pid) => format!("{session}:{window} ({pid})"),
            None => format!("{session}:{window}"),
        };
        Ok(PaneLocator {
            backend: "tmux".to_string(),
            socket: Some(self.socket.clone()),
            session: Some(session.clone()),
            window: Some(window.clone()),
            pane_id: pane_id_opt.clone(),
            target: Some(target.clone()),
            herdr_address: None,
            herdr_name: None,
            project_root: Some(req.project_root.clone()),
            parent_name: Some(req.parent_name.clone()),
            job_id: Some(req.job_id.clone()),
            cli: None,
            labels: req.labels.clone(),
        })
    }

    fn is_pane_alive(&self, locator: &PaneLocator) -> bool {
        if locator.cli.as_deref() == Some("native") {
            return false;
        }
        let coords = self.coords_from_locator(locator);
        self.probe_coords(&coords, locator.job_id.as_deref().unwrap_or(""))
            .alive
    }

    fn kill_pane(&self, locator: &PaneLocator) -> bool {
        let coords = self.coords_from_locator(locator);
        let probe = self.probe_coords(
            &coords,
            locator.job_id.as_deref().unwrap_or(""),
        );
        let job_id = locator.job_id.clone().unwrap_or_default();
        let belongs = job_id.is_empty()
            || probe
                .job_option
                .as_deref()
                .map(|j| j.is_empty() || j == job_id)
                .unwrap_or(true);
        let backend = TmuxBackend {
            socket: coords.socket.clone(),
            env: self.env.clone(),
        };
        if let Some(pid) = &coords.pane_id {
            if probe.matched && belongs {
                return backend
                    .run_tmux(&["kill-pane".to_string(), "-t".to_string(), pid.clone()])
                    .status
                    == Some(0);
            }
            return false;
        }
        if probe.matched {
            let win = probe.window_name.clone().unwrap_or_else(|| coords.window.clone());
            return backend
                .run_tmux(&[
                    "kill-window".to_string(),
                    "-t".to_string(),
                    format!("{}:{}", coords.session, win),
                ])
                .status
                == Some(0);
        }
        false
    }

    fn attach_info(&self, project_root: &Path, meta: &SubcliJobMeta) -> SubcliAttachInfoResult {
        if is_native_copy_job(meta) {
            let wt = opt_str(&meta.worktree).map(str::to_string);
            return SubcliAttachInfoResult {
                job: meta.job.clone(),
                backend: "worktree".to_string(),
                worktree: wt.clone(),
                command: wt.map(|w| format!("worktree {w}")),
                ..SubcliAttachInfoResult::default()
            };
        }
        let coords = self.coords_from_meta(project_root, meta);
        let mut cmd = format!(
            "tmux -L {} attach -r -t {}",
            coords.socket, coords.session
        );
        if !coords.window.is_empty() {
            cmd.push_str(&format!(" \\; select-window -t {}:{}", coords.session, coords.window));
        }
        if let Some(pid) = &coords.pane_id {
            cmd.push_str(&format!(" \\; select-pane -t {pid}"));
        }
        SubcliAttachInfoResult {
            job: meta.job.clone(),
            backend: "tmux".to_string(),
            worktree: None,
            herdr_target: None,
            tmux_socket: Some(coords.socket.clone()),
            tmux_session: Some(coords.session.clone()),
            tmux_window: Some(coords.window.clone()),
            tmux_pane_id: coords.pane_id.clone(),
            command: Some(cmd),
            extra: Default::default(),
        }
    }

    fn capture_pane(&self, locator: &PaneLocator, lines: Option<usize>) -> String {
        let coords = self.coords_from_locator(locator);
        let target = coords
            .pane_id
            .clone()
            .filter(|s| s.starts_with('%'))
            .or_else(|| {
                if coords.window.is_empty() {
                    None
                } else {
                    Some(format!("{}:{}", coords.session, coords.window))
                }
            });
        let Some(target) = target else {
            return String::new();
        };
        let backend = TmuxBackend {
            socket: coords.socket.clone(),
            env: self.env.clone(),
        };
        let mut args: Vec<String> = vec![
            "capture-pane".to_string(),
            "-p".to_string(),
            "-t".to_string(),
            target,
        ];
        if let Some(n) = lines.filter(|n| *n > 0) {
            args.push("-S".to_string());
            args.push(format!("-{n}"));
        }
        let res = backend.run_tmux(&args);
        if res.status == Some(0) {
            res.stdout
        } else {
            String::new()
        }
    }

    fn probe_meta(&self, project_root: &Path, meta: &SubcliJobMeta) -> PaneProbe {
        if is_native_copy_job(meta) {
            return PaneProbe::default();
        }
        let coords = self.coords_from_meta(project_root, meta);
        self.probe_coords(&coords, &meta.job)
    }
}
