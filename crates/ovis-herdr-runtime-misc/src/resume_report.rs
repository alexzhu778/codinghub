//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/resume-report.ts`.
//!
//! Implements OSC 7577 Program Resume Protocol formatting/signing (`resume_report`),
//! foreground agent resume command resolution (`agent_resume` — with `codex_resume_argv`
//! strictly decoupled via [`ConversationReaders`]), safe non-blocking TTY writes using
//! `libc::O_NOCTTY | libc::O_NONBLOCK`, and the [`ResumeReports`] sweep coordinator.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use indexmap::IndexMap;
use ovis_approvals_ext::types::meets_min_version;
use ovis_claude_store::cli::{claude_resume_argv, is_claude_process};
use ovis_claude_store::types::ProcessCandidate;
use ovis_herdr_adapter_core::{AdapterHelloInfo, HcError};
use ovis_herdr_core_proto::Platform;
use ovis_herdr_layout::snapshot::on_other_machine;
use ovis_herdr_layout::types::{HcForeground, HcTerminal};
use ovis_launch_process_utils::codex_executable::is_codex_executable;
use ovis_launch_process_utils::process_env::{env_entry, read_linux_environ};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Minimum `herdr-core` version that resumes lost kept terminals from OSC 7577 reports.
pub const RESUME_REPORT_MIN_VERSION: &str = "0.1.23";

/// Default interval between resume-report sweeps (10 seconds).
pub const RESUME_SWEEP_MS: u64 = 10_000;

/// Maximum total byte length of a valid OSC 7577 escape sequence.
pub const MAX_REPORT_BYTES: usize = 2048;

/// Maximum number of argv entries accepted by the protocol.
pub const MAX_ARGV: usize = 64;

/// Maximum per-terminal conversation lookup budget (5 seconds).
pub const LOOKUP_MS: u64 = 5_000;

/// JavaScript `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Payload of an OSC 7577 resume report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResumeReportPayload {
    /// Report a command and working directory to restore.
    Command { argv: Vec<String>, cwd: String },
    /// Clear any previously reported resume command for the process.
    Clear { clear: bool },
}

/// Complete OSC 7577 resume report input (`ResumeReport`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeReport {
    pub pid: i64,
    pub time: i64,
    #[serde(flatten)]
    pub payload: ResumeReportPayload,
}

impl ResumeReport {
    /// Constructs a command resume report.
    #[must_use]
    pub fn command(pid: i64, time: i64, argv: Vec<String>, cwd: impl Into<String>) -> Self {
        Self {
            pid,
            time,
            payload: ResumeReportPayload::Command {
                argv,
                cwd: cwd.into(),
            },
        }
    }

    /// Constructs a clear resume report.
    #[must_use]
    pub const fn clear(pid: i64, time: i64) -> Self {
        Self {
            pid,
            time,
            payload: ResumeReportPayload::Clear { clear: true },
        }
    }

    /// Returns `true` if this is a `clear=1` report.
    #[must_use]
    pub const fn is_clear(&self) -> bool {
        matches!(self.payload, ResumeReportPayload::Clear { .. })
    }
}

