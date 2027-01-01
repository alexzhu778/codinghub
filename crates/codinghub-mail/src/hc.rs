//! `m1b`: 1:1 port of `scripts/hc.mjs` — herdr-core (`hc`) shared channel.
//!
//! Real terminal I/O: spawns the real `hc`/`herdr-core` binary with a clean
//! environment (G-010) and falls back to the plain NDJSON JSON-RPC line
//! protocol over `herdr-core.sock` when the CLI lock file is read-only
//! (sandbox fallback), exactly mirroring the JS module.
//!
//! JS exports mirrored:
//! - `CLEAN_ENV` → [`clean_env`]
//! - `CORE_SOCK` → [`core_sock`]
//! - `resolveHcBin` → [`resolve_hc_bin`]
//! - `HC_BIN` → [`hc_bin`]
//! - `hc` → [`hc`] / [`hc_with_bin`]
//! - `isLockReadonly` → [`is_lock_readonly`]
//! - `hcRpc` → [`hc_rpc`] / [`hc_rpc_with_sock`]
//! - `ANSI_RE` / `stripAnsi` → [`strip_ansi`]
//! - `parseHcTerminal` → [`parse_hc_terminal`]
//! - `hcGet` → [`hc_get`] / [`hc_get_with`]
//! - `hcCoreReachable` → [`hc_core_reachable`]
//! - `collectAncestorPids` → [`collect_ancestor_pids`]
//! - `resolveFromProcAncestry` → [`resolve_from_proc_ancestry`]

use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1b";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/hc.mjs";

/// Current wall-clock time in milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and never fails.
    unsafe { libc::getuid() }
}

/// Real system home directory from the passwd database (`getpwuid_r` for the
/// current uid, retrying with a larger buffer on `ERANGE`).
///
/// This is deliberately passwd-only: `$HOME` is not consulted and no
/// home guess derived from the USER variable is ever fabricated. Callers that need JS
/// `os.homedir()` semantics check `$HOME` first and fall back to this.
/// Returns an empty string when the passwd lookup fails.
pub fn system_home_dir() -> String {
    // SAFETY: `getpwuid_r` with a caller-provided buffer is thread-safe. The
    // passwd struct and buffer stay alive until the home path is copied out;
    // `pw_dir` points into the buffer. `ERANGE` means the buffer was too
    // small, so it is grown and the lookup retried.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let mut buf: Vec<u8> = vec![0; 4096];
        loop {
            let rc = libc::getpwuid_r(
                uid(),
                &mut pwd,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            );
            if rc == 0 && !result.is_null() && !pwd.pw_dir.is_null() {
                return std::ffi::CStr::from_ptr(pwd.pw_dir)
                    .to_string_lossy()
                    .into_owned();
            }
            if rc == libc::ERANGE && buf.len() < 1_048_576 {
                buf.resize(buf.len() * 2, 0);
                continue;
            }
            return String::new();
        }
    }
}

fn home_dir() -> String {
    if let Ok(h) = std::env::var("HOME") {
        let h = h.trim();
        if !h.is_empty() {
            return h.to_string();
        }
    }
    system_home_dir()
}

/// Clean environment handed to every `hc` subprocess (JS `CLEAN_ENV`, G-010):
/// only `HOME`, a fixed `PATH`, and `XDG_RUNTIME_DIR` survive spawning, so a
/// caller with a scrubbed/poisoned environment cannot break `hc` lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanEnv {
    /// User home directory.
    pub home: String,
    /// Fixed minimal `PATH`.
    pub path: String,
    /// `/run/user/<uid>`.
    pub xdg_runtime_dir: String,
}

/// Builds the JS `CLEAN_ENV` value (`HOME` from the user database /
/// environment, fixed `PATH`, `/run/user/<uid>`).
pub fn clean_env() -> CleanEnv {
    let xdg_runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| format!("/run/user/{}", uid()));
    CleanEnv { home: home_dir(), path: "/usr/local/bin:/usr/bin:/bin".to_string(), xdg_runtime_dir }
}

