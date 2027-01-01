//! `m1c`: 1:1 port of `scripts/mail/channels/claude-socket.mjs`.
//!
//! JS exports mirrored:
//! - `meta` (`ClaudeSocketChannel::meta` / `channel_meta`)
//! - `validateParams` (`validate_params`)
//! - `probe` (`ClaudeSocketChannel::probe` / `probe_channel`)
//! - `deliver` (`ClaudeSocketChannel::deliver` / `deliver_channel`)
//! - `idle` (`ClaudeSocketChannel::idle` / `idle_channel`)
//! - `inject` (`ClaudeSocketChannel::inject` / `inject_channel`)
//! - `claudeSocketSendViaProc` (`claude_socket_send_via_proc`)

use crate::channel::{
    ChannelContext, ChannelMeta, ChannelOutcome, ChannelProbe, MailChannel, PayloadKind,
};
use crate::hc::HcTerminal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::net::Shutdown;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const CLAUDE_SOCKET_DISABLE_ENV: &str = "CODINGHUB_DISABLE_CLAUDE_SOCKET";
pub const CLAUDE_SOCKET_ENV: &str = "CLAUDE_CODE_MESSAGING_SOCKET";
pub const CLAUDE_SOCKET_MIN_PID_ROOT: u32 = 3;
pub const CLAUDE_SOCKET_TIMEOUT_MS: u64 = 5_000;

const HARD_REJECT_REASONS: &[&str] = &[
    "enoent",
    "econnrefused",
    "test_disabled",
    "mock_hc_env",
    "terminal_absent",
    "env_missing",
    "invalid_pid_root",
    "disabled",
    "invalid_params",
    "empty_text",
];

/// Validated parameters for `claude-socket` (mirrors JS `meta.params`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeSocketParams {
    pub enabled: bool,
    pub ack_timeout_ms: u64,
    pub visible_timeout_ms: u64,
}

impl Default for ClaudeSocketParams {
    fn default() -> Self {
        Self {
            enabled: true,
            ack_timeout_ms: 1_000,
            visible_timeout_ms: 5_000,
        }
    }
}

/// Terminal process info used for `/proc`-based socket discovery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcTerminalInfo {
    pub state: String,
    pub pid: Option<u32>,
    pub fg_pid: Option<u32>,
    pub status_state: Option<String>,
    pub error: Option<String>,
}

/// Options for `claude_socket_send_via_proc`.
#[derive(Debug, Clone)]
pub struct ProcSocketOpts {
    pub proc_root: PathBuf,
    pub xdg_runtime_dir: Option<PathBuf>,
    pub cc_socks_dir: Option<PathBuf>,
    pub timeout_ms: u64,
}

impl Default for ProcSocketOpts {
    fn default() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            xdg_runtime_dir: None,
            cc_socks_dir: None,
            timeout_ms: CLAUDE_SOCKET_TIMEOUT_MS,
        }
    }
}

/// Result of a low-level Unix socket write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SocketSendResult {
    pub ok: bool,
    /// `true` when bytes were already written (or write failed mid-stream / timed out waiting for ack).
    pub uncertain: bool,
    pub reason: Option<String>,
    pub socket_path: Option<String>,
    pub ack: Option<Value>,
}

impl SocketSendResult {
    pub fn ok(socket_path: Option<String>, ack: Option<Value>) -> Self {
        Self {
            ok: true,
            uncertain: false,
            reason: None,
            socket_path,
            ack,
        }
    }

    pub fn rejected(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            uncertain: false,
            reason: Some(reason.into()),
            socket_path: None,
            ack: None,
        }
    }

    pub fn uncertain(reason: impl Into<String>, socket_path: Option<String>) -> Self {
        Self {
            ok: false,
            uncertain: true,
            reason: Some(reason.into()),
            socket_path,
            ack: None,
        }
    }
}

/// Static metadata for `claude-socket`.
pub fn channel_meta() -> ChannelMeta {
    ChannelMeta {
        name: "claude-socket",
        needs: &[],
    }
}

