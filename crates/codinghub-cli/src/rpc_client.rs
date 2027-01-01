//! UDS NDJSON RPC client for the codinghub core (pure `std`, zero runtime).
//!
//! Socket resolution mirrors `chub.mjs`: `CODINGHUB_CORE_SOCK` first, then
//! test isolation (`CODINGHUB_TEST=1` refuses the host socket), then
//! `${XDG_RUNTIME_DIR|/run/user/<uid>}/codinghub-core.sock`. Retries use
//! `[150, 300, 600, 900, 1200]` ms gated by `CHUB_CONNECT_RETRIES`.

use crate::lang;
use crate::locales;
use crate::util;
use codinghub_rpc_types::{RpcCaller, RpcRequest};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

pub use codinghub_rpc_types::CORE_PROTOCOL_VERSION;

/// Default single-RPC timeout in ms.
pub const DEFAULT_RPC_TIMEOUT_MS: u64 = 15_000;
/// Long-operation (ops/subcli/rotate/...) timeout in ms.
pub const DEFAULT_LONG_TIMEOUT_MS: u64 = 120_000;
/// `send --wait` RPC timeout floor in ms.
pub const DEFAULT_MAIL_WAIT_RPC_TIMEOUT_MS: u64 = 660_000;
/// Default connect retry delays in ms.
pub const DEFAULT_RETRY_DELAYS_MS: &[u64] = &[150, 300, 600, 900, 1200];

/// Resolves the core socket path, or `None` under test isolation.
pub fn resolve_socket(env: &HashMap<String, String>) -> Option<PathBuf> {
    if let Some(explicit) = util::env_nonempty(env, "CODINGHUB_CORE_SOCK") {
        return Some(PathBuf::from(explicit.trim()));
    }
    if util::env_nonempty(env, "CODINGHUB_TEST").is_some_and(|v| v.trim() == "1") {
        return None;
    }
    let runtime = util::env_nonempty(env, "XDG_RUNTIME_DIR")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("/run/user/{}", util::current_uid()));
    Some(PathBuf::from(runtime).join("codinghub-core.sock"))
}

/// Connect retry delays from `CHUB_CONNECT_RETRIES` (unset = default table).
pub fn retry_delays(env: &HashMap<String, String>) -> Vec<u64> {
    let raw = match util::env_nonempty(env, "CHUB_CONNECT_RETRIES") {
        Some(v) => v.to_string(),
        None => return DEFAULT_RETRY_DELAYS_MS.to_vec(),
    };
    match util::parse_int_prefix(&raw) {
        Some(n) if n > 0 => {
            let capped = usize::try_from(n).unwrap_or(usize::MAX);
            (0..capped)
                .map(|idx| DEFAULT_RETRY_DELAYS_MS[idx.min(DEFAULT_RETRY_DELAYS_MS.len() - 1)])
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Effective RPC timeout: `CHUB_RPC_TIMEOUT_MS` (positive) wins over the
/// per-call value, which wins over the 15s default.
pub fn effective_timeout_ms(env: &HashMap<String, String>, per_call: Option<u64>) -> u64 {
    if let Some(raw) = util::env_nonempty(env, "CHUB_RPC_TIMEOUT_MS")
        && let Some(v) = util::parse_int_prefix(raw)
            && v > 0 {
                return v as u64;
            }
    per_call.filter(|v| *v > 0).unwrap_or(DEFAULT_RPC_TIMEOUT_MS)
}

/// Failure modes of a single RPC call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcCallError {
    /// Transport-level failure (connect/timeout/bad JSON/closed).
    Transport { code: String, message: String },
    /// The core returned a structured error envelope.
    Rpc {
        code: String,
        message: String,
        exit_code: i32,
        details: Option<Value>,
    },
}

impl RpcCallError {
    /// Machine-readable code.
    pub fn code(&self) -> &str {
        match self {
            Self::Transport { code, .. } | Self::Rpc { code, .. } => code,
        }
    }
    /// Human-readable message.
    pub fn message(&self) -> &str {
        match self {
            Self::Transport { message, .. } | Self::Rpc { message, .. } => message,
        }
    }
    /// Non-empty `details.output` transcript carried by the error, if any
    /// (e.g. `mail.send --wait` dead-letter progress output).
    pub fn details_output(&self) -> Option<&str> {
        match self {
            Self::Rpc { details, .. } => details
                .as_ref()
                .and_then(|d| d.get("output"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty()),
            Self::Transport { .. } => None,
        }
    }
}

fn io_code(err: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::NotFound => "ENOENT".to_string(),
        ErrorKind::ConnectionRefused => "ECONNREFUSED".to_string(),
        ErrorKind::ConnectionReset => "ECONNRESET".to_string(),
        ErrorKind::TimedOut | ErrorKind::WouldBlock => "ETIMEDOUT".to_string(),
        ErrorKind::PermissionDenied => "EACCES".to_string(),
        _ => err.raw_os_error().map(|c| format!("E{c}")).unwrap_or_else(|| "ERR".to_string()),
    }
}

#[derive(Debug)]
struct SingleError {
    code: String,
    message: String,
    phase_connect: bool,
}

fn remaining_timeout(deadline: std::time::Instant, total_ms: u64, lang: &str) -> Result<Duration, SingleError> {
    let now = std::time::Instant::now();
    if now >= deadline {
        return Err(SingleError {
            code: "ETIMEDOUT".to_string(),
            message: locales::t(lang, "rpc.timeout", &[("timeoutMs", total_ms.to_string())]),
            phase_connect: false,
        });
    }
    Ok(deadline - now)
}

/// Owning raw-fd closer: drops close the fd, `mem::forget` hands
/// ownership to the returned `UnixStream`.
struct FdGuard(libc::c_int);

impl Drop for FdGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a live, exclusively-owned socket fd.
        unsafe {
            libc::close(self.0);
        }
    }
}

