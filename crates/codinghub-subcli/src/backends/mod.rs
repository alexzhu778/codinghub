//! Terminal backends for subcli panes (`tmux` / `herdr`), ported from
//! `scripts/subcli/backends/{index,tmux,herdr}.mjs` (Stage 134 S1a).
//!
//! Backend selection priority (C535):
//! 1. roster `subcliConfig.backend` -> reason `roster`;
//! 2. `CODINGHUB_SUBCLI_BACKEND` env -> reason `env`;
//! 3. non-empty `CODINGHUB_SUBCLI_TMUX_SOCKET` -> `tmux` / `tmux-socket`;
//! 4. default `herdr` / `default`.
//!
//! Old job metas without a `backend` field are probed as `tmux`
//! (legacy compatibility, mirroring `backendNameOfMeta`).

pub mod herdr;
pub mod tmux;

use crate::error::{SubcliError, SubcliResult};
use crate::jobs::{Roster, opt_str};
use codinghub_rpc_types::subcli::{SubcliAttachInfoResult, SubcliJobMeta};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Default tmux socket name (`resolveSubcliTmuxSocket` fallback).
pub const DEFAULT_TMUX_SOCKET: &str = "codinghub";
/// Legacy (pre-084) tmux socket used by old jobs without pane coords.
pub const LEGACY_TMUX_SOCKET: &str = "codinghub-subcli";
/// tmux session name for subcli panes.
pub const SUBCLI_TMUX_SESSION: &str = "subcli";

/// Request to spawn one pane running `argv` in `cwd`.
#[derive(Debug, Clone)]
pub struct SpawnPaneRequest {
    /// Project root.
    pub project_root: PathBuf,
    /// Job id.
    pub job_id: String,
    /// Parent seat name (tmux window naming).
    pub parent_name: String,
    /// Parent herdr terminal, when valid (herdr parenting).
    pub parent_term: Option<String>,
    /// Pane working directory.
    pub cwd: PathBuf,
    /// Command argv (binary first).
    pub argv: Vec<String>,
    /// Extra environment forwarded into the pane process.
    pub env: BTreeMap<String, String>,
    /// Pane labels (`kind`/`job`/`project` for herdr).
    pub labels: BTreeMap<String, String>,
}

/// Resolved pane locator returned by a successful spawn.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PaneLocator {
    /// Backend name (`tmux`/`herdr`).
    pub backend: String,
    /// tmux socket name.
    pub socket: Option<String>,
    /// tmux session name.
    pub session: Option<String>,
    /// tmux window name.
    pub window: Option<String>,
    /// tmux pane id (`%N`).
    pub pane_id: Option<String>,
    /// Human target string.
    pub target: Option<String>,
    /// Herdr terminal address.
    pub herdr_address: Option<String>,
    /// Herdr terminal name.
    pub herdr_name: Option<String>,
    /// Project root (for later probing).
    pub project_root: Option<PathBuf>,
    /// Parent seat name.
    pub parent_name: Option<String>,
    /// Job id.
    pub job_id: Option<String>,
    /// Engine id (`native` marks copy jobs with no pane).
    pub cli: Option<String>,
    /// Pane labels.
    pub labels: BTreeMap<String, String>,
}

/// Live probe outcome for one job pane.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PaneProbe {
    /// Whether the pane locator matched a live listing entry.
    pub matched: bool,
    /// Whether the pane is alive.
    pub alive: bool,
    /// Pane pid when known.
    pub pane_pid: Option<i64>,
    /// Pane dead flag when known.
    pub pane_dead: Option<bool>,
    /// `@codinghub_job` option observed on the pane, when present.
    pub job_option: Option<String>,
    /// Window name observed.
    pub window: Option<String>,
    /// Window id observed.
    pub window_id: Option<String>,
    /// Resolved socket coordinate.
    pub socket: Option<String>,
    /// Resolved session coordinate.
    pub session: Option<String>,
    /// Resolved window coordinate.
    pub window_name: Option<String>,
    /// Resolved pane id coordinate.
    pub pane_id: Option<String>,
}