fn is_valid_token(token: &str) -> bool {
    let len = token.len();
    (22..=64).contains(&len)
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn has_control_char(text: &str) -> bool {
    text.chars()
        .any(|c| c <= '\u{001f}' || ('\u{007f}'..='\u{009f}').contains(&c))
}

/// Formats and signs an OSC 7577 resume report sequence (`resumeReport`), or returns `None` when
/// the token, pid, argv, cwd, or total byte length violates the protocol.
#[must_use]
pub fn resume_report(report: &ResumeReport, token: &str) -> Option<String> {
    if !is_valid_token(token) || report.pid <= 0 || report.pid > MAX_SAFE_INTEGER {
        return None;
    }
    let mut pairs = vec![
        format!("pid={}", report.pid),
        format!("time={}", report.time),
    ];
    match &report.payload {
        ResumeReportPayload::Clear { .. } => {
            pairs.push("clear=1".to_owned());
        }
        ResumeReportPayload::Command { argv, cwd } => {
            let program = argv.first()?;
            if program.is_empty()
                || program.starts_with('-')
                || (program.contains('/') && !program.starts_with('/'))
            {
                return None;
            }
            if argv.len() > MAX_ARGV || argv.iter().any(|arg| has_control_char(arg)) {
                return None;
            }
            if !cwd.starts_with('/') || has_control_char(cwd) {
                return None;
            }
            let encoded_argv: Vec<String> = argv
                .iter()
                .map(|arg| BASE64.encode(arg.as_bytes()))
                .collect();
            pairs.push(format!("argv={}", encoded_argv.join(",")));
            pairs.push(format!("cwd={}", BASE64.encode(cwd.as_bytes())));
        }
    }

    let body = pairs.join(":");
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    hasher.update(b":");
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    let mac = hex_lower(&digest);

    let sequence = format!("\x1b]7577;{body}:mac={mac}\x1b\\");
    if sequence.len() > MAX_REPORT_BYTES {
        None
    } else {
        Some(sequence)
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// A terminal guaranteed to have a foreground process (`FrontedTerminal`).
#[derive(Debug, Clone, PartialEq)]
pub struct FrontedTerminal {
    pub terminal: HcTerminal,
    pub foreground: HcForeground,
}

impl FrontedTerminal {
    /// Extracts a [`FrontedTerminal`] when `terminal.foreground` is present.
    #[must_use]
    pub fn from_terminal(terminal: HcTerminal) -> Option<Self> {
        let foreground = terminal.foreground.clone()?;
        Some(Self {
            terminal,
            foreground,
        })
    }

    /// Returns the foreground argv slice (empty when absent).
    #[must_use]
    pub fn foreground_argv(&self) -> &[String] {
        self.foreground.argv.as_deref().unwrap_or(&[])
    }

    /// Returns the foreground cwd (empty string when absent).
    #[must_use]
    pub fn foreground_cwd(&self) -> &str {
        self.foreground.cwd.as_deref().unwrap_or("")
    }
}

/// Conversation resume command resolved for a foreground agent (`AgentResume`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentResume {
    /// Concrete conversation key and command argv.
    Resume { key: String, argv: Vec<String> },
    /// Recognized Claude or Codex process whose current conversation cannot be determined.
    Unknown,
}

/// Injectable conversation readers and `codexResumeArgv` hook (`ConversationReaders`).
///
/// `codex_resume_argv` is strictly injected rather than reimplemented in this crate.
pub trait ConversationReaders {
    /// Reads the current Claude session ID for `front`.
    fn claude(&self, front: &HcForeground) -> Option<String>;

    /// Reads the current Codex thread ID for `terminal` under optional `CODEX_HOME`.
    fn codex(&self, terminal: &FrontedTerminal, home: Option<&str>) -> Option<String>;

    /// Builds the Codex resume argv (`015::approvals/codex.ts::codexResumeArgv`).
    ///
    /// Defaults to [`ovis_approvals_codex::codex_resume_argv`]; tests may override it.
    fn codex_resume_argv(&self, argv: &[String], thread: &str) -> Option<Vec<String>> {
        ovis_approvals_codex::codex_resume_argv(argv, thread)
    }

    /// Checks whether a settings/MCP file referenced in Claude's argv still exists.
    fn file_exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum OwnStore {
    Unset,
    Valid(String),
    Invalid,
}

fn own_store(environ: Option<&[String]>, name: &str) -> OwnStore {
    let Some(value) = environ.and_then(|env| env_entry(env, name)) else {
        return OwnStore::Unset;
    };
    if value.starts_with('/') && !has_control_char(&value) {
        OwnStore::Valid(value)
    } else {
        OwnStore::Invalid
    }
}

fn with_store(
    environ: Option<&[String]>,
    name: &str,
    argv: Option<Vec<String>>,
) -> Option<Vec<String>> {
    let argv = argv?;
    match own_store(environ, name) {
        OwnStore::Invalid => None,
        OwnStore::Unset => Some(argv),
        OwnStore::Valid(dir) => {
            let mut out = Vec::with_capacity(argv.len() + 2);
            out.push("/usr/bin/env".to_owned());
            out.push(format!("{name}={dir}"));
            out.extend(argv);
            Some(out)
        }
    }
}

/// Resolves how the Claude or Codex process in front of `terminal` resumes its current
/// conversation (`agentResume`). Returns `None` for any other program.
#[must_use]
pub fn agent_resume(
    terminal: &FrontedTerminal,
    environ: Option<&[String]>,
    readers: &dyn ConversationReaders,
) -> Option<AgentResume> {
    let front = &terminal.foreground;
    let front_argv = terminal.foreground_argv();
    let candidate = ProcessCandidate {
        name: Some(front.name.clone()),
        argv0: front_argv.first().cloned(),
        argv: Some(front_argv.to_vec()),
    };

    if is_claude_process(&candidate) {
        let session = readers.claude(front);
        let raw_argv = session
            .as_deref()
            .and_then(|s| claude_resume_argv(front_argv, s, |p| readers.file_exists(p)));
        let argv = with_store(environ, "CLAUDE_CONFIG_DIR", raw_argv);
        return match (session, argv) {
            (Some(session), Some(argv)) => Some(AgentResume::Resume {
                key: format!("claude:{session}"),
                argv,
            }),
            _ => Some(AgentResume::Unknown),
        };
    }

    if is_codex_executable(front_argv) {
        let home = own_store(environ, "CODEX_HOME");
        let thread = match &home {
            OwnStore::Invalid => None,
            OwnStore::Unset => readers.codex(terminal, None),
            OwnStore::Valid(dir) => readers.codex(terminal, Some(dir.as_str())),
        };
        let raw_argv = thread
            .as_deref()
            .and_then(|t| readers.codex_resume_argv(front_argv, t));
        let argv = with_store(environ, "CODEX_HOME", raw_argv);
        return match (thread, argv) {
            (Some(thread), Some(argv)) => Some(AgentResume::Resume {
                key: format!("codex:{thread}"),
                argv,
            }),
            _ => Some(AgentResume::Unknown),
        };
    }

    None
}

/// Process inspection and PTY writing abstraction (`ResumeProcesses`).
pub trait ResumeProcesses {
    /// Reads the process environment as `NAME=value` entries.
    fn environ(&self, pid: i64) -> Option<Vec<String>>;

    /// Reads the terminal device path (`/dev/pts/N` or `/dev/ttysN`) for `pid`.
    fn tty(&self, pid: i64) -> Option<String>;

    /// Writes `text` non-blockingly into `tty`. Returns `true` iff the entire byte slice was written.
    fn write(&mut self, tty: &str, text: &str) -> bool;
}

/// Writes `text` into a PTY device (`writeTty`), opening with `O_WRONLY | O_NOCTTY | O_NONBLOCK`
/// via `libc::O_*` constants. On partial writes, terminates the OSC sequence with `\x1b\\` and
/// returns `false`.
#[must_use]
pub fn write_tty(tty: &str, text: &str) -> bool {
    #[cfg(unix)]
    {
        use std::fs::OpenOptions;
        use std::os::unix::fs::OpenOptionsExt;

        let Ok(mut file) = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open(tty)
        else {
            return false;
        };
        let bytes = text.as_bytes();
        match file.write(bytes) {
            Ok(n) if n == bytes.len() => true,
            _ => {
                let _ = file.write(b"\x1b\\");
                false
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (tty, text);
        false
    }
}

/// Checks whether a Linux `/proc/<pid>/fd/N` symlink target is a `/dev/pts/<digits>` device.
#[must_use]
pub fn is_linux_pts_path(target: &str) -> bool {
    let Some(rest) = target.strip_prefix("/dev/pts/") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

/// Formats a macOS `ttys<digits>` name as `/dev/ttys<digits>`, returning `None` otherwise.
#[must_use]
pub fn normalize_darwin_tty(tty: &str) -> Option<String> {
    let rest = tty.strip_prefix("ttys")?;
    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!("/dev/{tty}"))
    } else {
        None
    }
}

/// Linux `/proc`-based [`ResumeProcesses`] implementation (`linuxProcesses`).
#[derive(Debug, Clone)]
pub struct LinuxResumeProcesses {
    proc_root: std::path::PathBuf,
}

impl Default for LinuxResumeProcesses {
    fn default() -> Self {
        Self::new("/proc")
    }
}

impl LinuxResumeProcesses {
    /// Creates a Linux process inspector rooted at `proc_root` (default `/proc`).
    #[must_use]
    pub fn new(proc_root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
        }
    }
}

impl ResumeProcesses for LinuxResumeProcesses {
    fn environ(&self, pid: i64) -> Option<Vec<String>> {
        let pid_u32 = u32::try_from(pid).ok()?;
        read_linux_environ(
            pid_u32,
            ovis_herdr_env::env_traits::Platform::Linux,
            &self.proc_root,
        )
        .ok()
        .flatten()
    }

    fn tty(&self, pid: i64) -> Option<String> {
        if pid <= 0 {
            return None;
        }
        for fd in [0, 1, 2] {
            let link = self
                .proc_root
                .join(pid.to_string())
                .join("fd")
                .join(fd.to_string());
            if let Ok(target) = std::fs::read_link(&link) {
                if let Some(s) = target.to_str() {
                    if is_linux_pts_path(s) {
                        return Some(s.to_owned());
                    }
                }
            }
        }
        None
    }

    fn write(&mut self, tty: &str, text: &str) -> bool {
        write_tty(tty, text)
    }
}

/// Platform process-inspection strategy selected by [`platform_processes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformProcessesKind {
    Linux,
    Darwin,
}

/// Selects the host process-inspection strategy for `platform` (`platformProcesses`).
///
/// Returns `None` on Windows and unsupported platforms.
#[must_use]
pub const fn platform_processes(platform: Platform) -> Option<PlatformProcessesKind> {
    match platform {
        Platform::Linux => Some(PlatformProcessesKind::Linux),
        Platform::Darwin => Some(PlatformProcessesKind::Darwin),
        Platform::Win32 => None,
    }
}

/// Terminal record with `keep` flag as returned by `terminal.list` for [`ResumeReports`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumeTerminal {
    #[serde(flatten)]
    pub terminal: HcTerminal,
    #[serde(default)]
    pub keep: bool,
}

impl ResumeTerminal {
    /// Wraps an [`HcTerminal`] with its `keep` flag.
    #[must_use]
    pub const fn new(terminal: HcTerminal, keep: bool) -> Self {
        Self { terminal, keep }
    }
}

/// Minimal `hc` RPC interface required by [`ResumeReports`].
pub trait ResumeHcClient {
    fn hello(&self) -> Result<AdapterHelloInfo, HcError>;
    fn terminal_list(&self) -> Result<Vec<ResumeTerminal>, HcError>;
    fn terminal_get(&self, terminal: &str) -> Result<HcTerminal, HcError>;
}

/// Last report sent into a terminal (`Reported`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reported {
    pid: i64,
    key: Option<String>,
    sent: String,
}