/// Strict parameter validation (mirrors JS `validateParams`).
/// Wrong types, out-of-range numbers, and unknown keys always return `Err`.
pub fn validate_params(params: &Map<String, Value>) -> Result<ClaudeSocketParams, Vec<String>> {
    let mut errors = Vec::new();
    let mut out = ClaudeSocketParams::default();

    for (key, value) in params {
        match key.as_str() {
            "enabled" => match value.as_bool() {
                Some(v) => out.enabled = v,
                None => errors.push("enabled: expected boolean".to_string()),
            },
            "ackTimeoutMs" => match parse_finite_number(value) {
                Some(n) => {
                    if n < 100.0 {
                        errors.push("ackTimeoutMs: below minimum 100".to_string());
                    } else if n > 30_000.0 {
                        errors.push("ackTimeoutMs: above maximum 30000".to_string());
                    } else {
                        out.ack_timeout_ms = n.round() as u64;
                    }
                }
                None => errors.push("ackTimeoutMs: expected number".to_string()),
            },
            "visibleTimeoutMs" => match parse_finite_number(value) {
                Some(n) => {
                    if n < 500.0 {
                        errors.push("visibleTimeoutMs: below minimum 500".to_string());
                    } else if n > 60_000.0 {
                        errors.push("visibleTimeoutMs: above maximum 60000".to_string());
                    } else {
                        out.visible_timeout_ms = n.round() as u64;
                    }
                }
                None => errors.push("visibleTimeoutMs: expected number".to_string()),
            },
            other => errors.push(format!("{other}: unknown parameter")),
        }
    }

    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

fn parse_finite_number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite())
}

pub fn sanitize_reason_code(raw: &str) -> String {
    let lowered = raw.trim().to_ascii_lowercase();
    let mut out = String::with_capacity(lowered.len());
    let mut last_underscore = false;
    for ch in lowered.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == ':' {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore && !out.is_empty() {
            out.push('_');
            last_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "failed".to_string()
    } else {
        trimmed
    }
}

fn is_hard_reject(reason: &str) -> bool {
    HARD_REJECT_REASONS.contains(&reason)
}

fn resolve_claude_socks_dir(
    xdg_runtime_dir: Option<&Path>,
    cc_socks_dir: Option<&Path>,
    env: &std::collections::BTreeMap<String, String>,
) -> Option<PathBuf> {
    if let Some(dir) = cc_socks_dir
        && !dir.as_os_str().is_empty()
    {
        return Some(dir.to_path_buf());
    }
    if let Some(dir) = env
        .get("CODINGHUB_CLAUDE_SOCK_DIR")
        .cloned()
        .or_else(|| std::env::var("CODINGHUB_CLAUDE_SOCK_DIR").ok())
    {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let runtime = xdg_runtime_dir
        .map(Path::to_path_buf)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            env.get("XDG_RUNTIME_DIR")
                .cloned()
                .or_else(|| std::env::var("XDG_RUNTIME_DIR").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| {
            let uid = unsafe { libc::getuid() };
            PathBuf::from(format!("/run/user/{uid}"))
        });
    Some(runtime.join("cc-socks"))
}

fn read_cmdline(pid: u32, proc_root: &Path) -> String {
    let path = proc_root.join(pid.to_string()).join("cmdline");
    fs::read(path)
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .replace('\0', " ")
                .trim()
                .to_string()
        })
        .unwrap_or_default()
}