/// Unified terminal backend interface (legacy `spawn`/`alive`/`kill`/
/// `read`/`locate` surface).
pub trait TerminalBackend {
    /// Backend name (`tmux`/`herdr`).
    fn backend_name(&self) -> &'static str;
    /// Spawns a pane running the request argv.
    fn spawn_pane(&self, req: &SpawnPaneRequest) -> SubcliResult<PaneLocator>;
    /// Probes liveness for a locator.
    fn is_pane_alive(&self, locator: &PaneLocator) -> bool;
    /// Kills the pane addressed by a locator.
    fn kill_pane(&self, locator: &PaneLocator) -> bool;
    /// Read-only attach coordinates for a job meta.
    fn attach_info(&self, project_root: &Path, meta: &SubcliJobMeta) -> SubcliAttachInfoResult;
    /// Captures recent pane output text.
    fn capture_pane(&self, locator: &PaneLocator, lines: Option<usize>) -> String;
    /// Probes liveness directly from a stored meta. Default impl
    /// derives coords from the meta and delegates to
    /// [`TerminalBackend::is_pane_alive`]; backends override when
    /// they can report richer matched/pid details.
    fn probe_meta(&self, project_root: &Path, meta: &SubcliJobMeta) -> PaneProbe {
        if crate::jobs::is_native_copy_job(meta) {
            return PaneProbe::default();
        }
        let locator = locator_from_meta(self.backend_name(), project_root, meta);
        let alive = self.is_pane_alive(&locator);
        PaneProbe {
            matched: alive,
            alive,
            socket: locator.socket.clone(),
            session: locator.session.clone(),
            window: locator.window.clone(),
            window_name: locator.window.clone(),
            pane_id: locator.pane_id.clone(),
            ..PaneProbe::default()
        }
    }
}

/// Normalizes a backend name: only `herdr`/`tmux` (trimmed,
/// case-insensitive) are accepted; anything else yields `None`.
pub fn normalize_backend_name(value: &str) -> Option<&'static str> {
    match value.trim().to_lowercase().as_str() {
        "herdr" => Some("herdr"),
        "tmux" => Some("tmux"),
        _ => None,
    }
}

/// Effective backend name recorded in a meta (legacy default `tmux`).
pub fn backend_name_of_meta(meta: &SubcliJobMeta) -> String {
    match opt_str(&meta.backend) {
        Some(s) if !s.trim().is_empty() => normalize_backend_name(s)
            .unwrap_or("tmux")
            .to_string(),
        _ => "tmux".to_string(),
    }
}

/// Resolves the spawn backend (C535 four-level priority).
/// Returns `(backend_name, backend_reason)`.
pub fn resolve_subcli_backend(roster: &Roster, env: &BTreeMap<String, String>) -> (String, String) {
    if let Some(b) = roster
        .subcli_config
        .backend
        .as_deref()
        .and_then(normalize_backend_name)
    {
        return (b.to_string(), "roster".to_string());
    }
    if let Some(b) = env
        .get("CODINGHUB_SUBCLI_BACKEND")
        .and_then(|v| normalize_backend_name(v))
    {
        return (b.to_string(), "env".to_string());
    }
    let sock = env
        .get("CODINGHUB_SUBCLI_TMUX_SOCKET")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if !sock.is_empty() {
        return ("tmux".to_string(), "tmux-socket".to_string());
    }
    ("herdr".to_string(), "default".to_string())
}

/// Builds the backend addressed by `name` (unknown names fall back to
/// tmux, mirroring the JS `backendForMeta` guard so dirty metas can
/// never crash status/cancel paths).
pub fn make_backend(
    name: &str,
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
) -> Box<dyn TerminalBackend> {
    match normalize_backend_name(name) {
        Some("herdr") => Box::new(herdr::HerdrBackend::new(hc_bin, env)),
        _ => Box::new(tmux::TmuxBackend::new(tmux_socket, env)),
    }
}

/// Probes pane liveness for a meta through its recorded backend
/// (old metas without `backend` probe as tmux; copy jobs never alive).
pub fn probe_meta(
    project_root: &Path,
    meta: &SubcliJobMeta,
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
) -> PaneProbe {
    if crate::jobs::is_native_copy_job(meta) {
        return PaneProbe::default();
    }
    let backend = make_backend(&backend_name_of_meta(meta), env, tmux_socket, hc_bin);
    backend.probe_meta(project_root, meta)
}

/// Whether the backend pane of a meta is alive.
pub fn is_backend_job_alive(
    project_root: &Path,
    meta: &SubcliJobMeta,
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
) -> bool {
    probe_meta(project_root, meta, env, tmux_socket, hc_bin).alive
}