/// Core socket path (JS `CORE_SOCK`): `$HC_SOCKET` when set, otherwise
/// `<XDG_RUNTIME_DIR>/herdr-core/default.sock`.
pub fn core_sock() -> PathBuf {
    core_sock_with(&|k| std::env::var(k).ok())
}

/// [`core_sock`] with an injectable environment lookup (for tests).
pub fn core_sock_with<F: Fn(&str) -> Option<String>>(get_env: &F) -> PathBuf {
    if let Some(s) = get_env("HC_SOCKET").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        return PathBuf::from(s);
    }
    let xdg = get_env("XDG_RUNTIME_DIR").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| clean_env().xdg_runtime_dir);
    PathBuf::from(xdg).join("herdr-core").join("default.sock")
}

/// Resolves the `hc` binary (JS `resolveHcBin`): `$HC_BIN` wins when it
/// exists (a set-but-missing `$HC_BIN` yields `None`, never a fallback);
/// otherwise the first existing `hc` on `PATH`, then
/// `~/.local/bin/hc`, then `~/.local/bin/herdr-core`.
pub fn resolve_hc_bin() -> Option<PathBuf> {
    resolve_hc_bin_with(&|k| std::env::var(k).ok(), &home_dir())
}

/// [`resolve_hc_bin`] with injectable environment/home (for tests).
pub fn resolve_hc_bin_with<F: Fn(&str) -> Option<String>>(
    get_env: &F,
    home: &str,
) -> Option<PathBuf> {
    if let Some(bin) = get_env("HC_BIN") {
        let bin = bin.trim();
        if !bin.is_empty() {
            let p = PathBuf::from(bin);
            return p.exists().then_some(p);
        }
    }
    let default_path = "/usr/local/bin:/usr/bin:/bin".to_string();
    let path_var = get_env("PATH").unwrap_or(default_path);
    let mut candidates: Vec<PathBuf> = path_var
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| PathBuf::from(d).join("hc"))
        .collect();
    candidates.push(PathBuf::from(home).join(".local/bin/hc"));
    candidates.push(PathBuf::from(home).join(".local/bin/herdr-core"));
    candidates.into_iter().find(|c| c.exists())
}

fn hc_bin_cached() -> &'static Option<PathBuf> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(resolve_hc_bin)
}

/// The resolved `hc` binary, resolved once per process (JS `HC_BIN`).
pub fn hc_bin() -> Option<&'static Path> {
    hc_bin_cached().as_deref()
}

/// Result of one `hc` CLI invocation (JS `{ status, out, err, error }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HcResult {
    /// Process exit status (1 on spawn failure/timeout, mirroring JS `?? 1`).
    pub status: i32,
    /// Trimmed stdout.
    pub out: String,
    /// Trimmed stderr.
    pub err: String,
    /// Spawn/timeout error message; `None` when the process ran (JS `error: null`).
    pub error: Option<String>,
}

impl HcResult {
    /// Whether the invocation ran and exited 0 without a transport error.
    pub fn is_ok(&self) -> bool {
        self.error.is_none() && self.status == 0
    }
}

/// Runs `hc` with the clean environment and a bounded timeout (JS `hc`).
/// Returns the JS missing-binary shape when no binary resolves.
pub fn hc(args: &[String], timeout_ms: u64) -> HcResult {
    hc_with_bin(hc_bin(), args, timeout_ms)
}