fn read_proc_env_var(pid: u32, key: &str, proc_root: &Path) -> Option<String> {
    let path = proc_root.join(pid.to_string()).join("environ");
    let bytes = fs::read(path).ok()?;
    let prefix = format!("{key}=");
    for part in bytes.split(|&b| b == 0) {
        if let Ok(s) = std::str::from_utf8(part)
            && let Some(val) = s.strip_prefix(&prefix)
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn descendant_pids(parent_pid: u32, proc_root: &Path) -> Vec<u32> {
    let mut parents: HashMap<u32, u32> = HashMap::new();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        let stat_path = proc_root.join(name_str).join("stat");
        let Ok(stat) = fs::read_to_string(stat_path) else {
            continue;
        };
        let Some(rp) = stat.rfind(')') else {
            continue;
        };
        let rest = stat[rp + 1..].trim();
        let mut parts = rest.split_whitespace();
        let _state = parts.next();
        if let Some(ppid_str) = parts.next()
            && let Ok(ppid) = ppid_str.parse::<u32>()
        {
            parents.insert(pid, ppid);
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut frontier = vec![parent_pid];
    for _ in 0..32 {
        if frontier.is_empty() {
            break;
        }
        let mut next = Vec::new();
        for (&pid, &ppid) in &parents {
            if frontier.contains(&ppid) && pid != parent_pid && seen.insert(pid) {
                out.push(pid);
                next.push(pid);
            }
        }
        next.sort_unstable();
        frontier = next;
    }
    out
}

fn candidate_pids(roots: &[u32], proc_root: &Path) -> Vec<u32> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for &pid in roots {
        if pid > 0 && seen.insert(pid) {
            out.push(pid);
        }
    }
    for &root_pid in roots {
        for pid in descendant_pids(root_pid, proc_root) {
            if read_cmdline(pid, proc_root)
                .to_ascii_lowercase()
                .contains("claude")
                && seen.insert(pid)
            {
                out.push(pid);
            }
        }
    }
    out
}

fn discover_socket_from_proc(
    info: &ProcTerminalInfo,
    opts: &ProcSocketOpts,
    env: &std::collections::BTreeMap<String, String>,
) -> Result<PathBuf, &'static str> {
    if std::env::var(CLAUDE_SOCKET_DISABLE_ENV).ok().as_deref() == Some("1")
        || env.get(CLAUDE_SOCKET_DISABLE_ENV).map(String::as_str) == Some("1")
    {
        return Err("test_disabled");
    }
    if env.contains_key("HC_BIN") || std::env::var_os("HC_BIN").is_some() {
        return Err("mock_hc_env");
    }
    if info.error.is_some() || info.state != "live" {
        return Err("terminal_absent");
    }
    let mut roots = Vec::new();
    if let Some(fg) = info.fg_pid
        && fg > 0
    {
        roots.push(fg);
    }
    if let Some(pid) = info.pid
        && pid > 0
        && !roots.contains(&pid)
    {
        roots.push(pid);
    }
    if roots.is_empty() || roots.iter().any(|&p| p < CLAUDE_SOCKET_MIN_PID_ROOT) {
        return Err("invalid_pid_root");
    }

    let candidates = candidate_pids(&roots, &opts.proc_root);
    if let Some(socks_dir) = resolve_claude_socks_dir(
        opts.xdg_runtime_dir.as_deref(),
        opts.cc_socks_dir.as_deref(),
        env,
    ) {
        for &pid in &candidates {
            if !opts.proc_root.join(pid.to_string()).exists() {
                continue;
            }
            let sock_path = socks_dir.join(format!("{pid}.sock"));
            if let Ok(meta) = fs::symlink_metadata(&sock_path)
                && meta.file_type().is_socket()
            {
                return Ok(sock_path);
            }
        }
    }
    for &pid in &candidates {
        if let Some(sock) = read_proc_env_var(pid, CLAUDE_SOCKET_ENV, &opts.proc_root) {
            return Ok(PathBuf::from(sock));
        }
    }
    Err("env_missing")
}

fn connect_unix_with_timeout(path: &Path, timeout: Duration) -> std::io::Result<UnixStream> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    let bytes = path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "unix socket path invalid or too long",
        ));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            addr.sun_path.as_mut_ptr() as *mut u8,
            bytes.len(),
        );
    }
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1)
        as libc::socklen_t;
    let rc = unsafe {
        libc::connect(
            fd,
            (&addr as *const libc::sockaddr_un) as *const libc::sockaddr,
            addr_len,
        )
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINPROGRESS)
            && err.raw_os_error() != Some(libc::EAGAIN)
        {
            unsafe { libc::close(fd) };
            return Err(err);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                unsafe { libc::close(fd) };
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "unix connect timeout",
                ));
            }
            let wait_ms = rem.as_millis().min(i32::MAX as u128).max(1) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            let prc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if prc < 0 {
                let pe = std::io::Error::last_os_error();
                if pe.kind() == ErrorKind::Interrupted {
                    continue;
                }
                unsafe { libc::close(fd) };
                return Err(pe);
            }
            if prc == 0 {
                unsafe { libc::close(fd) };
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "unix connect timeout",
                ));
            }
            let mut so_err: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let grc = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&mut so_err as *mut libc::c_int) as *mut libc::c_void,
                    &mut len,
                )
            };
            if grc < 0 {
                let ge = std::io::Error::last_os_error();
                unsafe { libc::close(fd) };
                return Err(ge);
            }
            if so_err != 0 {
                unsafe { libc::close(fd) };
                return Err(std::io::Error::from_raw_os_error(so_err));
            }
            break;
        }
    }
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Low-level Unix domain socket delivery implementing the 078 O1 wire protocol:
/// `{"type":"user","message":{"role":"user","content":<text>}}\n`.
/// Writes one JSON line over Unix domain socket (`claude-socket` protocol, `C1430` / `C1431` #2 / `C1444` #5).
/// Legacy behavior: peer does not send an ack; after writing the line and waiting full ~300ms
/// (ignoring peer data or early EOF, failing only on socket error), returns `queued`.
pub fn claude_socket_write(
    socket_path: &Path,
    text: &str,
    timeout_ms: u64,
) -> SocketSendResult {
    let sock_str = socket_path.to_string_lossy().to_string();
    let timeout = Duration::from_millis(timeout_ms.max(1));
    let started = Instant::now();

    let mut stream = match connect_unix_with_timeout(socket_path, timeout) {
        Ok(s) => s,
        Err(err) => {
            let reason = match err.kind() {
                ErrorKind::NotFound => "enoent".to_string(),
                ErrorKind::ConnectionRefused => "econnrefused".to_string(),
                ErrorKind::PermissionDenied => "eacces".to_string(),
                ErrorKind::TimedOut | ErrorKind::WouldBlock => "connect_timeout".to_string(),
                _ => sanitize_reason_code(&err.to_string()),
            };
            return SocketSendResult::rejected(reason);
        }
    };

    let write_rem = timeout.saturating_sub(started.elapsed());
    if write_rem.is_zero() {
        return SocketSendResult::rejected("connect_timeout");
    }
    let _ = stream.set_write_timeout(Some(write_rem));
    let _ = stream.set_read_timeout(Some(write_rem));

    let line = format!(
        "{}\n",
        json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": text,
            }
        })
    );
    let payload_bytes = line.as_bytes();

    // Write payload — mid-write failures report uncertain (`unknown`) per C1430.
    let mut written = 0usize;
    while written < payload_bytes.len() {
        match stream.write(&payload_bytes[written..]) {
            Ok(0) => {
                return SocketSendResult::uncertain(
                    "ack_lost:write_zero",
                    Some(sock_str),
                );
            }
            Ok(n) => written += n,
            Err(err) => {
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                let reason = match err.kind() {
                    ErrorKind::WouldBlock | ErrorKind::TimedOut => "ack_timeout".to_string(),
                    ErrorKind::BrokenPipe => "ack_lost:epipe".to_string(),
                    ErrorKind::ConnectionReset => "ack_lost:econnreset".to_string(),
                    _ => format!("ack_lost:{}", sanitize_reason_code(&err.to_string())),
                };
                return SocketSendResult::uncertain(reason, Some(sock_str));
            }
        }
    }
    if let Err(err) = stream.flush() {
        let reason = match err.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut => "ack_timeout".to_string(),
            _ => format!("ack_lost:{}", sanitize_reason_code(&err.to_string())),
        };
        return SocketSendResult::uncertain(reason, Some(sock_str));
    }

    // Half-close write side so the peer sees EOF on the single-line message.
    let _ = stream.shutdown(Shutdown::Write);

    // Legacy 078 O1 protocol (`C1444` #5, `claude-socket.mjs:271-297`): wait the full ~300ms
    // window even if the peer sends data or closes early (EOF); fail only on socket error.
    let wait_deadline = Instant::now() + Duration::from_millis(300);
    let mut buf = [0u8; 64];
    loop {
        let rem = wait_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(rem));
        match std::io::Read::read(&mut stream, &mut buf) {
            Ok(0) => {
                // Peer closed cleanly early; still honor full 300ms legacy wait.
                let left = wait_deadline.saturating_duration_since(Instant::now());
                if !left.is_zero() {
                    std::thread::sleep(left);
                }
                break;
            }
            Ok(_) => {
                // Peer data ignored; keep waiting until 300ms window elapses.
                continue;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break;
            }
            Err(err) => {
                let reason = match err.kind() {
                    ErrorKind::ConnectionReset => "ack_lost:econnreset".to_string(),
                    ErrorKind::BrokenPipe => "ack_lost:epipe".to_string(),
                    _ => format!("ack_lost:{}", sanitize_reason_code(&err.to_string())),
                };
                return SocketSendResult::uncertain(reason, Some(sock_str));
            }
        }
    }

    SocketSendResult::ok(
        Some(sock_str),
        Some(json!({
            "via": "claude-socket",
            "ackMs": started.elapsed().as_millis() as u64,
        })),
    )
}