/// Read-only attach coordinates dispatched by the meta backend
/// (native copy -> worktree path, herdr -> read-only guidance,
/// tmux -> attach command), mirroring `handleAttach`.
pub fn attach_info_for_meta(
    project_root: &Path,
    meta: &SubcliJobMeta,
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
) -> SubcliAttachInfoResult {
    let backend = make_backend(&backend_name_of_meta(meta), env, tmux_socket, hc_bin);
    backend.attach_info(project_root, meta)
}

/// Kills the backend pane addressed by a meta (cancel path).
pub fn kill_pane_for_meta(
    project_root: &Path,
    meta: &SubcliJobMeta,
    env: &BTreeMap<String, String>,
    tmux_socket: Option<&str>,
    hc_bin: Option<&Path>,
) -> bool {
    if crate::jobs::is_native_copy_job(meta) {
        return false;
    }
    let backend = make_backend(&backend_name_of_meta(meta), env, tmux_socket, hc_bin);
    let locator = locator_from_meta(&backend_name_of_meta(meta), project_root, meta);
    backend.kill_pane(&locator)
}

/// Builds a locator struct from a stored meta (both backends).
pub fn locator_from_meta(backend: &str, project_root: &Path, meta: &SubcliJobMeta) -> PaneLocator {
    let mut labels = BTreeMap::new();
    if let Some(hl) = crate::jobs::opt_value(&meta.herdr_labels) {
        if !hl.job.is_empty() {
            labels.insert("job".to_string(), hl.job.clone());
        }
        if !hl.kind.is_empty() {
            labels.insert("kind".to_string(), hl.kind.clone());
        }
        if !hl.project.is_empty() {
            labels.insert("project".to_string(), hl.project.clone());
        }
    }
    PaneLocator {
        backend: backend.to_string(),
        socket: opt_str(&meta.tmux_socket).map(str::to_string),
        session: opt_str(&meta.tmux_session).map(str::to_string),
        window: opt_str(&meta.tmux_window).map(str::to_string),
        pane_id: opt_str(&meta.tmux_pane_id).map(str::to_string),
        target: opt_str(&meta.tmux_target).map(str::to_string),
        herdr_address: opt_str(&meta.herdr_address).map(str::to_string),
        herdr_name: opt_str(&meta.herdr_name).map(str::to_string),
        project_root: Some(project_root.to_path_buf()),
        parent_name: Some(meta.parent_name.clone()),
        job_id: Some(meta.job.clone()),
        cli: Some(meta.cli.clone()),
        labels,
    }
}

impl TerminalBackend for Box<dyn TerminalBackend> {
    fn backend_name(&self) -> &'static str {
        (**self).backend_name()
    }
    fn spawn_pane(&self, req: &SpawnPaneRequest) -> SubcliResult<PaneLocator> {
        (**self).spawn_pane(req)
    }
    fn is_pane_alive(&self, locator: &PaneLocator) -> bool {
        (**self).is_pane_alive(locator)
    }
    fn kill_pane(&self, locator: &PaneLocator) -> bool {
        (**self).kill_pane(locator)
    }
    fn attach_info(&self, project_root: &Path, meta: &SubcliJobMeta) -> SubcliAttachInfoResult {
        (**self).attach_info(project_root, meta)
    }
    fn capture_pane(&self, locator: &PaneLocator, lines: Option<usize>) -> String {
        (**self).capture_pane(locator, lines)
    }
    fn probe_meta(&self, project_root: &Path, meta: &SubcliJobMeta) -> PaneProbe {
        (**self).probe_meta(project_root, meta)
    }
}

/// Captured output of a synchronous child command.
#[derive(Debug, Clone, Default)]
pub struct CmdOutput {
    /// Exit code (`None` when killed/timed out or spawn failed).
    pub status: Option<i32>,
    /// Stdout text.
    pub stdout: String,
    /// Stderr text.
    pub stderr: String,
}

/// Per-stream capture cap for [`run_command_timeout`] (16 MiB).
pub const MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

/// Drains one captured stream into a shared buffer (capped at
/// [`MAX_CAPTURE_BYTES`]; excess is drained and discarded so the
/// writer never blocks on a full pipe), then flags completion.
fn drain_capped_into<R: std::io::Read>(
    stream: &mut R,
    out: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut guard) = out.lock()
                    && guard.len() < MAX_CAPTURE_BYTES
                {
                    let keep = (MAX_CAPTURE_BYTES - guard.len()).min(n);
                    guard.extend_from_slice(&buf[..keep]);
                }
            }
        }
    }
    done.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Runs a command with a wall-clock timeout, capturing output.
