//! Command execution abstraction based on argv arrays (no shell interpolation).

use std::collections::VecDeque;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use thiserror::Error;

/// Strategy for handling stdout when it exceeds [`CommandSpec::max_stdout_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputCapMode {
    /// Keep at most `max_stdout_bytes` from the start, mark overflow, and terminate the child.
    HeadCap,
    /// Keep a sliding window of the trailing `max_stdout_bytes` and let the child finish.
    TailCap,
}

/// Specification for a single external command invocation.
///
/// All arguments are passed as a discrete argv array; no shell is ever invoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Program name or executable path.
    pub program: String,
    /// Discrete command arguments (argv[1..]).
    pub args: Vec<String>,
    /// Optional working directory for the child process.
    pub cwd: Option<PathBuf>,
    /// Environment variables to set or override.
    pub env_set: Vec<(String, String)>,
    /// Environment variables to strip from the inherited environment.
    pub env_remove: Vec<String>,
    /// Maximum stdout bytes to retain.
    pub max_stdout_bytes: usize,
    /// Overflow behavior for stdout.
    pub stdout_cap_mode: OutputCapMode,
    /// Maximum stderr bytes to retain (tail-capped; `0` discards stderr).
    pub max_stderr_bytes: usize,
    /// Maximum wall-clock duration in milliseconds before killing the child.
    pub deadline_ms: u64,
}

/// Captured result of running a [`CommandSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// Process exit code, or `None` if terminated by signal or stopped on head-cap overflow.
    pub exit_code: Option<i32>,
    /// Captured stdout bytes.
    pub stdout: Vec<u8>,
    /// Captured stderr bytes.
    pub stderr: Vec<u8>,
    /// Whether stdout exceeded [`CommandSpec::max_stdout_bytes`].
    pub stdout_overflow: bool,
}