/// [`hc`] with an explicit binary (tests inject a fake `hc` script here;
/// never silently falls back when an explicit-but-missing binary is given).
pub fn hc_with_bin(bin: Option<&Path>, args: &[String], timeout_ms: u64) -> HcResult {
    let Some(bin) = bin else {
        return HcResult {
            status: 127,
            out: String::new(),
            err: "未找到 hc/herdr-core 可执行（设 HC_BIN 指定）".to_string(),
            error: Some("未找到 hc/herdr-core".to_string()),
        };
    };
    let env = clean_env();
    let mut cmd = Command::new(bin);
    cmd.args(args).env_clear().env("HOME", &env.home).env("PATH", &env.path)
        .env("XDG_RUNTIME_DIR", &env.xdg_runtime_dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(sock) = std::env::var("HC_SOCKET").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        cmd.env("HC_SOCKET", sock);
    }
    let child = cmd.spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            let msg = e.to_string();
            return HcResult {
                status: 1,
                out: String::new(),
                err: msg.clone(),
                error: Some(msg),
            };
        }
    };
    // Drain stdout and stderr concurrently so output >64KiB never deadlocks
    // the child process before exit (matching Node's spawnSync pipe handling).
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = out_reader.join().unwrap_or_default();
                let stderr = err_reader.join().unwrap_or_default();
                return HcResult {
                    status: status.code().unwrap_or(1),
                    out: String::from_utf8_lossy(&stdout).trim().to_string(),
                    err: String::from_utf8_lossy(&stderr).trim().to_string(),
                    error: None,
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let stdout = out_reader.join().unwrap_or_default();
                    let stderr = err_reader.join().unwrap_or_default();
                    let msg = format!("hc 调用超时（{timeout_ms}ms）");
                    return HcResult {
                        status: 1,
                        out: String::from_utf8_lossy(&stdout).trim().to_string(),
                        err: String::from_utf8_lossy(&stderr).trim().to_string(),
                        error: Some(msg),
                    };
                }
                std::thread::sleep(Duration::from_millis(4));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                let msg = e.to_string();
                return HcResult {
                    status: 1,
                    out: String::new(),
                    err: msg.clone(),
                    error: Some(msg),
                };
            }
        }
    }
}

/// Whether an `hc` failure is the sandbox read-only `core.lock` failure
/// (JS `isLockReadonly`): retry over the raw socket instead of the CLI.
pub fn is_lock_readonly(r: &HcResult) -> bool {
    let hay = format!("{}\n{}", r.err, r.out).to_ascii_lowercase();
    hay.contains("read-only file system") || hay.contains("cannot open core lock")
}

/// One JSON-RPC call for [`hc_rpc`] (JS `{ method, params }`).
#[derive(Debug, Clone, PartialEq)]
pub struct HcRpcCall {
    /// RPC method name.
    pub method: String,
    /// RPC params object.
    pub params: Value,
}

/// Sandbox fallback (JS `hcRpc`): when `~/.local/state` is read-only and the
/// `hc` CLI cannot take `core.lock`, speak the plain JSON-RPC line protocol
/// directly on `herdr-core.sock`: `hello{id:0}` then one request per call,
/// collecting `result`s in order. Errors surface the server message.
pub fn hc_rpc(calls: &[HcRpcCall], timeout_ms: u64) -> Result<Vec<Value>, String> {
    hc_rpc_with_sock(&core_sock(), calls, timeout_ms)
}

/// [`hc_rpc`] against an explicit socket path (tests / `HC_SOCKET`).
pub fn hc_rpc_with_sock(
    sock_path: &Path,
    calls: &[HcRpcCall],
    timeout_ms: u64,
) -> Result<Vec<Value>, String> {
    if !sock_path.exists() {
        return Err(format!("hc socket 不存在: {}", sock_path.display()));
    }
    let mut stream =
        UnixStream::connect(sock_path).map_err(|e| format!("hc socket 连接失败: {e}"))?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let set_timeouts = |stream: &UnixStream| {
        let remain = deadline.saturating_duration_since(Instant::now());
        let t = remain.clamp(Duration::from_millis(10), Duration::from_millis(500));
        let _ = stream.set_read_timeout(Some(t));
        let _ = stream.set_write_timeout(Some(t));
    };
    set_timeouts(&stream);
    let hello = serde_json::json!({ "jsonrpc": "2.0", "id": 0, "method": "hello", "params": {} });
    stream
        .write_all(format!("{hello}\n").as_bytes())
        .map_err(|e| format!("hc socket 写入失败: {e}"))?;
    let mut buf: Vec<u8> = Vec::new();
    let mut idx: i64 = 0;
    let mut results: Vec<Value> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        // Drain every complete line already buffered.
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&line).trim().to_string();
            if line.is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(id) = msg
                .get("id")
                .and_then(Value::as_i64)
                .or_else(|| msg.get("id").and_then(Value::as_u64).map(|u| u as i64))
            else {
                continue;
            };
            if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
                let text = err
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| err.to_string());
                return Err(text);
            }
            if id > 0 {
                results.push(msg.get("result").cloned().unwrap_or(Value::Null));
            }
            idx += 1;
            if idx > calls.len() as i64 {
                return Ok(results);
            }
            if idx >= 1 {
                let c = &calls[(idx - 1) as usize];
                let req = serde_json::json!({
                    "jsonrpc": "2.0", "id": idx, "method": c.method, "params": c.params,
                });
                set_timeouts(&stream);
                stream
                    .write_all(format!("{req}\n").as_bytes())
                    .map_err(|e| format!("hc socket 写入失败: {e}"))?;
            }
        }
        if Instant::now() >= deadline {
            return Err("hc socket RPC 超时".to_string());
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Err("hc socket 已关闭".to_string()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                set_timeouts(&stream);
                continue;
            }
            Err(e) => return Err(format!("hc socket 读取失败: {e}")),
        }
    }
}