/// Stdout and stderr are drained concurrently on dedicated reader
/// threads (each capped at [`MAX_CAPTURE_BYTES`], excess drained
/// and discarded) so a child emitting more than a pipe buffer
/// (>64 KiB) can never deadlock against a full pipe; the calling
/// thread only waits for exit/timeout. On timeout the child is
/// killed and the output collected so far is returned. Reader
/// threads are given a short bounded grace to reach EOF after
/// the child settles — a grandchild inheriting the pipe must
/// never keep the caller blocked past the timeout.
pub fn run_command_timeout(
    program: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    timeout: Duration,
) -> CmdOutput {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child: Child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return CmdOutput {
                status: None,
                stdout: String::new(),
                stderr: err.to_string(),
            };
        }
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stdout_done = Arc::new(AtomicBool::new(false));
    let stderr_done = Arc::new(AtomicBool::new(false));
    let mut stdout_handle = child.stdout.take();
    {
        let buf = Arc::clone(&stdout_buf);
        let done = Arc::clone(&stdout_done);
        std::thread::spawn(move || {
            if let Some(stream) = stdout_handle.as_mut() {
                drain_capped_into(stream, buf, done);
            }
        });
    }
    let mut stderr_handle = child.stderr.take();
    {
        let buf = Arc::clone(&stderr_buf);
        let done = Arc::clone(&stderr_done);
        std::thread::spawn(move || {
            if let Some(stream) = stderr_handle.as_mut() {
                drain_capped_into(stream, buf, done);
            }
        });
    }
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status: Option<i32> = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break None,
        }
    };
    // Bounded grace for readers to drain to EOF (normal case is
    // immediate); never block indefinitely on a held-open pipe.
    let grace_deadline = Instant::now() + Duration::from_millis(250);
    while !(stdout_done.load(Ordering::SeqCst) && stderr_done.load(Ordering::SeqCst))
        && Instant::now() < grace_deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    let stdout = stdout_buf.lock().map(|b| b.clone()).unwrap_or_default();
    let stderr = stderr_buf.lock().map(|b| b.clone()).unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr).into_owned();
    CmdOutput {
        status: if timed_out { None } else { status },
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: if timed_out && stderr_text.is_empty() {
            "timeout".to_string()
        } else {
            stderr_text
        },
    }
}

/// Current uid (for tmux socket paths), via `libc::getuid`.
pub fn current_uid() -> u32 {
    // SAFETY: getuid always succeeds.
    unsafe { libc::getuid() }
}

/// Whether a tmux socket file likely exists (cheap pre-check so
/// probes never spawn tmux against a dead server). Only this
/// uid's own `tmux-<uid>/<socket>` is consulted — never other
/// uids' socket directories.
pub fn tmux_socket_likely_exists(socket: &str, env: &BTreeMap<String, String>) -> bool {
    if socket.is_empty() {
        return false;
    }
    let base = env
        .get("TMUX_TMPDIR")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/tmp".to_string());
    PathBuf::from(base)
        .join(format!("tmux-{}", current_uid()))
        .join(socket)
        .exists()
}

/// Sanitizes one tmux name part: every run of characters outside
/// `[A-Za-z0-9_-]` collapses to a single `_` (legacy
/// `[^A-Za-z0-9_-]+` -> `_`, so `a..b` becomes `a_b`, never
/// `a__b`), then `_` is trimmed from both ends.
pub fn sanitize_tmux_name_part(value: &str, fallback: &str) -> String {
    let mut cleaned = String::new();
    let mut last_was_invalid = false;
    for c in value.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            cleaned.push(c);
            last_was_invalid = false;
        } else if !last_was_invalid {
            cleaned.push('_');
            last_was_invalid = true;
        }
    }
    let cleaned = cleaned.trim_matches('_').to_string();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

/// Project basename for tmux window naming (realpath when possible).
pub fn tmux_project_name(project_root: &Path) -> String {
    let real = std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let base = real
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    sanitize_tmux_name_part(&base, "project")
}

