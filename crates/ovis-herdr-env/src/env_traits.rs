//! Injectable traits for subprocess execution, clock access, and platform modeling.
//!
//! All external commands are executed strictly via argv arrays (never shell string
//! concatenation) so callers and tests can inject deterministic in-memory doubles.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::error::CommandError;

/// Key-value environment map (ordered for deterministic behavior and serialization).
pub use ovis_herdr_core_proto::EnvMap;

/// Target operating system platform, injectable for cross-platform logic and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Linux,
    Darwin,
    Win32,
    Other,
}

impl Platform {
    /// Returns the compile-time host platform.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::Darwin
        } else if cfg!(target_os = "windows") {
            Self::Win32
        } else {
            Self::Other
        }
    }

    /// Parses a Node.js `process.platform` string (`"linux"`, `"darwin"`, `"win32"`).
    #[must_use]
    pub fn parse(name: &str) -> Self {
        match name {
            "linux" => Self::Linux,
            "darwin" => Self::Darwin,
            "win32" => Self::Win32,
            _ => Self::Other,
        }
    }

    /// Returns the Node.js `process.platform` string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Darwin => "darwin",
            Self::Win32 => "win32",
            Self::Other => "other",
        }
    }

    /// Returns `true` for Windows (`win32`).
    #[must_use]
    pub const fn is_win32(self) -> bool {
        matches!(self, Self::Win32)
    }

    /// Returns `true` for macOS (`darwin`).
    #[must_use]
    pub const fn is_darwin(self) -> bool {
        matches!(self, Self::Darwin)
    }

    /// Returns `true` for Linux (`linux`).
    #[must_use]
    pub const fn is_linux(self) -> bool {
        matches!(self, Self::Linux)
    }

    /// Returns the `PATH` separator (`';'` on Windows, `':'` on POSIX).
    #[must_use]
    pub const fn path_delimiter(self) -> char {
        if self.is_win32() { ';' } else { ':' }
    }
}

/// Request to run an external program using an explicit argv array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    /// Executable path or bare program name.
    pub program: String,
    /// Arguments passed directly to the executable (no shell interpolation).
    pub args: Vec<String>,
    /// Optional working directory.
    pub cwd: Option<PathBuf>,
    /// Optional complete environment replacement. When `None`, inherits the process environment.
    pub env: Option<EnvMap>,
    /// Optional overall deadline in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Optional grace period after process exit to stop draining lingering stdout holders.
    pub exit_grace_ms: Option<u64>,
    /// Optional maximum stdout bytes to capture before aborting/truncating.
    pub max_stdout_bytes: Option<usize>,
    /// Whether stderr should be captured (`true`) or discarded (`false`).
    pub capture_stderr: bool,
}

impl CommandRequest {
    /// Creates a new [`CommandRequest`] with the given program and argument list.
    #[must_use]
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            cwd: None,
            env: None,
            timeout_ms: None,
            exit_grace_ms: None,
            max_stdout_bytes: None,
            capture_stderr: true,
        }
    }
}

/// Captured outcome of a command invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// Process exit code, or `None` if terminated by signal or timed out.
    pub code: Option<i32>,
    /// Captured stdout bytes.
    pub stdout: Vec<u8>,
    /// Captured stderr bytes.
    pub stderr: Vec<u8>,
    /// Whether the command exceeded `timeout_ms`.
    pub timed_out: bool,
    /// Whether stdout exceeded `max_stdout_bytes`.
    pub truncated: bool,
}

/// Abstraction over subprocess execution.
pub trait CommandRunner {
    /// Executes `req` and returns its captured output or a [`CommandError`].
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, CommandError>;
}

/// Real OS subprocess runner backed by `std::process::Command` (argv-only, no shell).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCommandRunner;

impl SystemCommandRunner {
    /// Creates a new [`SystemCommandRunner`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut reader: R,
    limit: Option<usize>,
) -> mpsc::Receiver<(Vec<u8>, bool)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 8192];
        let mut truncated = false;
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(max) = limit
                        && buf.len().saturating_add(n) > max
                    {
                        let take = max.saturating_sub(buf.len());
                        buf.extend_from_slice(&chunk[..take]);
                        truncated = true;
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(_) => break,
            }
        }
        let _ = tx.send((buf, truncated));
    });
    rx
}