/// Strips ANSI escape sequences and carriage returns (JS `stripAnsi` with
/// `ANSI_RE`): CSI sequences, OSC sequences (BEL- or ST-terminated), and
/// single-character ESC sequences are removed; all `\r` are removed.
/// Unterminated CSI/OSC sequences are left as plain literal text (the ESC is
/// kept and the rest is copied verbatim, never swallowed).
pub fn strip_ansi(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                // CSI: params (0x30..=0x3f), intermediates (0x20..=0x2f),
                // then a final byte 0x40..=0x7e (JS `ANSI_RE` classes).
                let mut j = i + 2;
                while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
                    j += 1;
                }
                while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
                    i = j + 1;
                } else {
                    // Unterminated CSI: keep the ESC as literal text.
                    out.push(b);
                    i += 1;
                }
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                // OSC: until BEL or ESC-backslash. An ESC that does not start
                // ST, or end-of-input, means the sequence is unterminated and
                // must stay literal instead of swallowing the rest.
                let mut j = i + 2;
                let mut end: Option<usize> = None;
                while j < bytes.len() {
                    if bytes[j] == 0x07 {
                        end = Some(j + 1);
                        break;
                    }
                    if bytes[j] == 0x1b {
                        if j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                            end = Some(j + 2);
                        }
                        break;
                    }
                    j += 1;
                }
                if let Some(end) = end {
                    i = end;
                } else {
                    out.push(b);
                    i += 1;
                }
                continue;
            }
            if i + 1 < bytes.len() && (0x40..=0x5f).contains(&bytes[i + 1]) {
                i += 2;
                continue;
            }
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'\r' {
            i += 1;
            continue;
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parsed `hc get` terminal view (JS `parseHcTerminal`). `argv`/`fg_argv`
/// are space-joined (JS `join(' ')` on arrays, `String(...)` otherwise).
#[derive(Debug, Clone, PartialEq)]
pub struct HcTerminal {
    /// Terminal address.
    pub address: Option<String>,
    /// Terminal name.
    pub name: Option<String>,
    /// Raw herdr state.
    pub state: Option<String>,
    /// Terminal pid.
    pub pid: Option<i64>,
    /// Space-joined argv.
    pub argv: String,
    /// Foreground pid (`foreground.pid`).
    pub fg_pid: Option<i64>,
    /// Space-joined foreground argv.
    pub fg_argv: String,
    /// Raw status object (retained verbatim; `decideStatus` reads it).
    pub status: Option<Value>,
    /// Status timestamp ms (`status_ms`).
    pub status_ms: Option<i64>,
    /// Herdr labels.
    pub labels: Map<String, Value>,
    /// Working directory.
    pub cwd: Option<String>,
}

fn value_to_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| match x {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(" "),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Parses a raw `hc get` JSON object (JS `parseHcTerminal`).
pub fn parse_hc_terminal(j: &Value) -> HcTerminal {
    let fg = j.get("foreground");
    let labels = j
        .get("labels")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    HcTerminal {
        address: j.get("address").and_then(Value::as_str).map(str::to_string),
        name: j.get("name").and_then(Value::as_str).map(str::to_string),
        state: j.get("state").and_then(Value::as_str).map(str::to_string),
        pid: j.get("pid").and_then(Value::as_i64),
        argv: value_to_string(j.get("argv")),
        fg_pid: fg.and_then(|f| f.get("pid")).and_then(Value::as_i64),
        fg_argv: value_to_string(fg.and_then(|f| f.get("argv"))),
        status: match j.get("status") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.clone()),
        },
        status_ms: j
            .get("status_ms")
            .and_then(Value::as_i64)
            .or_else(|| j.get("statusMs").and_then(Value::as_i64)),
        labels,
        cwd: j.get("cwd").and_then(Value::as_str).map(str::to_string),
    }
}