struct SweepEntry {
    terminal: FrontedTerminal,
    environ: Option<Vec<String>>,
    resume: Option<AgentResume>,
}

/// Coordinates OSC 7577 resume reports for all kept local terminals (`ResumeReports`).
pub struct ResumeReports {
    reported: IndexMap<String, Reported>,
    failed: Option<String>,
    stopped: bool,
    warnings: Vec<String>,
}

impl Default for ResumeReports {
    fn default() -> Self {
        Self::new()
    }
}

impl ResumeReports {
    /// Creates a new [`ResumeReports`] coordinator.
    #[must_use]
    pub fn new() -> Self {
        Self {
            reported: IndexMap::new(),
            failed: None,
            stopped: false,
            warnings: Vec::new(),
        }
    }

    /// Marks the coordinator as stopped; no further reports will be written, even mid-sweep.
    pub fn stop(&mut self) {
        self.stopped = true;
    }

    /// Returns whether [`Self::stop`] has been called.
    #[must_use]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Returns deduplicated failure warnings recorded by [`Self::sweep`].
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Runs a single sweep across all live kept local terminals with foreground processes.
    ///
    /// A failure is logged once into [`Self::warnings`] until a subsequent sweep succeeds.
    pub fn sweep<H, P, F, N>(&mut self, hc: &H, processes: &mut P, mut resume_of: F, mut now_ms: N)
    where
        H: ResumeHcClient + ?Sized,
        P: ResumeProcesses + ?Sized,
        F: FnMut(&FrontedTerminal, Option<&[String]>) -> Result<Option<AgentResume>, String>,
        N: FnMut() -> u64,
    {
        match self.look(hc, processes, &mut resume_of, &mut now_ms) {
            Ok(()) => {
                self.failed = None;
            }
            Err(message) => {
                if self.failed.as_deref() != Some(message.as_str()) {
                    self.warnings
                        .push(format!("[herdr-core] resume reports: {message}"));
                    self.failed = Some(message);
                }
            }
        }
    }