/// Low-level failure when executing a command via [`CommandRunner`].
#[derive(Debug, Error)]
pub enum CommandError {
    /// The executable could not be found or spawned.
    #[error("failed to spawn command '{program}': {source}")]
    SpawnFailed {
        /// Executable name or path.
        program: String,
        /// Underlying OS spawn error.
        #[source]
        source: std::io::Error,
    },
    /// The command (or a descendant holding its pipes) exceeded its deadline.
    #[error("command timed out after {deadline_ms}ms")]
    TimedOut {
        /// Configured deadline in milliseconds.
        deadline_ms: u64,
    },
    /// I/O error while reading pipes or waiting on the process.
    #[error("command I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Injectable command runner abstraction for `gh`, `git`, and observer processes.
///
/// Implementations must execute `spec.program` with `spec.args` directly as argv
/// without shell expansion.
pub trait CommandRunner: Send + Sync {
    /// Execute a command according to `spec`.
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError>;
}

/// Default [`CommandRunner`] backed by [`std::process::Command`] without any shell.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCommandRunner;

fn read_capped<R: Read>(
    mut reader: R,
    max_bytes: usize,
    mode: OutputCapMode,
    overflow_flag: Option<Arc<AtomicBool>>,
) -> (Vec<u8>, bool) {
    let mut buf = [0u8; 8192];
    match mode {
        OutputCapMode::HeadCap => {
            let mut out = Vec::new();
            let mut overflow = false;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let remaining = max_bytes.saturating_sub(out.len());
                        if n > remaining {
                            if remaining > 0 {
                                out.extend_from_slice(&buf[..remaining]);
                            }
                            overflow = true;
                            if let Some(flag) = &overflow_flag {
                                flag.store(true, Ordering::Release);
                            }
                            break;
                        }
                        out.extend_from_slice(&buf[..n]);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            (out, overflow)
        }
        OutputCapMode::TailCap => {
            let mut chunks: VecDeque<Vec<u8>> = VecDeque::new();
            let mut total: usize = 0;
            let mut overflow = false;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        chunks.push_back(buf[..n].to_vec());
                        total = total.saturating_add(n);
                        while total > max_bytes {
                            overflow = true;
                            if let Some(front) = chunks.pop_front() {
                                total = total.saturating_sub(front.len());
                            } else {
                                break;
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let mut out = Vec::with_capacity(total);
            for chunk in chunks {
                out.extend_from_slice(&chunk);
            }
            (out, overflow)
        }
    }
}

impl CommandRunner for SystemCommandRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, CommandError> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(if spec.max_stderr_bytes == 0 {
                Stdio::null()
            } else {
                Stdio::piped()
            });

        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        for key in &spec.env_remove {
            cmd.env_remove(key);
        }
        for (key, val) in &spec.env_set {
            cmd.env(key, val);
        }

        let mut child = cmd.spawn().map_err(|source| CommandError::SpawnFailed {
            program: spec.program.clone(),
            source,
        })?;

        let overflow_flag = Arc::new(AtomicBool::new(false));
        let (stdout_tx, stdout_rx) = mpsc::channel();
        if let Some(stdout) = child.stdout.take() {
            let max_bytes = spec.max_stdout_bytes;
            let mode = spec.stdout_cap_mode;
            let flag = if mode == OutputCapMode::HeadCap {
                Some(Arc::clone(&overflow_flag))
            } else {
                None
            };
            thread::spawn(move || {
                let res = read_capped(stdout, max_bytes, mode, flag);
                let _ = stdout_tx.send(res);
            });
        } else {
            let _ = stdout_tx.send((Vec::new(), false));
        }

        let (stderr_tx, stderr_rx) = mpsc::channel();
        if let Some(stderr) = child.stderr.take() {
            let max_bytes = spec.max_stderr_bytes;
            thread::spawn(move || {
                let (bytes, _) = read_capped(stderr, max_bytes, OutputCapMode::TailCap, None);
                let _ = stderr_tx.send(bytes);
            });
        } else {
            let _ = stderr_tx.send(Vec::new());
        }

        let deadline = Instant::now() + Duration::from_millis(spec.deadline_ms);
        let exit_code: Option<i32>;

        loop {
            if spec.stdout_cap_mode == OutputCapMode::HeadCap
                && overflow_flag.load(Ordering::Acquire)
            {
                let _ = child.kill();
                let _ = child.wait();
                let (stdout, stdout_overflow) = stdout_rx
                    .recv_timeout(Duration::from_millis(200))
                    .unwrap_or_else(|_| (Vec::new(), true));
                let stderr = stderr_rx
                    .recv_timeout(Duration::from_millis(200))
                    .unwrap_or_default();
                return Ok(CommandOutput {
                    exit_code: None,
                    stdout,
                    stderr,
                    stdout_overflow,
                });
            }

            if let Some(status) = child.try_wait()? {
                exit_code = status.code();
                break;
            }

            let now = Instant::now();
            if now >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CommandError::TimedOut {
                    deadline_ms: spec.deadline_ms,
                });
            }

            let remaining = deadline.saturating_duration_since(now);
            thread::sleep(remaining.min(Duration::from_millis(5)));
        }

        let remaining_out = deadline.saturating_duration_since(Instant::now());
        let (stdout, stdout_overflow) = match stdout_rx.recv_timeout(remaining_out) {
            Ok(pair) => pair,
            Err(_) => {
                return Err(CommandError::TimedOut {
                    deadline_ms: spec.deadline_ms,
                });
            }
        };

        let remaining_err = deadline.saturating_duration_since(Instant::now());
        let stderr = match stderr_rx.recv_timeout(remaining_err) {
            Ok(bytes) => bytes,
            Err(_) => {
                return Err(CommandError::TimedOut {
                    deadline_ms: spec.deadline_ms,
                });
            }
        };

        let final_code = if stdout_overflow && spec.stdout_cap_mode == OutputCapMode::HeadCap {
            None
        } else {
            exit_code
        };

        Ok(CommandOutput {
            exit_code: final_code,
            stdout,
            stderr,
            stdout_overflow,
        })
    }
}