/// Mirrors JS `claudeSocketSendViaProc(ctx, term, text, opts)`.
pub fn claude_socket_send_via_proc(
    info: &ProcTerminalInfo,
    text: &str,
    opts: &ProcSocketOpts,
    env: &std::collections::BTreeMap<String, String>,
) -> SocketSendResult {
    match discover_socket_from_proc(info, opts, env) {
        Ok(sock_path) => claude_socket_write(&sock_path, text, opts.timeout_ms),
        Err(reason) => SocketSendResult::rejected(reason),
    }
}

fn hc_terminal_to_proc_info(t: &HcTerminal) -> ProcTerminalInfo {
    ProcTerminalInfo {
        state: t.state.clone().unwrap_or_default(),
        pid: t.pid.and_then(|v| u32::try_from(v).ok()),
        fg_pid: t.fg_pid.and_then(|v| u32::try_from(v).ok()),
        status_state: t
            .status
            .as_ref()
            .and_then(|v| v.get("state"))
            .and_then(Value::as_str)
            .map(str::to_string),
        error: None,
    }
}

/// Live terminal lookup via `m1b` `ctx.hc_get(term)` (C1431 #1: never use stale snapshots or explicit socket paths).
fn live_terminal_info(ctx: &ChannelContext) -> Option<ProcTerminalInfo> {
    let term = ctx
        .terminal
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let outcome = ctx.hc_get(term);
    if let Some(err) = outcome.error {
        return Some(ProcTerminalInfo {
            state: String::new(),
            pid: None,
            fg_pid: None,
            status_state: None,
            error: Some(err),
        });
    }
    outcome.terminal.as_ref().map(hc_terminal_to_proc_info)
}