    fn look<H, P, F, N>(
        &mut self,
        hc: &H,
        processes: &mut P,
        resume_of: &mut F,
        now_ms: &mut N,
    ) -> Result<(), String>
    where
        H: ResumeHcClient + ?Sized,
        P: ResumeProcesses + ?Sized,
        F: FnMut(&FrontedTerminal, Option<&[String]>) -> Result<Option<AgentResume>, String>,
        N: FnMut() -> u64,
    {
        let hello = hc.hello().map_err(|e| e.to_string())?;
        if !meets_min_version(&hello.version, RESUME_REPORT_MIN_VERSION) {
            return Ok(());
        }
        let terminals = hc.terminal_list().map_err(|e| e.to_string())?;
        let fronted: Vec<FrontedTerminal> = terminals
            .into_iter()
            .filter(|t| {
                !on_other_machine(&t.terminal.address)
                    && t.keep
                    && t.terminal.state == "live"
                    && t.terminal.pid.is_some()
                    && t.terminal.foreground.as_ref().is_some_and(|f| f.pid > 0)
            })
            .filter_map(|t| FrontedTerminal::from_terminal(t.terminal))
            .collect();

        let mut found: Vec<SweepEntry> = Vec::with_capacity(fronted.len());
        for terminal in &fronted {
            let environ = processes.environ(terminal.foreground.pid);
            let resume = match resume_of(terminal, environ.as_deref()) {
                Ok(res) => res,
                Err(_) => Some(AgentResume::Unknown),
            };
            found.push(SweepEntry {
                terminal: terminal.clone(),
                environ,
                resume,
            });
        }

        let mut shown: HashMap<String, usize> = HashMap::new();
        for entry in &found {
            if let Some(AgentResume::Resume { key, .. }) = &entry.resume {
                *shown.entry(key.clone()).or_insert(0) += 1;
            }
        }

        // Drop reports whose owning foreground process is no longer in front.
        self.reported.retain(|address, last| {
            fronted
                .iter()
                .any(|t| t.address() == address && t.foreground.pid == last.pid)
        });

        // Clears and duplicates go first so a moved conversation is never armed in two terminals.
        found.sort_by_key(|entry| match &entry.resume {
            Some(AgentResume::Unknown) => 0u8,
            Some(AgentResume::Resume { key, .. }) if shown.get(key).copied().unwrap_or(0) > 1 => {
                0u8
            }
            _ => 1u8,
        });

        let mut waiting: Vec<usize> = Vec::new();
        for (idx, entry) in found.iter().enumerate() {
            if self.report_one(entry, &shown, hc, processes, now_ms) {
                waiting.push(idx);
            }
        }
        for idx in waiting {
            let _ = self.report_one(&found[idx], &shown, hc, processes, now_ms);
        }
        Ok(())
    }