/// Connects to the UDS `socket` without ever blocking past `deadline`
/// (C1414 #9): a `SOCK_NONBLOCK` socket plus `poll(POLLOUT)` bounded by
/// the shared attempt `Instant`, then `SO_ERROR` is checked after
/// writability. Blocking `UnixStream::connect` could otherwise stall
/// in the kernel backlog beyond `--timeout-ms`. On success the
/// `O_NONBLOCK` flag is cleared so the caller's std read/write
/// timeouts apply as before. Connect-phase failures keep
/// `phase_connect: true` so the ENOENT/ECONNREFUSED retry policy in
/// [`call_rpc`] is unchanged.
fn connect_with_deadline(
    socket: &Path,
    deadline: std::time::Instant,
    timeout_ms: u64,
    lang: &str,
) -> Result<UnixStream, SingleError> {
    let make_timeout = || SingleError {
        code: "ETIMEDOUT".to_string(),
        message: locales::t(lang, "rpc.timeout", &[("timeoutMs", timeout_ms.to_string())]),
        phase_connect: true,
    };
    let path_bytes = socket.as_os_str().as_bytes();
    if path_bytes.contains(&0) {
        return Err(SingleError {
            code: "EINVAL".to_string(),
            message: "socket path contains a NUL byte".to_string(),
            phase_connect: true,
        });
    }
    // SAFETY: zero-initialised `sockaddr_un`; only `sun_family` and the
    // `sun_path` bytes below `path_bytes.len()` (NUL-terminated by the
    // zero fill) are written before the connect call.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path_bytes.len() >= addr.sun_path.len() {
        return Err(SingleError {
            code: "ENAMETOOLONG".to_string(),
            message: format!("socket path too long: {}", socket.display()),
            phase_connect: true,
        });
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, src) in addr.sun_path.iter_mut().zip(path_bytes.iter()) {
        *dst = *src as libc::c_char;
    }
    // SAFETY: plain socket creation; checked immediately below.
    let raw_fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(SingleError {
            code: io_code(&err),
            message: err.to_string(),
            phase_connect: true,
        });
    }
    let guard = FdGuard(raw_fd);
    let raw = guard.0;
    // SAFETY: `guard` keeps `raw` open for the whole call; `addr` is a
    // fully-initialised `sockaddr_un` for its full size.
    let rc = unsafe {
        libc::connect(
            raw,
            &addr as *const libc::sockaddr_un as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(SingleError {
                code: io_code(&err),
                message: err.to_string(),
                phase_connect: true,
            });
        }
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(make_timeout());
            }
            let remaining = deadline.duration_since(now);
            // Ceil to whole ms so poll never rounds the wait down to 0
            // while time still remains (nor overshoots by >1ms).
            let poll_ms = i32::try_from(remaining.as_nanos().div_ceil(1_000_000))
                .unwrap_or(i32::MAX);
            let mut pfd = libc::pollfd {
                fd: raw,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: single valid pollfd pointing at the live socket.
            let prc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
            if prc == 0 {
                return Err(make_timeout());
            }
            if prc < 0 {
                let poll_err = std::io::Error::last_os_error();
                if poll_err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(SingleError {
                    code: io_code(&poll_err),
                    message: poll_err.to_string(),
                    phase_connect: true,
                });
            }
            break;
        }
        // Writable (or error/hangup): the real connect outcome is in
        // SO_ERROR — 0 means connected, anything else is the errno.
        let mut so_error: libc::c_int = 0;
        let mut so_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: valid fd and out-params for the SO_ERROR query.
        let grc = unsafe {
            libc::getsockopt(
                raw,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut so_error as *mut libc::c_int as *mut libc::c_void,
                &mut so_len,
            )
        };
        if grc < 0 {
            let err = std::io::Error::last_os_error();
            return Err(SingleError {
                code: io_code(&err),
                message: err.to_string(),
                phase_connect: true,
            });
        }
        if so_error != 0 {
            let err = std::io::Error::from_raw_os_error(so_error);
            return Err(SingleError {
                code: io_code(&err),
                message: err.to_string(),
                phase_connect: true,
            });
        }
    }
    // Clear O_NONBLOCK so std's set_read/write_timeout semantics apply
    // to the subsequent blocking write/read.
    // SAFETY: `raw` is the live connected socket owned by `guard`.
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL, 0) };
    if flags < 0
        || unsafe { libc::fcntl(raw, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0
    {
        let err = std::io::Error::last_os_error();
        return Err(SingleError {
            code: io_code(&err),
            message: err.to_string(),
            phase_connect: true,
        });
    }
    std::mem::forget(guard);
    // SAFETY: `raw` is a connected unix stream socket whose ownership
    // was transferred by forgetting the guard.
    Ok(unsafe { UnixStream::from_raw_fd(raw) })
}

fn single_attempt(socket: &Path, payload: &str, timeout_ms: u64, lang: &str) -> Result<Value, SingleError> {
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut stream = connect_with_deadline(socket, deadline, timeout_ms, lang)?;
    let write_rem = remaining_timeout(deadline, timeout_ms, lang)?;
    let _ = stream.set_write_timeout(Some(write_rem));
    if let Err(e) = stream.write_all(payload.as_bytes()).and_then(|()| stream.flush()) {
        let timed_out = matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock);
        return Err(SingleError {
            code: io_code(&e),
            message: if timed_out {
                locales::t(lang, "rpc.timeout", &[("timeoutMs", timeout_ms.to_string())])
            } else {
                e.to_string()
            },
            phase_connect: false,
        });
    }
    let read_rem = remaining_timeout(deadline, timeout_ms, lang)?;
    let _ = stream.set_read_timeout(Some(read_rem));
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => {
            // EOF: a partial final line is still a frame (Node `end` handler).
            if line.trim().is_empty() {
                Err(SingleError {
                    code: "ECONNRESET".to_string(),
                    message: locales::t(lang, "rpc.closedBeforeResponse", &[]),
                    phase_connect: false,
                })
            } else {
                parse_line(&line, lang)
            }
        }
        Ok(_) => parse_line(&line, lang),
        Err(e) => {
            let timed_out = matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock);
            if timed_out && !line.trim().is_empty() {
                return parse_line(&line, lang);
            }
            Err(SingleError {
                code: io_code(&e),
                message: if timed_out {
                    locales::t(lang, "rpc.timeout", &[("timeoutMs", timeout_ms.to_string())])
                } else {
                    e.to_string()
                },
                phase_connect: false,
            })
        }
    }
}