fn hc_get_not_found(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    if t.contains("no terminal") || t.contains("不存在") || t.contains("未找到终端") {
        return true;
    }
    // Contiguous `not[_\s-]?found` (I-085: never match `"not ok, found x"`).
    for (i, _) in t.match_indices("not") {
        let rest = &t[i + 3..];
        let after_sep = match rest.chars().next() {
            Some(c) if c == '_' || c == '-' || c.is_whitespace() => &rest[c.len_utf8()..],
            _ => rest,
        };
        if after_sep.starts_with("found") {
            return true;
        }
    }
    false
}

/// Outcome of `hc get` (JS discriminated returns folded into one struct):
/// exactly one of `terminal` / `error` is meaningful; `not_found` keeps the
/// I-085 distinction (deleted terminal ≠ herdr-core down).
#[derive(Debug, Clone, PartialEq)]
pub struct HcGetOutcome {
    /// Parsed terminal on success.
    pub terminal: Option<HcTerminal>,
    /// Error message on failure.
    pub error: Option<String>,
    /// Whether the failure means "terminal does not exist".
    pub not_found: bool,
    /// Raw CLI result (retained for diagnostics, as in JS `raw`).
    pub raw: HcResult,
}

/// `hc get <term>` (JS `hcGet`).
pub fn hc_get(term: &str) -> HcGetOutcome {
    hc_get_with(hc_bin(), term)
}

/// [`hc_get`] with an explicit binary (tests).
pub fn hc_get_with(bin: Option<&Path>, term: &str) -> HcGetOutcome {
    let r = hc_with_bin(bin, &["get".to_string(), term.to_string()], 20_000);
    parse_hc_get_result(r)
}

/// Parses a raw `hc get <term>` [`HcResult`] into [`HcGetOutcome`].
/// Shared by [`hc_get_with`] and `ChannelContext::hc_get` so injected fake
/// `hc` runners go through the exact same parser (`I-085` `not_found` semantics).
pub fn parse_hc_get_result(r: HcResult) -> HcGetOutcome {
    if let Some(e) = &r.error {
        return HcGetOutcome {
            terminal: None,
            error: Some(e.clone()),
            not_found: false,
            raw: r,
        };
    }
    if r.status != 0 && hc_get_not_found(&format!("{}\n{}", r.err, r.out)) {
        return HcGetOutcome {
            terminal: None,
            error: Some("not_found".to_string()),
            not_found: true,
            raw: r,
        };
    }
    match serde_json::from_str::<Value>(&r.out) {
        Ok(j) => {
            if let Some(err) = j.get("error").filter(|e| !e.is_null()) {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| "not_found".to_string());
                let not_found = hc_get_not_found(&msg);
                return HcGetOutcome {
                    terminal: None,
                    error: Some(msg),
                    not_found,
                    raw: r,
                };
            }
            HcGetOutcome {
                terminal: Some(parse_hc_terminal(&j)),
                error: None,
                not_found: false,
                raw: r,
            }
        }
        Err(_) => {
            let snippet: String = format!("{}{}", r.err, r.out).chars().take(80).collect();
            HcGetOutcome {
                terminal: None,
                error: Some(format!("hc get 输出非 JSON: {snippet}")),
                not_found: false,
                raw: r,
            }
        }
    }
}