/// Window name `<project>/<parent>` (never contains `.`).
pub fn tmux_window_name(project_root: &Path, parent_name: &str) -> String {
    let parent = if parent_name.trim().is_empty() {
        "parent"
    } else {
        parent_name
    };
    format!(
        "{}/{}",
        tmux_project_name(project_root),
        sanitize_tmux_name_part(parent, "parent")
    )
}

/// Env keys stripped from every pane/client environment.
pub fn is_stripped_env_key(key: &str) -> bool {
    key.starts_with("HC_")
        || key.starts_with("HERDR_")
        || key.starts_with("CODINGHUB_PANE_")
        || key.starts_with("CLAUDE")
        || key.starts_with("ANTIGRAVITY_")
        || key.starts_with("GEMINI_")
        || key == "TMUX"
        || key == "TMUX_PANE"
}

/// Test-only env keys that must never enter a pane.
pub fn is_test_only_env_key(key: &str) -> bool {
    matches!(key, "CODINGHUB_SUBCLI_PROC_ROOT" | "CODINGHUB_SUBCLI_JOBS_HOME")
}

const SHELL_WHITELIST: &[&str] = &[
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "PATH",
    "XDG_RUNTIME_DIR",
    "TMPDIR",
    "TERM",
    "TMUX_TMPDIR",
];

const RUNNER_ENV_KEYS: &[&str] = &[
    "CODINGHUB_ENGINES_JSON",
    "AGENT_PANEL_ENGINES_JSON",
    "CODINGHUB_MAIL_INTERNAL_URL",
    "MAIL_TTL_MS",
    "CODINGHUB_PROJECT_ROOT",
];

fn forwardable(value: &str) -> bool {
    !value.is_empty() && !value.contains('\0')
}

/// Explicit non-sensitive env whitelist allowed in `herdr` `params["env"]` (C1674 #4);
/// any unlisted key defaults to sensitive and goes ONLY via a `0600` NUL-delimited file under `$XDG_RUNTIME_DIR`.
pub const NON_SENSITIVE_PANE_ENV_KEYS: &[&str] = &[
    "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "PATH",
    "XDG_RUNTIME_DIR", "TMPDIR", "TERM", "TMUX_TMPDIR",
    "CODINGHUB_PROJECT_ROOT", "CODINGHUB_SUBCLI_JOB", "CODINGHUB_INSTALL_ROOT",
    "CODINGHUB_ENGINES_JSON", "AGENT_PANEL_ENGINES_JSON", "MAIL_TTL_MS",
];
pub const ONE_SHOT_ENV_DIR_NAME: &str = "codinghub-subcli-env";
pub const DEFAULT_ONE_SHOT_ENV_TTL: Duration = Duration::from_secs(60);

pub fn is_non_sensitive_pane_env_key(key: &str) -> bool { NON_SENSITIVE_PANE_ENV_KEYS.contains(&key) }

/// Splits `forward_env` into `(safe_for_herdr_params, sensitive_for_one_shot_file)` (C1674 #4).
pub fn split_pane_env(forward_env: &BTreeMap<String, String>) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let (mut safe, mut sensitive) = (BTreeMap::new(), BTreeMap::new());
    for (k, v) in forward_env {
        if is_non_sensitive_pane_env_key(k) && !v.contains('\n') { safe.insert(k.clone(), v.clone()); }
        else { sensitive.insert(k.clone(), v.clone()); }
    }
    (safe, sensitive)
}

fn one_shot_env_ttl(env: &BTreeMap<String, String>) -> Duration {
    env.get("CODINGHUB_SUBCLI_ENV_TTL_MS").and_then(|s| s.trim().parse::<u64>().ok()).filter(|&ms| ms > 0)
        .map(Duration::from_millis).unwrap_or(DEFAULT_ONE_SHOT_ENV_TTL)
}