impl CommandRunner for SystemCommandRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, CommandError> {
        let mut cmd = Command::new(&req.program);
        cmd.args(&req.args);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        if req.capture_stderr {
            cmd.stderr(Stdio::piped());
        } else {
            cmd.stderr(Stdio::null());
        }
        if let Some(cwd) = &req.cwd {
            cmd.current_dir(cwd);
        }
        if let Some(env) = &req.env {
            cmd.env_clear();
            cmd.envs(env);
        }

        let mut child = cmd.spawn().map_err(|err| CommandError::SpawnFailed {
            program: req.program.clone(),
            message: err.to_string(),
        })?;

        let stdout_rx = child
            .stdout
            .take()
            .map(|out| spawn_bounded_reader(out, req.max_stdout_bytes));
        let stderr_rx = child
            .stderr
            .take()
            .map(|err| spawn_bounded_reader(err, None));

        let start = Instant::now();
        let deadline = req.timeout_ms.map(Duration::from_millis);
        let mut timed_out = false;
        let mut exit_code: Option<i32> = None;

        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_code = status.code();
                    break;
                }
                Ok(None) => {
                    if let Some(limit) = deadline
                        && start.elapsed() >= limit
                    {
                        timed_out = true;
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CommandError::Io {
                        program: req.program.clone(),
                        message: err.to_string(),
                    });
                }
            }
        }

        let grace = Duration::from_millis(req.exit_grace_ms.unwrap_or(500));
        let (stdout, truncated) = match stdout_rx {
            Some(rx) => {
                if timed_out {
                    rx.try_recv().unwrap_or_else(|_| (Vec::new(), false))
                } else {
                    rx.recv_timeout(grace)
                        .unwrap_or_else(|_| (Vec::new(), false))
                }
            }
            None => (Vec::new(), false),
        };
        let stderr = match stderr_rx {
            Some(rx) => {
                if timed_out {
                    rx.try_recv().map(|(b, _)| b).unwrap_or_default()
                } else {
                    rx.recv_timeout(grace).map(|(b, _)| b).unwrap_or_default()
                }
            }
            None => Vec::new(),
        };

        Ok(CommandOutput {
            code: exit_code,
            stdout,
            stderr,
            timed_out,
            truncated,
        })
    }
}

/// Injectable wall-clock source in Unix epoch milliseconds.
pub trait Clock {
    /// Returns the current timestamp in milliseconds since Unix epoch.
    fn now_ms(&self) -> u64;
}

/// System wall clock backed by `std::time::SystemTime`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }
}

/// Deterministic controllable clock for tests and simulations.
#[derive(Debug)]
pub struct FixedClock {
    now: AtomicU64,
}

impl FixedClock {
    /// Creates a new [`FixedClock`] initialized to `initial_ms`.
    #[must_use]
    pub const fn new(initial_ms: u64) -> Self {
        Self {
            now: AtomicU64::new(initial_ms),
        }
    }

    /// Sets the clock to an exact timestamp in milliseconds.
    pub fn set_ms(&self, ms: u64) {
        self.now.store(ms, Ordering::SeqCst);
    }

    /// Advances the clock by `delta_ms`.
    pub fn advance_ms(&self, delta_ms: u64) {
        self.now.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// Captures the current process environment as an [`EnvMap`].
#[must_use]
pub fn current_env() -> EnvMap {
    std::env::vars().collect()
}

/// Returns the current process effective UID on Linux without `unsafe`, using `/proc/self`.
#[must_use]
pub fn current_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self").ok().map(|m| m.uid())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Returns the current process effective GID on Linux without `unsafe`, using `/proc/self`.
#[must_use]
pub fn current_gid() -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self").ok().map(|m| m.gid())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Returns the current username from `/etc/passwd` (matching `current_uid`) or `USER`/`LOGNAME`.
#[must_use]
pub fn current_username() -> Option<String> {
    if let Some(uid) = current_uid()
        && let Ok(passwd) = std::fs::read_to_string("/etc/passwd")
    {
        for line in passwd.split('\n') {
            let fields: Vec<&str> = line.split(':').collect();
            if fields.len() >= 3 && fields[2].parse::<u32>().ok() == Some(uid) {
                return Some(fields[0].to_owned());
            }
        }
    }
    std::env::var("USER")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("LOGNAME").ok().filter(|s| !s.is_empty()))
}