/// Whether herdr-core is actually alive (JS `hcCoreReachable`, I-085): only
/// a successful `hc ls --json` yielding a `terminals` array counts.
pub fn hc_core_reachable(timeout_ms: u64) -> bool {
    hc_core_reachable_with(hc_bin(), timeout_ms)
}

/// [`hc_core_reachable`] with an explicit binary (tests).
pub fn hc_core_reachable_with(bin: Option<&Path>, timeout_ms: u64) -> bool {
    let r = hc_with_bin(bin, &["ls".to_string(), "--json".to_string()], timeout_ms);
    if r.error.is_some() || r.status != 0 {
        return false;
    }
    match serde_json::from_str::<Value>(&r.out) {
        Ok(j) => j.get("terminals").is_some_and(Value::is_array),
        Err(_) => false,
    }
}

/// Collects ancestor pids by walking `/proc/<pid>/stat` ppid links (JS
/// `collectAncestorPids`): start pid inclusive, up to 40 hops, stopping at
/// pid 1 / cycles / unreadable stat files. Defeats `env -i` wiping
/// `HC_TERMINAL_ID` identity bypasses.
pub fn collect_ancestor_pids(start_pid: u32, proc_root: &Path) -> BTreeSet<u32> {
    let mut pids = BTreeSet::new();
    let mut cur = start_pid;
    for _ in 0..40 {
        if cur <= 1 || !pids.insert(cur) {
            break;
        }
        let stat_path = proc_root.join(cur.to_string()).join("stat");
        let Ok(stat) = std::fs::read_to_string(&stat_path) else {
            break;
        };
        let Some(rp) = stat.rfind(')') else { break };
        let fields: Vec<&str> = stat[rp + 1..].split_whitespace().collect();
        // After `)`: state(0) ppid(1) ...
        let Some(ppid) = fields.get(1).and_then(|f| f.parse::<u32>().ok()) else {
            break;
        };
        if ppid <= 1 || ppid == cur {
            break;
        }
        cur = ppid;
    }
    pids
}

/// Minimal roster member view needed for proc-ancestry resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterMemberRef {
    /// Roster role/name.
    pub role: String,
    /// Roster `hcTerm` (name or address), if mapped.
    pub hc_term: Option<String>,
}

/// Successful proc-ancestry resolution (JS `{ role, hcTerm, inHc, via }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcResolution {
    /// Resolved role (or terminal name/address when unmapped).
    pub role: String,
    /// Resolved hc terminal.
    pub hc_term: Option<String>,
    /// Always `true` on success.
    pub in_hc: bool,
    /// Always `"proc"`.
    pub via: String,
    /// Terminal present but unmapped to a roster seat.
    pub unmapped: bool,
}

fn resolve_from_ls(
    members: &[RosterMemberRef],
    ancestors: &BTreeSet<u32>,
    raw_terms: &[Value],
) -> Option<ProcResolution> {
    for raw in raw_terms {
        let t = parse_hc_terminal(raw);
        let hit = t
            .pid
            .is_some_and(|p| p > 0 && ancestors.contains(&(p as u32)))
            || t.fg_pid
                .is_some_and(|p| p > 0 && ancestors.contains(&(p as u32)));
        if !hit {
            continue;
        }
        if let Some(m) = members
            .iter()
            .find(|m| m.hc_term.is_some() && (m.hc_term == t.name || m.hc_term == t.address))
        {
            return Some(ProcResolution {
                role: m.role.clone(),
                hc_term: m.hc_term.clone(),
                in_hc: true,
                via: "proc".to_string(),
                unmapped: false,
            });
        }
        let term = t.name.clone().or_else(|| t.address.clone());
        return Some(ProcResolution {
            role: term.clone().unwrap_or_else(|| "unknown_hc".to_string()),
            hc_term: term,
            in_hc: true,
            via: "proc".to_string(),
            unmapped: true,
        });
    }
    None
}