/// Validates `$XDG_RUNTIME_DIR/codinghub-subcli-env` (`0700`, owned by current uid); never `/tmp` (C1674 #1).
pub fn resolve_one_shot_env_dir(env: &BTreeMap<String, String>) -> SubcliResult<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let rt_raw = env.get("XDG_RUNTIME_DIR").map(|s| s.trim()).filter(|s| !s.is_empty())
        .ok_or_else(|| launch_failed("缺少 XDG_RUNTIME_DIR，禁止回退 /tmp 写一次性环境文件，拒绝起窗"))?;
    let rt_meta = std::fs::symlink_metadata(rt_raw)
        .map_err(|e| launch_failed(format!("XDG_RUNTIME_DIR ({rt_raw}) 不可访问（禁止回退 /tmp）: {e}")))?;
    if rt_meta.file_type().is_symlink() || !rt_meta.is_dir() || rt_meta.uid() != current_uid() {
        return Err(launch_failed(format!("XDG_RUNTIME_DIR ({rt_raw}) 须为本人真实目录（禁止回退 /tmp）")));
    }
    let dir = Path::new(rt_raw).join(ONE_SHOT_ENV_DIR_NAME);
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() && m.uid() == current_uid() => {
            if m.mode() & 0o077 != 0 {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| launch_failed(format!("收紧 {} 权限 0700 失败: {e}", dir.display())))?;
            }
        }
        Ok(_) => return Err(launch_failed(format!("一次性环境目录异常（非本人真实目录）: {}", dir.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new().mode(0o700).create(&dir)
                .map_err(|err| launch_failed(format!("创建 0700 环境目录 {} 失败: {err}", dir.display())))?;
        }
        Err(e) => return Err(launch_failed(format!("检查环境目录 {} 失败: {e}", dir.display()))),
    }
    Ok(dir)
}

pub fn sweep_stale_one_shot_env_files(dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let now = std::time::SystemTime::now();
    entries.flatten().filter(|e| {
        let p = e.path();
        p.extension().and_then(|s| s.to_str()) == Some("env")
            && std::fs::symlink_metadata(&p).ok().is_some_and(|m| {
                !m.file_type().is_symlink()
                    && m.modified().ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|a| a >= max_age)
            }) && std::fs::remove_file(&p).is_ok()
    }).count()
}

pub fn cleanup_one_shot_env_files_for_job(env: &BTreeMap<String, String>, job_id: &str) -> usize {
    let Ok(dir) = resolve_one_shot_env_dir(env) else { return 0 };
    let _ = sweep_stale_one_shot_env_files(&dir, one_shot_env_ttl(env));
    let prefix = format!("{}-", sanitize_tmux_name_part(job_id, "job"));
    std::fs::read_dir(&dir).ok().into_iter().flatten().flatten().filter(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        n.starts_with(&prefix) && n.ends_with(".env") && std::fs::remove_file(e.path()).is_ok()
    }).count()
}

/// Exclusively creates a `0600` NUL-delimited `KEY=VALUE\0` env file under `$XDG_RUNTIME_DIR/codinghub-subcli-env/`
/// and spawns a caller-side TTL reaper (`60s` default) to delete it if unread (C1674 #1–#3).
pub fn write_one_shot_env_file(env: &BTreeMap<String, String>, job_id: &str, payload: &BTreeMap<String, String>) -> SubcliResult<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = resolve_one_shot_env_dir(env)?;
    let ttl = one_shot_env_ttl(env);
    let _ = sweep_stale_one_shot_env_files(&dir, ttl);
    let mut rnd = [0u8; 8];
    if getrandom::fill(&mut rnd).is_err() {
        let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
        rnd = (ns ^ (std::process::id() as u64)).to_le_bytes();
    }
    let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let path = dir.join(format!("{}-{hex}.env", sanitize_tmux_name_part(job_id, "job")));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&path)
        .map_err(|e| launch_failed(format!("独占创建 0600 环境文件失败: {e}")))?;
    let mut bytes = Vec::new();
    for (k, v) in payload {
        if !k.is_empty() && !k.contains('\0') && !k.contains('=') && !v.contains('\0') {
            bytes.extend_from_slice(k.as_bytes()); bytes.push(b'='); bytes.extend_from_slice(v.as_bytes()); bytes.push(0);
        }
    }
    if let Err(e) = f.write_all(&bytes).and_then(|_| f.flush()) {
        let _ = std::fs::remove_file(&path);
        return Err(launch_failed(format!("写入一次性环境文件失败: {e}")));
    }
    let rp = path.clone();
    let _ = std::thread::Builder::new().name("subcli-env-ttl".into()).spawn(move || { std::thread::sleep(ttl); let _ = std::fs::remove_file(&rp); });
    Ok(path)
}