fn parse_line(line: &str, lang: &str) -> Result<Value, SingleError> {
    serde_json::from_str::<Value>(line.trim()).map_err(|e| SingleError {
        code: "BAD_RESPONSE".to_string(),
        message: locales::t(lang, "rpc.badJson", &[("message", e.to_string())]),
        phase_connect: false,
    })
}

/// Builds the caller block shared by every RPC request.
pub fn build_caller(env: &HashMap<String, String>, cwd: &std::path::Path, lang_str: &str) -> RpcCaller {
    RpcCaller {
        pid: Some(std::process::id()),
        cwd: Some(cwd.to_string_lossy().into_owned()),
        hc_terminal_id: util::env_nonempty(env, "HC_TERMINAL_ID").map(str::to_string),
        subcli_job: util::env_nonempty(env, "CODINGHUB_SUBCLI_JOB").map(str::to_string),
        lang: Some(lang_str.to_string()),
        ..Default::default()
    }
}

/// Performs one RPC call with connect retries. On `Ok` the `result` payload
/// is returned verbatim.
#[allow(clippy::too_many_arguments)]
pub fn call_rpc(
    env: &HashMap<String, String>,
    socket: &std::path::Path,
    method: &str,
    params: Value,
    per_call_timeout_ms: Option<u64>,
    idempotency_key: Option<String>,
    lang: &str,
    cwd: &std::path::Path,
) -> Result<Value, RpcCallError> {
    let timeout_ms = effective_timeout_ms(env, per_call_timeout_ms);
    let delays = retry_delays(env);
    let request = RpcRequest::<Value> {
        v: CORE_PROTOCOL_VERSION,
        id: serde_json::json!(format!("req-{}-{}", std::process::id(), util::now_ms())),
        method: method.to_string(),
        caller: Some(build_caller(env, cwd, lang)),
        idempotency_key,
        timeout_ms: per_call_timeout_ms.filter(|v| *v > 0),
        params,
        extra: Default::default(),
    };
    let payload = format!("{}\n", serde_json::to_string(&request).unwrap_or_default());
    let mut last: Option<SingleError> = None;
    for attempt in 0..=delays.len() {
        match single_attempt(socket, &payload, timeout_ms, lang) {
            Ok(response) => return interpret_response(&response, lang),
            Err(err) => {
                let retryable = err.phase_connect && (err.code == "ENOENT" || err.code == "ECONNREFUSED");
                last = Some(err);
                if !retryable || attempt >= delays.len() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(delays[attempt]));
            }
        }
    }
    let err = last.unwrap_or(SingleError { code: "ERR".to_string(), message: "unknown rpc error".to_string(), phase_connect: false });
    Err(RpcCallError::Transport { code: err.code, message: err.message })
}