fn proc_opts_from_ctx(ctx: &ChannelContext, ack_timeout_ms: u64) -> ProcSocketOpts {
    let mut opts = ProcSocketOpts {
        timeout_ms: ack_timeout_ms,
        ..Default::default()
    };
    if let Some(ref p) = ctx.proc_root {
        opts.proc_root = p.clone();
    }
    if let Some(ref p) = ctx.xdg_runtime_dir {
        opts.xdg_runtime_dir = Some(p.clone());
    }
    if let Some(ref p) = ctx.cc_socks_dir {
        opts.cc_socks_dir = Some(p.clone());
    }
    opts
}

/// Channel implementation for `claude-socket` (owned by `m1c`).
pub struct ClaudeSocketChannel;

impl MailChannel for ClaudeSocketChannel {
    fn meta(&self) -> ChannelMeta {
        channel_meta()
    }

    fn validate_params(&self, params: &Map<String, Value>) -> Result<(), String> {
        validate_params(params)
            .map(|_| ())
            .map_err(|errs| errs.join("; "))
    }

    fn probe(&self, ctx: &ChannelContext) -> ChannelProbe {
        let p = match validate_params(&ctx.params) {
            Ok(p) => p,
            Err(errs) => {
                return ChannelProbe {
                    available: false,
                    reason: Some("invalid_params".to_string()),
                    details: Some(json!({ "errors": errs })),
                };
            }
        };
        if !p.enabled {
            return ChannelProbe::unavailable("disabled");
        }

        // C1431 #1: always discover socket live from target terminal's /proc tree; never allow explicit socket paths.
        let Some(info) = live_terminal_info(ctx) else {
            return ChannelProbe::unavailable("terminal_absent");
        };
        let opts = proc_opts_from_ctx(ctx, p.ack_timeout_ms);
        match discover_socket_from_proc(&info, &opts, &ctx.env) {
            Ok(sock) => ChannelProbe {
                available: true,
                reason: None,
                details: Some(json!({ "socketPath": sock.to_string_lossy() })),
            },
            Err(reason) => ChannelProbe::unavailable(reason),
        }
    }

    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
        let p = match validate_params(&ctx.params) {
            Ok(p) => p,
            Err(errs) => {
                let mut out = ChannelOutcome::failed("claude-socket", "invalid_params");
                out.details = Some(json!({ "errors": errs }));
                return out;
            }
        };
        if !p.enabled {
            return ChannelOutcome::failed("claude-socket", "disabled");
        }
        if ctx.payload_kind == PayloadKind::RawCommand {
            return ChannelOutcome::failed("claude-socket", "raw_command_unsupported");
        }
        if ctx.payload.is_empty() {
            return ChannelOutcome::failed("claude-socket", "empty_text");
        }