/// NUL-delimited `KEY=VALUE` loader argv: ZERO `source`/`eval`, deletes file BEFORE `exec`,
/// preserves quotes/newlines/`$()` verbatim, strips inherited session keys (C1674 #2).
pub fn one_shot_env_loader_argv(env_file: &Path, argv: &[String]) -> Vec<String> {
    const LOADER: &str = "import os,sys\np=sys.argv[1]\ntry:\n with open(p,'rb') as f: d=f.read()\nfinally:\n try: os.unlink(p)\n except FileNotFoundError: pass\nfor k in list(os.environ):\n if k.startswith(('HC_','HERDR_','CODINGHUB_PANE_','CLAUDE','ANTIGRAVITY_','GEMINI_')) or k in ('TMUX','TMUX_PANE'): os.environ.pop(k,None)\nfor e in d.split(b'\\0'):\n if b'=' in e:\n  k,v=e.split(b'=',1)\n  if k: os.environb[k]=v\nos.execvp(sys.argv[2],sys.argv[2:])";
    let py = if Path::new("/usr/bin/python3").exists() { "/usr/bin/python3" } else { "python3" };
    let mut out = vec![py.to_string(), "-c".to_string(), LOADER.to_string(), env_file.to_string_lossy().into_owned()];
    out.extend(argv.iter().cloned());
    out
}

/// The real OS home directory of the current uid, via
/// `libc::getpwuid(libc::getuid())` (legacy `userInfo().homedir`).
/// Returns empty when the passwd entry yields no usable home.
pub fn os_host_home() -> String {
    // SAFETY: getpwuid with our own uid; the returned pointer is
    // borrowed static storage, copied out immediately and never freed.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return String::new();
        }
        let cstr = std::ffi::CStr::from_ptr((*pw).pw_dir);
        cstr.to_string_lossy().into_owned()
    }
}

/// Host home for pane processes: the real OS user home (never an
/// inherited isolated seat HOME), honouring the single test
/// override `CODINGHUB_SUBCLI_JOBS_HOME`. The passwd lookup wins;
/// the environment is only a fallback when it fails.
pub fn resolve_host_home(env: &BTreeMap<String, String>) -> String {
    if let Some(v) = env.get("CODINGHUB_SUBCLI_JOBS_HOME")
        && !v.trim().is_empty()
    {
        return v.trim().to_string();
    }
    let os_home = os_host_home();
    if !os_home.trim().is_empty() {
        return os_home.trim().to_string();
    }
    if let Some(v) = env.get("HOME")
        && !v.trim().is_empty()
    {
        return v.trim().to_string();
    }
    std::env::var("HOME").unwrap_or_default()
}