fn interpret_response(response: &Value, lang: &str) -> Result<Value, RpcCallError> {
    let ok = response.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if ok {
        return Ok(response.get("result").cloned().unwrap_or(Value::Null));
    }
    let error = response.get("error").cloned().unwrap_or(Value::Null);
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("INTERNAL_ERROR")
        .to_string();
    let mut message = error
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| locales::t(lang, "error.rpcFailureFallback", &[("code", code.clone())]));
    if code == "SUBCLI_FORBIDDEN"
        && !message.contains("Forbidden inside a subcli job")
        && !message.contains("subcli 任务内禁止调用")
    {
        message = locales::t(lang, "error.subcliForbiddenPrefix", &[("message", message)]);
    }
    let exit_code = match error.get("exitCode").and_then(Value::as_i64) {
        Some(v) => i32::try_from(v).unwrap_or(1),
        None => codinghub_rpc_types::exit_code_for_code(&code).unwrap_or(1),
    };
    let details = error
        .get("details")
        .cloned()
        .filter(|v| !v.is_null());
    Err(RpcCallError::Rpc { code, message, exit_code, details })
}

/// Re-derives the display language for raw RPC errors when the caller did
/// not pin one (keeps `lang::resolve_lang` the single source of truth).
pub fn display_lang(env: &HashMap<String, String>) -> String {
    lang::resolve_lang(env, None).lang
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixListener;

    #[test]
    fn connect_with_deadline_succeeds_and_clears_nonblock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("core.sock");
        let _listener = UnixListener::bind(&sock).expect("bind");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let stream =
            connect_with_deadline(&sock, deadline, 2_000, "en").expect("connect within deadline");
        // SAFETY: the stream is alive here; F_GETFL only reads flags.
        let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFL, 0) };
        assert!(flags >= 0, "F_GETFL failed");
        assert_eq!(
            flags & libc::O_NONBLOCK,
            0,
            "O_NONBLOCK must be cleared so std timeouts apply"
        );
    }

    #[test]
    fn connect_with_deadline_missing_socket_is_retryable_enoent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("missing.sock");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let err = connect_with_deadline(&sock, deadline, 2_000, "en")
            .expect_err("missing socket must fail");
        assert_eq!(err.code, "ENOENT");
        assert!(err.phase_connect, "ENOENT stays retryable like blocking connect");
    }
}