        if ctx.is_cancelled() {
            return ChannelOutcome::failed("claude-socket", "cancelled");
        }
        // C1431 #1: live /proc discovery every delivery; never use explicit socket path or cached snapshot.
        let opts = proc_opts_from_ctx(ctx, ctx.remaining_ms(p.ack_timeout_ms).min(p.ack_timeout_ms).max(1));
        let send_res = if let Some(info) = live_terminal_info(ctx) {
            if ctx.is_cancelled() {
                return ChannelOutcome::failed("claude-socket", "cancelled");
            }
            claude_socket_send_via_proc(&info, &ctx.payload, &opts, &ctx.env)
        } else {
            SocketSendResult::rejected("terminal_absent")
        };

        if send_res.ok {
            let mut out = ChannelOutcome::delivered("claude-socket", send_res.ack);
            if let Some(sock) = send_res.socket_path {
                out.details = Some(json!({ "socketPath": sock }));
            }
            return out;
        }

        let reason = send_res
            .reason
            .as_deref()
            .map(sanitize_reason_code)
            .unwrap_or_else(|| "failed".to_string());

        if send_res.uncertain || !is_hard_reject(&reason) {
            let mut out = ChannelOutcome::uncertain("claude-socket", reason);
            if let Some(sock) = send_res.socket_path {
                out.details = Some(json!({ "socketPath": sock }));
            }
            out
        } else {
            ChannelOutcome::failed("claude-socket", reason)
        }
    }

    fn idle(&self, ctx: &ChannelContext) -> Option<bool> {
        let Ok(p) = validate_params(&ctx.params) else {
            return Some(false);
        };
        if !p.enabled {
            return Some(false);
        }
        // C1431 #4: live terminal check; missing/non-live terminal => not idle; only `idle` | `done` count as idle.
        let Some(info) = live_terminal_info(ctx) else {
            return Some(false);
        };
        if info.error.is_some() || info.state != "live" {
            return Some(false);
        }
        let st = info
            .status_state
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        Some(matches!(st.as_str(), "idle" | "done"))
    }

    fn inject(&self, _ctx: &ChannelContext) -> Result<Option<Value>, String> {
        Ok(Some(json!({
            "argv": [],
            "env": {},
            "files": [],
        })))
    }
}