/// Collects the narrowed environment forwarded into a pane shell
/// (legacy `collectTmuxForwardEnv`): shell whitelist + runner keys +
/// `CODINGHUB_SUBCLI_*` (minus test-only) + explicit extras, with
/// strip keys always removed and `HOME` pinned to the host home.
pub fn collect_forward_env(
    base_env: &BTreeMap<String, String>,
    extra_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    for key in SHELL_WHITELIST {
        if let Some(v) = base_env.get(*key)
            && forwardable(v)
        {
            merged.insert((*key).to_string(), v.clone());
        }
    }
    if !merged.contains_key("TERM") {
        merged.insert("TERM".to_string(), "xterm-256color".to_string());
    }
    for key in RUNNER_ENV_KEYS {
        if let Some(v) = base_env.get(*key)
            && forwardable(v)
        {
            merged.insert((*key).to_string(), v.clone());
        }
    }
    for (k, v) in base_env {
        if !k.starts_with("CODINGHUB_SUBCLI_") || is_test_only_env_key(k) {
            continue;
        }
        if !k.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        if forwardable(v) {
            merged.insert(k.clone(), v.clone());
        }
    }
    // Dynamic union of every engine's `envPassthrough` keys from
    // engines.json (single source; legacy
    // `collectSubcliEnginePassthroughKeys`).
    for key in crate::adapters::collect_all_env_passthrough_keys() {
        if is_test_only_env_key(&key) || is_stripped_env_key(&key) {
            continue;
        }
        if let Some(v) = base_env.get(&key)
            && forwardable(v)
        {
            merged.insert(key, v.clone());
        }
    }
    for (k, v) in extra_env {
        if is_test_only_env_key(k) {
            continue;
        }
        if forwardable(v) {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged.retain(|k, _| !is_stripped_env_key(k) && !is_test_only_env_key(k));
    // HOME is unconditionally pinned to the real host home (an
    // inherited isolated seat HOME from extra_env never survives).
    merged.remove("HOME");
    let home = resolve_host_home(base_env);
    if !home.is_empty() {
        merged.insert("HOME".to_string(), home);
    }
    merged
}

/// Cleans the client environment for tmux/hc child commands:
/// strips session keys, pins `HOME` to the host home.
pub fn clean_client_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in env {
        if is_stripped_env_key(k) || is_test_only_env_key(k) {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    // HOME is unconditionally overwritten with the real host
    // home — an inherited isolated seat HOME never survives.
    out.remove("HOME");
    let home = resolve_host_home(env);
    if !home.is_empty() {
        out.insert("HOME".to_string(), home);
    }
    out
}

/// Wraps argv in isolated `/usr/bin/env -i K=V ...` form.
pub fn isolated_argv(env: &BTreeMap<String, String>, argv: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec!["/usr/bin/env".to_string(), "-i".to_string()];
    for (k, v) in env {
        out.push(format!("{k}={v}"));
    }
    out.extend(argv.iter().cloned());
    out
}

/// Valid parent herdr terminal term (`—`/`-`/empty are invalid).
pub fn valid_parent_term(value: Option<&str>) -> Option<String> {
    let s = value?.trim();
    if s.is_empty() || s == "—" || s == "-" {
        None
    } else {
        Some(s.to_string())
    }
}

/// Error for a failed pane spawn (legacy exit-4 launch failure).
pub fn launch_failed(message: impl Into<String>) -> SubcliError {
    SubcliError::new(
        crate::error::codes::INTERNAL_ERROR,
        message,
        4,
    )
    .with_reason("launch_failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_command_timeout_drains_large_output_without_deadlock() {
        // >100 KiB on stdout AND >100 KiB on stderr: the old
        // try_wait-then-read implementation deadlocked on a full
        // pipe (64 KiB buffer) and only returned via timeout.
        let env = BTreeMap::new();
        let out = run_command_timeout(
            Path::new("sh"),
            &[
                "-c".to_string(),
                "head -c 200000 /dev/zero | tr '\\0' 'x'; head -c 150000 /dev/zero | tr '\\0' 'y' 1>&2"
                    .to_string(),
            ],
            &env,
            None,
            Duration::from_secs(10),
        );
        assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
        assert_eq!(out.stdout.len(), 200_000);
        assert_eq!(out.stderr.len(), 150_000);
        assert!(out.stdout.bytes().all(|b| b == b'x'));
        assert!(out.stderr.bytes().all(|b| b == b'y'));
    }

    #[test]
    fn run_command_timeout_kills_on_timeout() {
        let env = BTreeMap::new();
        let started = Instant::now();
        let out = run_command_timeout(
            Path::new("sh"),
            &["-c".to_string(), "sleep 30".to_string()],
            &env,
            None,
            Duration::from_millis(300),
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(out.status, None);
    }

    #[test]
    fn sanitize_collapses_invalid_runs() {
        assert_eq!(sanitize_tmux_name_part("a..b", "parent"), "a_b");
        assert_eq!(sanitize_tmux_name_part("a!!  b", "parent"), "a_b");
        assert_eq!(sanitize_tmux_name_part("..x..", "parent"), "x");
        assert_eq!(sanitize_tmux_name_part("!!!", "parent"), "parent");
        assert_eq!(sanitize_tmux_name_part("a-b_c9", "parent"), "a-b_c9");
    }

    #[test]
    fn socket_exists_only_own_uid_dir() {
        let dir = std::env::temp_dir().join(format!(
            "ch185-sock-test-{}-{}",
            std::process::id(),
            now_test_suffix()
        ));
        let own = dir.join(format!("tmux-{}", current_uid()));
        let other = dir.join("tmux-999999");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(own.join("mysock"), "").unwrap();
        std::fs::write(other.join("mysock"), "").unwrap();
        std::fs::write(other.join("othersock"), "").unwrap();
        let env: BTreeMap<String, String> =
            [( "TMUX_TMPDIR".to_string(), dir.to_string_lossy().into_owned())]
                .into_iter()
                .collect();
        assert!(tmux_socket_likely_exists("mysock", &env));
        // Only present under a foreign uid dir: must NOT be seen.
        assert!(!tmux_socket_likely_exists("othersock", &env));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn now_test_suffix() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    }
}