    /// Returns `true` when the report was `"held"` because another terminal still holds `key`.
    fn report_one<H, P, N>(
        &mut self,
        entry: &SweepEntry,
        shown: &HashMap<String, usize>,
        hc: &H,
        processes: &mut P,
        now_ms: &mut N,
    ) -> bool
    where
        H: ResumeHcClient + ?Sized,
        P: ResumeProcesses + ?Sized,
        N: FnMut() -> u64,
    {
        let Some(resume) = &entry.resume else {
            return false;
        };
        let address = entry.terminal.address().to_owned();
        let pid = entry.terminal.foreground.pid;
        let last = self.reported.get(&address);

        let is_clear = match resume {
            AgentResume::Unknown => true,
            AgentResume::Resume { key, .. } => shown.get(key).copied().unwrap_or(0) > 1,
        };

        if is_clear {
            let already_cleared = last.is_some_and(|l| l.pid == pid && l.key.is_none());
            if !already_cleared {
                let time = (now_ms() / 1000) as i64;
                let req = ResumeReport::clear(pid, time);
                if self.send(
                    &entry.terminal,
                    entry.environ.as_deref(),
                    &req,
                    hc,
                    processes,
                ) {
                    self.reported.insert(
                        address,
                        Reported {
                            pid,
                            key: None,
                            sent: "clear".to_owned(),
                        },
                    );
                }
            }
            return false;
        }

        let AgentResume::Resume { key, argv } = resume else {
            return false;
        };
        let cwd = entry.terminal.foreground_cwd();
        let sent = serde_json::to_string(&(argv, cwd)).unwrap_or_default();
        if last.is_some_and(|l| l.pid == pid && l.sent == sent) {
            return false;
        }

        if self
            .reported
            .iter()
            .any(|(other_addr, other)| other_addr != &address && other.key.as_deref() == Some(key))
        {
            return true;
        }

        let time = (now_ms() / 1000) as i64;
        let req = ResumeReport::command(pid, time, argv.clone(), cwd);
        if self.send(
            &entry.terminal,
            entry.environ.as_deref(),
            &req,
            hc,
            processes,
        ) {
            self.reported.insert(
                address,
                Reported {
                    pid,
                    key: Some(key.clone()),
                    sent,
                },
            );
        }
        false
    }

    fn send<H, P>(
        &self,
        terminal: &FrontedTerminal,
        environ: Option<&[String]>,
        report: &ResumeReport,
        hc: &H,
        processes: &mut P,
    ) -> bool
    where
        H: ResumeHcClient + ?Sized,
        P: ResumeProcesses + ?Sized,
    {
        let token = environ.and_then(|e| env_entry(e, "OSC7577_TOKEN"));
        let tty = processes.tty(report.pid);
        let own = terminal.terminal.pid.and_then(|p| processes.tty(p));
        let (Some(token), Some(tty), Some(own)) = (token, tty, own) else {
            return false;
        };
        if self.stopped || tty != own {
            return false;
        }
        if !report.is_clear() {
            let now = hc.terminal_get(terminal.address()).ok();
            let same_fg = now
                .and_then(|t| t.foreground)
                .is_some_and(|f| f.pid == report.pid);
            if !same_fg || self.stopped {
                return false;
            }
        }
        let Some(text) = resume_report(report, &token) else {
            return false;
        };
        processes.write(&tty, &text)
    }
}

impl FrontedTerminal {
    #[must_use]
    pub fn address(&self) -> &str {
        &self.terminal.address
    }
}