/// Resolves the caller's terminal/role from the `/proc` ancestor chain when
/// `$HC_TERMINAL_ID` was wiped (JS `resolveFromProcAncestry`): matches any
/// `hc ls` terminal `pid`/`fgPid` against the ancestor set; falls back to
/// `terminal.list` over the raw socket when the CLI lock is read-only or no
/// binary exists. Terminal absent/unmapped never guesses `human`.
pub fn resolve_from_proc_ancestry(
    members: &[RosterMemberRef],
    proc_root: &Path,
    start_pid: u32,
) -> Option<ProcResolution> {
    resolve_from_proc_ancestry_with(members, proc_root, start_pid, hc_bin(), &core_sock())
}

/// [`resolve_from_proc_ancestry`] with explicit binary/socket (tests).
pub fn resolve_from_proc_ancestry_with(
    members: &[RosterMemberRef],
    proc_root: &Path,
    start_pid: u32,
    bin: Option<&Path>,
    sock: &Path,
) -> Option<ProcResolution> {
    let ancestors = collect_ancestor_pids(start_pid, proc_root);
    if ancestors.is_empty() {
        return None;
    }
    let mut raw_terms: Vec<Value> = Vec::new();
    let ls = hc_with_bin(bin, &["ls".to_string()], 10_000);
    if ls.error.is_none() && ls.status == 0 {
        if let Ok(j) = serde_json::from_str::<Value>(&ls.out)
            && let Some(a) = j.get("terminals").and_then(Value::as_array)
        {
            raw_terms = a.clone();
        }
    } else if (is_lock_readonly(&ls) || bin.is_none())
        && let Ok(mut res) = hc_rpc_with_sock(
            sock,
            &[HcRpcCall {
                method: "terminal.list".to_string(),
                params: serde_json::json!({}),
            }],
            10_000,
        )
    {
        let first = res.pop().unwrap_or(Value::Null);
        raw_terms = first
            .get("terminals")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| {
                if first.is_array() {
                    first.as_array().cloned().unwrap_or_default()
                } else {
                    Vec::new()
                }
            });
    }
    resolve_from_ls(members, &ancestors, &raw_terms)
}

/// Pure proc-ancestry matching against pre-fetched `hc ls` JSON (test seam
/// plus reuse by `codinghub-lifecycle` which may cache the terminal list).
pub fn resolve_from_proc_ls(
    members: &[RosterMemberRef],
    proc_root: &Path,
    start_pid: u32,
    ls_json: &Value,
) -> Option<ProcResolution> {
    let ancestors = collect_ancestor_pids(start_pid, proc_root);
    if ancestors.is_empty() {
        return None;
    }
    let terms = ls_json
        .get("terminals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    resolve_from_ls(members, &ancestors, &terms)
}

/// Read-only `hc` subcommands allowed through the clean-env proxy (I-021):
/// the proxy must never become a send bypass.
pub const READONLY_HC_SUBCOMMANDS: &[&str] = &[
    "ls",
    "get",
    "read",
    "who",
    "version",
    "--version",
    "-V",
    "--help",
    "-h",
];

/// Whether `cmd` is an allowed read-only proxy subcommand.
pub fn is_readonly_hc_subcommand(cmd: &str) -> bool {
    READONLY_HC_SUBCOMMANDS.contains(&cmd)
}

/// Clean-env read-only proxy entry (JS CLI block): prints usage/denial to
/// stderr and returns 2 for empty/disallowed invocations; otherwise runs the
/// real `hc` and mirrors stdout/stderr plus its exit code (127 when the
/// binary is missing). Kept as a library function; binary wiring is the
/// caller's (this crate has no `main`).
pub fn readonly_proxy(args: &[String]) -> i32 {
    let Some(first) = args.first() else {
        eprintln!("用法：hc <ls|get|read> [参数...]");
        return 2;
    };
    if !is_readonly_hc_subcommand(first) {
        eprintln!("✗ 权限拒绝：仅供只读状态核查（允许: ls / get / read）；发信请走正式邮局通道");
        return 2;
    }
    let r = hc(args, 60_000);
    if !r.out.is_empty() {
        println!("{}", r.out);
    }
    if !r.err.is_empty() {
        eprintln!("{}", r.err);
    }
    if hc_bin().is_none() { 127 } else { r.status }
}
