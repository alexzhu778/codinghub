//! `m1c`: 1:1 port of `scripts/mail/channels/codex-app-server.mjs` + `assets/ws-uds.mjs`.
//!
//! JS exports mirrored:
//! - `meta` (`CodexAppServerChannel::meta` / `channel_meta`)
//! - `validateParams` (`validate_params`)
//! - `extractRemoteFromArgv` (`extract_remote_from_argv`)
//! - `resetInFlightState` (`reset_in_flight_state`)
//! - `probe` (`CodexAppServerChannel::probe`)
//! - `deliver` (`CodexAppServerChannel::deliver`)
//! - `idle` (`CodexAppServerChannel::idle` / `idle_detailed`)
//! - `inject` (`CodexAppServerChannel::inject` / `inject_for_launch`)

use crate::channel::{ChannelContext, ChannelMeta, ChannelOutcome, ChannelProbe, MailChannel};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const LAUNCH_PATHS: &[&str] = &["panel", "revive", "rotate"];
const ACTIVE_TURN_STATUSES: &[&str] = &["inProgress", "in_progress", "running", "pending"];


/// Validated parameters for `codex-app-server` (mirrors JS `meta.params` + control keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexAppServerParams {
    pub enabled: bool,
    pub ack_timeout_ms: u64,
    pub visible_timeout_ms: u64,
    pub connect_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub socket_dir: String,
    // Control keys
    pub support: Option<String>,
    pub endpoint: Option<String>,
    pub app_server_url: Option<String>,
    pub seat_key: Option<String>,
    pub thread_id: Option<String>,
    pub project_root: Option<String>,
}

impl Default for CodexAppServerParams {
    fn default() -> Self {
        Self {
            enabled: true,
            ack_timeout_ms: 1_000,
            visible_timeout_ms: 5_000,
            connect_timeout_ms: 3_000,
            idle_timeout_ms: 90_000,
            socket_dir: String::new(),
            support: None,
            endpoint: None,
            app_server_url: None,
            seat_key: None,
            thread_id: None,
            project_root: None,
        }
    }
}

/// Detailed idle result mirroring JS `idle()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexIdleResult {
    pub idle: bool,
    pub source: String,
    pub status: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
struct InFlightTurn {
    turn_id: Option<String>,
    thread_id: Option<String>,
    #[allow(dead_code)]
    endpoint: String,
    #[allow(dead_code)]
    started_at_ms: u64,
}

fn in_flight_map() -> &'static Mutex<HashMap<String, InFlightTurn>> {
    static MAP: OnceLock<Mutex<HashMap<String, InFlightTurn>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Mirrors JS `resetInFlightState()` for unit test isolation.
pub fn reset_in_flight_state() {
    if let Ok(mut guard) = in_flight_map().lock() {
        guard.clear();
    }
}

/// Computes all 3 in-flight lookup keys (`C1444` #12):
/// 1) seat (`seat:<seat_key>`)
/// 2) session (`session:<thread_id>`)
/// 3) endpoint + session (`<endpoint>#<thread_id>`, plus `<endpoint>#<seat_key>`)
fn in_flight_keys(seat_key: &str, endpoint: &str, thread_id: Option<&str>) -> Vec<String> {
    let mut keys = Vec::with_capacity(4);
    if !seat_key.is_empty() {
        keys.push(format!("seat:{seat_key}"));
        keys.push(format!("{endpoint}#{seat_key}"));
    }
    if let Some(tid) = thread_id.map(str::trim).filter(|s| !s.is_empty()) {
        keys.push(format!("session:{tid}"));
        keys.push(format!("{endpoint}#{tid}"));
    }
    keys
}

fn get_in_flight(seat_key: &str, endpoint: &str, thread_id: Option<&str>) -> Option<InFlightTurn> {
    let guard = in_flight_map().lock().ok()?;
    // 1) endpoint+session, 2) session (matches even if endpoint spelling differs), 3) endpoint+seat,
    // 4) seat (matches when stored endpoint matches, avoiding cross-endpoint parallel test bleed).
    if let Some(tid) = thread_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(f) = guard.get(&format!("{endpoint}#{tid}")) {
            return Some(f.clone());
        }
        if let Some(f) = guard.get(&format!("session:{tid}")) {
            return Some(f.clone());
        }
    }
    if !seat_key.is_empty() {
        if let Some(f) = guard.get(&format!("{endpoint}#{seat_key}")) {
            return Some(f.clone());
        }
        if let Some(f) = guard.get(&format!("seat:{seat_key}"))
            && f.endpoint == endpoint
        {
            return Some(f.clone());
        }
    }
    None
}

fn set_in_flight(seat_key: &str, endpoint: &str, thread_id: Option<&str>, flight: InFlightTurn) {
    if let Ok(mut guard) = in_flight_map().lock() {
        for k in in_flight_keys(seat_key, endpoint, thread_id) {
            guard.insert(k, flight.clone());
        }
    }
}

fn clear_in_flight(seat_key: &str, endpoint: &str, thread_id: Option<&str>) {
    if let Ok(mut guard) = in_flight_map().lock() {
        let direct_keys = in_flight_keys(seat_key, endpoint, thread_id);
        let mut matched: Vec<(Option<String>, Option<String>, u64)> = Vec::new();
        for k in &direct_keys {
            if let Some(f) = guard.get(k) {
                matched.push((f.turn_id.clone(), f.thread_id.clone(), f.started_at_ms));
            }
        }
        for k in &direct_keys {
            guard.remove(k);
        }
        // C1455 #3: remove EVERY key pointing to the same turn (e.g. when the
        // same server was addressed as `127.0.0.1` vs `localhost`).
        if !matched.is_empty() {
            guard.retain(|_, f| {
                !matched.iter().any(|(tid, th, ts)| {
                    match (tid, &f.turn_id) {
                        (Some(a), Some(b)) => a == b,
                        _ => th == &f.thread_id && *ts == f.started_at_ms,
                    }
                })
            });
        }
    }
}

/// Static metadata for `codex-app-server`.
pub fn channel_meta() -> ChannelMeta {
    ChannelMeta {
        name: "codex-app-server",
        needs: &[],
    }
}

fn parse_finite_number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite())
}

/// Strict parameter validation (mirrors JS `validateParams`).
pub fn validate_params(params: &Map<String, Value>) -> Result<CodexAppServerParams, Vec<String>> {
    let mut errors = Vec::new();
    let mut out = CodexAppServerParams::default();

    for (key, value) in params {
        match key.as_str() {
            "enabled" => match value.as_bool() {
                Some(v) => out.enabled = v,
                None => errors.push("enabled: expected boolean".to_string()),
            },
            "ackTimeoutMs" => match parse_finite_number(value) {
                Some(n) if n < 100.0 => errors.push("ackTimeoutMs: below minimum 100".to_string()),
                Some(n) if n > 30_000.0 => {
                    errors.push("ackTimeoutMs: above maximum 30000".to_string())
                }
                Some(n) => out.ack_timeout_ms = n.round() as u64,
                None => errors.push("ackTimeoutMs: expected number".to_string()),
            },
            "visibleTimeoutMs" => match parse_finite_number(value) {
                Some(n) if n < 500.0 => {
                    errors.push("visibleTimeoutMs: below minimum 500".to_string())
                }
                Some(n) if n > 60_000.0 => {
                    errors.push("visibleTimeoutMs: above maximum 60000".to_string())
                }
                Some(n) => out.visible_timeout_ms = n.round() as u64,
                None => errors.push("visibleTimeoutMs: expected number".to_string()),
            },
            "connectTimeoutMs" => match parse_finite_number(value) {
                Some(n) if n < 200.0 => {
                    errors.push("connectTimeoutMs: below minimum 200".to_string())
                }
                Some(n) if n > 30_000.0 => {
                    errors.push("connectTimeoutMs: above maximum 30000".to_string())
                }
                Some(n) => out.connect_timeout_ms = n.round() as u64,
                None => errors.push("connectTimeoutMs: expected number".to_string()),
            },
            "idleTimeoutMs" => match parse_finite_number(value) {
                Some(n) if n < 500.0 => {
                    errors.push("idleTimeoutMs: below minimum 500".to_string())
                }
                Some(n) if n > 300_000.0 => {
                    errors.push("idleTimeoutMs: above maximum 300000".to_string())
                }
                Some(n) => out.idle_timeout_ms = n.round() as u64,
                None => errors.push("idleTimeoutMs: expected number".to_string()),
            },
            "socketDir" => match value.as_str() {
                Some(s) => out.socket_dir = s.to_string(),
                None => errors.push("socketDir: expected string".to_string()),
            },
            "support" => match value.as_str() {
                Some("yes") | Some("no") => out.support = value.as_str().map(str::to_string),
                _ => errors.push("support: expected \"yes\" or \"no\"".to_string()),
            },
            "endpoint" => match value.as_str() {
                Some(s) => out.endpoint = Some(s.to_string()),
                None => errors.push("endpoint: expected string".to_string()),
            },
            "appServerUrl" => match value.as_str() {
                Some(s) => out.app_server_url = Some(s.to_string()),
                None => errors.push("appServerUrl: expected string".to_string()),
            },
            "seatKey" => match value.as_str() {
                Some(s) => out.seat_key = Some(s.to_string()),
                None => errors.push("seatKey: expected string".to_string()),
            },
            "threadId" => match value.as_str() {
                Some(s) => out.thread_id = Some(s.to_string()),
                None => errors.push("threadId: expected string".to_string()),
            },
            "projectRoot" => match value.as_str() {
                Some(s) => out.project_root = Some(s.to_string()),
                None => errors.push("projectRoot: expected string".to_string()),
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

/// Pure function mirroring JS `extractRemoteFromArgv(argv)`.
pub fn extract_remote_from_argv(argv: &[String]) -> Option<String> {
    let mut i = 0usize;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--remote" {
            if let Some(next) = argv.get(i + 1) {
                let trimmed = next.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
            return None;
        }
        if let Some(rest) = arg.strip_prefix("--remote=") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        i += 1;
    }
    None
}

/// Convenience overload for whitespace-separated argv strings.
pub fn extract_remote_from_argv_str(argv: &str) -> Option<String> {
    let parts: Vec<String> = argv.split_whitespace().map(str::to_string).collect();
    extract_remote_from_argv(&parts)
}

/// Sanitizes a seat key; returns `Err("missing_seat_key")` when absent (C1431 #10: never substitute terminal/engine or `"default"`).
fn safe_seat_key(raw: Option<&str>) -> Result<String, String> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Err("missing_seat_key".to_string());
    }
    let mut cleaned = String::with_capacity(trimmed.len());
    let mut prev_bad = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            cleaned.push(ch);
            prev_bad = false;
        } else if !prev_bad {
            cleaned.push('_');
            prev_bad = true;
        }
    }
    let cleaned = if cleaned.starts_with('.') {
        format!("_{}", cleaned.trim_start_matches('.'))
    } else {
        cleaned
    };
    let mut collapsed = cleaned;
    while collapsed.contains("..") {
        collapsed = collapsed.replace("..", "_");
    }
    if collapsed.is_empty() || collapsed.chars().all(|c| c == '_') {
        Err("missing_seat_key".to_string())
    } else {
        Ok(collapsed)
    }
}

fn socket_root(p: &CodexAppServerParams, env: &std::collections::BTreeMap<String, String>) -> PathBuf {
    if !p.socket_dir.trim().is_empty() {
        return PathBuf::from(p.socket_dir.trim());
    }
    if let Some(xdg) = env
        .get("XDG_RUNTIME_DIR")
        .cloned()
        .or_else(|| std::env::var("XDG_RUNTIME_DIR").ok())
    {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("codinghub-codex-rpc");
        }
    }
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir().join(format!("codinghub-codex-rpc-{uid}"))
}

fn normalize_endpoint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("unix://")
        || trimmed.starts_with("ws://")
        || trimmed.starts_with("wss://")
    {
        return Some(trimmed.to_string());
    }
    if trimmed.starts_with('/') {
        return Some(format!("unix://{trimmed}"));
    }
    Some(format!("ws://{trimmed}"))
}

fn usable_thread_id(raw: Option<&str>) -> Option<String> {
    let id = raw?.trim();
    if !id.is_empty() && id != "?" && id != "—" {
        Some(id.to_string())
    } else {
        None
    }
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let existed = dir.exists();
    fs::create_dir_all(dir)?;
    if !existed {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ResolvedTarget {
    seat_key: String,
    endpoint: String,
    thread_id: Option<String>,
    #[allow(dead_code)]
    key: String,
}

/// Live terminal discovery of `--remote` via `m1b` `hc get <term>` (mirrors JS `discoverEndpointViaHc`, C1431 #10).
pub fn discover_endpoint_via_hc(ctx: &ChannelContext) -> Option<String> {
    let term = ctx.terminal.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
    let outcome = ctx.hc_get(term);
    let terminal = outcome.terminal?;
    if terminal.fg_argv.trim().is_empty() {
        return None;
    }
    let remote = extract_remote_from_argv_str(&terminal.fg_argv)?;
    normalize_endpoint(&remote)
}

fn resolve_target(
    ctx: &ChannelContext,
    p: &CodexAppServerParams,
) -> Result<ResolvedTarget, String> {
    // C1431 #10 + C1444 explicit fields: identity, session ID, cwd, and fg_argv come ONLY
    // from explicit `ChannelContext` fields (and validated `params`), never `ctx.extra`.
    let seat_raw = p
        .seat_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| ctx.seat.as_deref().filter(|s| !s.trim().is_empty()))
        .or_else(|| ctx.role.as_deref().filter(|s| !s.trim().is_empty()));
    let seat_key = safe_seat_key(seat_raw)?;

    let fg_remote = ctx
        .fg_argv
        .as_deref()
        .and_then(extract_remote_from_argv);

    let explicit = [
        p.endpoint.as_deref(),
        p.app_server_url.as_deref(),
        fg_remote.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find_map(normalize_endpoint);

    let endpoint = explicit
        .or_else(|| discover_endpoint_via_hc(ctx))
        .unwrap_or_else(|| {
            let sock = socket_root(p, &ctx.env).join(format!("{seat_key}.sock"));
            format!("unix://{}", sock.to_string_lossy())
        });

    // C1444 #10: rotate-first-sentence MUST target `fresh_pre_captured_id`, never `native_id`.
    let thread_id = if ctx.is_rotate_first_sentence {
        usable_thread_id(ctx.fresh_pre_captured_id.as_deref())
    } else {
        [p.thread_id.as_deref(), ctx.native_id.as_deref()]
            .into_iter()
            .find_map(usable_thread_id)
    };

    let key = format!("{endpoint}#{seat_key}");
    Ok(ResolvedTarget {
        seat_key,
        endpoint,
        thread_id,
        key,
    })
}

// ── Minimal pure-Rust SHA-1 + Base64 for RFC 6455 handshake ──────────────────

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn next_rand_bytes(buf: &mut [u8]) -> Result<(), String> {
    let mut f = fs::File::open("/dev/urandom")
        .map_err(|e| format!("os_random_unavailable:{e}"))?;
    f.read_exact(buf)
        .map_err(|e| format!("os_random_read_failed:{e}"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── RFC 6455 WebSocket client over UDS and TCP ───────────────────────────────

enum WsStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl WsStream {
    fn set_read_timeout(&self, dur: Option<Duration>) {
        match self {
            WsStream::Unix(s) => {
                let _ = s.set_read_timeout(dur);
            }
            WsStream::Tcp(s) => {
                let _ = s.set_read_timeout(dur);
            }
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) {
        match self {
            WsStream::Unix(s) => {
                let _ = s.set_write_timeout(dur);
            }
            WsStream::Tcp(s) => {
                let _ = s.set_write_timeout(dur);
            }
        }
    }
}

impl Read for WsStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            WsStream::Unix(s) => s.read(buf),
            WsStream::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for WsStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            WsStream::Unix(s) => s.write(buf),
            WsStream::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            WsStream::Unix(s) => s.flush(),
            WsStream::Tcp(s) => s.flush(),
        }
    }
}

struct WsClient {
    stream: WsStream,
    buf: Vec<u8>,
    fragments: Vec<u8>,
    closed: bool,
}

fn is_local_ws_host(host_port: &str) -> bool {
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let lower = host.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "127.0.0.1" | "::1" | "localhost")
        || lower
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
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

impl WsClient {
    fn connect(endpoint: &str, timeout_ms: u64) -> Result<Self, String> {
        let timeout = Duration::from_millis(timeout_ms.max(1));
        let started = Instant::now();
        let (mut stream, host_header, path) = if let Some(sock_path) = endpoint.strip_prefix("unix://")
        {
            // C1444 #11: unix connect obeys the connect timeout.
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err("uds_connect_timeout".to_string());
            }
            let s = connect_unix_with_timeout(Path::new(sock_path), remaining)
                .map_err(|e| format!("uds_connect_failed:{e}"))?;
            (WsStream::Unix(s), "localhost".to_string(), "/".to_string())
        } else if endpoint.starts_with("wss://") {
            return Err(format!("wss_not_supported:{endpoint}"));
        } else if let Some(rest) = endpoint.strip_prefix("ws://") {
            let (host_port, path) = match rest.find('/') {
                Some(idx) => (&rest[..idx], &rest[idx..]),
                None => (rest, "/"),
            };
            if !is_local_ws_host(host_port) {
                return Err(format!("non_local_endpoint_rejected:{host_port}"));
            }
            let addrs: Vec<std::net::SocketAddr> = host_port
                .to_socket_addrs()
                .map_err(|e| format!("ws_resolve_failed:{e}"))?
                .collect();
            if addrs.is_empty() {
                return Err("ws_resolve_failed:no_addrs".to_string());
            }
            // C1444 #14: try all resolved addresses in sequence (e.g. ::1 then 127.0.0.1 for localhost).
            let mut connected = None;
            let mut last_err = None;
            for addr in addrs {
                let remaining = timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err("ws_connect_timeout".to_string());
                }
                match TcpStream::connect_timeout(&addr, remaining) {
                    Ok(s) => {
                        connected = Some(s);
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                    }
                }
            }
            let s = match connected {
                Some(s) => s,
                None => {
                    return Err(format!(
                        "ws_connect_failed:{}",
                        last_err
                            .map(|e| e.to_string())
                            .unwrap_or_else(|| "no_addrs".to_string())
                    ));
                }
            };
            (WsStream::Tcp(s), host_port.to_string(), path.to_string())
        } else {
            return Err(format!("unsupported_endpoint:{endpoint}"));
        };

        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err("ws_handshake_timeout".to_string());
        }
        stream.set_read_timeout(Some(remaining));
        stream.set_write_timeout(Some(remaining));

        let mut key_bytes = [0u8; 16];
        next_rand_bytes(&mut key_bytes)?;
        let key = base64_encode(&key_bytes);
        let expected_accept = base64_encode(&sha1_digest(format!("{key}{WS_GUID}").as_bytes()));

        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .and_then(|_| stream.flush())
            .map_err(|e| format!("ws_handshake_write_failed:{e}"))?;

        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                break pos;
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err("ws_handshake_timeout".to_string());
            }
            stream.set_read_timeout(Some(remaining));
            match stream.read(&mut tmp) {
                Ok(0) => return Err("ws_handshake_closed".to_string()),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Err("ws_handshake_timeout".to_string());
                }
                Err(e) => return Err(format!("ws_handshake_read_failed:{e}")),
            }
        };

        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let leftover = buf[header_end + 4..].to_vec();
        let first_line = head.lines().next().unwrap_or("");
        if !(first_line.starts_with("HTTP/1.1 101") || first_line.starts_with("HTTP/1.0 101")) {
            return Err(format!("ws_handshake_failed:{first_line}"));
        }
        for line in head.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("sec-websocket-accept")
                && v.trim() != expected_accept
            {
                return Err("ws_handshake_failed:bad_accept".to_string());
            }
        }

        // C1444 #11: reset write/read timeouts after handshake completes so subsequent
        // frames never inherit leftover handshake budget.
        stream.set_write_timeout(None);
        stream.set_read_timeout(None);

        Ok(Self {
            stream,
            buf: leftover,
            fragments: Vec::new(),
            closed: false,
        })
    }

    fn send_frame(
        &mut self,
        opcode: u8,
        payload: &[u8],
        write_timeout: Option<Duration>,
    ) -> Result<(), String> {
        if self.closed {
            return Err("ws_not_open".to_string());
        }
        let mut mask = [0u8; 4];
        next_rand_bytes(&mut mask)?;
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        if payload.len() < 126 {
            frame.push(0x80 | (payload.len() as u8));
        } else if payload.len() < 65_536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        // C1455 #2: bound frame writes by remaining call budget with an explicit
        // deadline loop so partial writes cannot reset the socket timeout.
        let deadline = write_timeout.map(|d| Instant::now() + d);
        let mut written = 0usize;
        while written < frame.len() {
            if let Some(dl) = deadline {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    self.stream.set_write_timeout(None);
                    self.closed = true;
                    return Err("rpc_timeout".to_string());
                }
                self.stream.set_write_timeout(Some(rem));
            } else {
                self.stream.set_write_timeout(None);
            }
            match self.stream.write(&frame[written..]) {
                Ok(0) => {
                    self.stream.set_write_timeout(None);
                    self.closed = true;
                    return Err("ws_send_failed:write_zero".to_string());
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    self.stream.set_write_timeout(None);
                    self.closed = true;
                    return Err("rpc_timeout".to_string());
                }
                Err(e) => {
                    self.stream.set_write_timeout(None);
                    self.closed = true;
                    return Err(format!("ws_send_failed:{e}"));
                }
            }
        }
        let flush_res = self.stream.flush();
        self.stream.set_write_timeout(None);
        flush_res.map_err(|e| {
            self.closed = true;
            if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                "rpc_timeout".to_string()
            } else {
                format!("ws_send_failed:{e}")
            }
        })
    }

    fn send_text(&mut self, text: &str, write_timeout: Option<Duration>) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes(), write_timeout)
    }

    fn recv_text(&mut self, timeout: Duration) -> Result<String, String> {
        let deadline = Instant::now() + timeout;
        let mut tmp = [0u8; 4096];
        loop {
            if let Some(frame_res) = self.try_pop_frame()? {
                match frame_res {
                    FrameEvent::Text(text) => return Ok(text),
                    FrameEvent::Closed => {
                        self.closed = true;
                        return Err("ws_closed".to_string());
                    }
                    FrameEvent::Continue => continue,
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("rpc_timeout".to_string());
            }
            let remaining = deadline.saturating_duration_since(now);
            self.stream.set_read_timeout(Some(remaining));
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    self.closed = true;
                    return Err("ws_closed".to_string());
                }
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Err("rpc_timeout".to_string());
                }
                Err(e) => {
                    self.closed = true;
                    return Err(format!("ws_read_failed:{e}"));
                }
            }
        }
    }

    fn try_pop_frame(&mut self) -> Result<Option<FrameEvent>, String> {
        if self.buf.len() < 2 {
            return Ok(None);
        }
        let b0 = self.buf[0];
        let b1 = self.buf[1];
        let fin = (b0 & 0x80) != 0;
        let opcode = b0 & 0x0f;
        let masked = (b1 & 0x80) != 0;
        let mut len = (b1 & 0x7f) as usize;
        let mut off = 2usize;
        if len == 126 {
            if self.buf.len() < 4 {
                return Ok(None);
            }
            len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
            off = 4;
        } else if len == 127 {
            if self.buf.len() < 10 {
                return Ok(None);
            }
            len = u64::from_be_bytes([
                self.buf[2],
                self.buf[3],
                self.buf[4],
                self.buf[5],
                self.buf[6],
                self.buf[7],
                self.buf[8],
                self.buf[9],
            ]) as usize;
            off = 10;
        }
        let mask_len = if masked { 4 } else { 0 };
        if self.buf.len() < off + mask_len + len {
            return Ok(None);
        }
        let mask = if masked {
            Some([
                self.buf[off],
                self.buf[off + 1],
                self.buf[off + 2],
                self.buf[off + 3],
            ])
        } else {
            None
        };
        off += mask_len;
        let mut payload = self.buf[off..off + len].to_vec();
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }
        self.buf.drain(..off + len);

        match opcode {
            0x8 => Ok(Some(FrameEvent::Closed)),
            0x9 => {
                let _ = self.send_frame(0xa, &payload, Some(Duration::from_secs(2)));
                Ok(Some(FrameEvent::Continue))
            }
            0xa => Ok(Some(FrameEvent::Continue)),
            0x1 | 0x0 => {
                self.fragments.extend_from_slice(&payload);
                if fin {
                    let text = String::from_utf8_lossy(&self.fragments).to_string();
                    self.fragments.clear();
                    Ok(Some(FrameEvent::Text(text)))
                } else {
                    Ok(Some(FrameEvent::Continue))
                }
            }
            _ => Ok(Some(FrameEvent::Continue)),
        }
    }
}

enum FrameEvent {
    Text(String),
    Closed,
    Continue,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ── JSON-RPC 2.0 over WebSocket ──────────────────────────────────────────────

struct RpcClient {
    ws: WsClient,
    next_id: u64,
    queued_notes: Vec<Value>,
}

impl RpcClient {
    fn open(endpoint: &str, connect_timeout_ms: u64) -> Result<Self, String> {
        let ws = WsClient::connect(endpoint, connect_timeout_ms)?;
        let mut rpc = Self {
            ws,
            next_id: 0,
            queued_notes: Vec::new(),
        };
        let init = rpc.call(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "codinghub-mail",
                    "title": "CodingHub mail courier",
                    "version": "1"
                },
                "capabilities": {
                    "experimentalApi": true
                }
            }),
            connect_timeout_ms,
        )?;
        if let Some(err) = init.get("error") {
            return Err(format!("initialize_failed:{}", format_rpc_error(err)));
        }
        rpc.notify("initialized", json!({}));
        Ok(rpc)
    }

    fn call(&mut self, method: &str, params: Value, timeout_ms: u64) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        // C1455 #2: set deadline upon entering `call` so both write and read share it.
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        let write_rem = deadline.saturating_duration_since(Instant::now());
        if write_rem.is_zero() {
            return Err(format!("rpc_timeout:{method}"));
        }
        if let Err(err) = self.ws.send_text(&req.to_string(), Some(write_rem)) {
            if err == "rpc_timeout" {
                return Err(format!("rpc_timeout:{method}"));
            }
            return Err(err);
        }
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("rpc_timeout:{method}"));
            }
            let remaining = deadline.saturating_duration_since(now);
            let text = match self.ws.recv_text(remaining) {
                Ok(t) => t,
                Err(e) if e == "rpc_timeout" => return Err(format!("rpc_timeout:{method}")),
                Err(e) => return Err(e),
            };
            let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(msg);
            }
            self.queued_notes.push(msg);
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        let note = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let _ = self
            .ws
            .send_text(&note.to_string(), Some(Duration::from_secs(2)));
    }

    fn recv_next_message(&mut self, timeout: Duration) -> Result<Value, String> {
        if !self.queued_notes.is_empty() {
            return Ok(self.queued_notes.remove(0));
        }
        let text = self.ws.recv_text(timeout)?;
        serde_json::from_str::<Value>(&text).map_err(|e| format!("invalid_json:{e}"))
    }
}

fn format_rpc_error(err: &Value) -> String {
    if let Some(s) = err.as_str() {
        return s.to_string();
    }
    if let Some(obj) = err.as_object() {
        let mut parts = Vec::new();
        if let Some(code) = obj.get("code").filter(|v| !v.is_null()) {
            parts.push(code.to_string());
        }
        if let Some(msg) = obj.get("message").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            parts.push(msg.to_string());
        }
        if !parts.is_empty() {
            return parts.join(":");
        }
    }
    let s = err.to_string();
    s.chars().take(200).collect()
}

fn is_thread_not_loaded(err: &Value) -> bool {
    let text = err.to_string().to_ascii_lowercase();
    if text.contains("notloaded")
        || text.contains("not loaded")
        || text.contains("thread not found")
        || text.contains("unknown thread")
        || text.contains("no such thread")
        || text.contains("session not found")
    {
        return true;
    }
    let code = err.get("code").and_then(Value::as_i64);
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    code == Some(-32600) && (msg.contains("thread") || msg.contains("session"))
}

fn loaded_thread_id(item: &Value) -> Option<String> {
    if let Some(s) = item.as_str() {
        return usable_thread_id(Some(s));
    }
    let obj = item.as_object()?;
    [
        obj.get("id").and_then(Value::as_str),
        obj.get("threadId").and_then(Value::as_str),
        obj.get("thread")
            .and_then(Value::as_object)
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str),
    ]
    .into_iter()
    .find_map(usable_thread_id)
}

fn loaded_thread_cwd(item: &Value) -> Option<String> {
    let obj = item.as_object()?;
    let thread = obj
        .get("thread")
        .and_then(Value::as_object)
        .unwrap_or(obj);
    [
        thread.get("cwd").and_then(Value::as_str),
        thread
            .get("environments")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_object)
            .and_then(|e| e.get("cwd"))
            .and_then(Value::as_str),
        thread
            .get("environment")
            .and_then(Value::as_object)
            .and_then(|e| e.get("cwd"))
            .and_then(Value::as_str),
        thread.get("workingDirectory").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|s| !s.is_empty())
    .map(str::to_string)
}

/// Discovers an in-memory loaded thread ONLY from `thread/loaded/list` (NEVER `thread/list`).
/// Fails closed (`None`) unless there is strictly 1 loaded thread matching `want_cwd`.
fn discover_loaded_thread_id(
    rpc: &mut RpcClient,
    ack_timeout_ms: u64,
    want_cwd: Option<&str>,
) -> Option<String> {
    let want = want_cwd?.trim();
    if want.is_empty() {
        return None;
    }
    let loaded = rpc.call("thread/loaded/list", json!({}), ack_timeout_ms).ok()?;
    if loaded.get("error").is_some() {
        return None;
    }
    let raw = loaded.get("result")?;
    let list = raw
        .as_array()
        .or_else(|| raw.get("data").and_then(Value::as_array))
        .or_else(|| raw.get("threads").and_then(Value::as_array))?;

    let mut seen: Vec<(String, Value)> = Vec::new();
    for entry in list {
        if let Some(id) = loaded_thread_id(entry)
            && !seen.iter().any(|(k, _)| k == &id)
        {
            seen.push((id, entry.clone()));
        }
    }

    let mut candidates = Vec::new();
    for (id, entry) in seen {
        let mut entry_cwd = loaded_thread_cwd(&entry);
        if entry_cwd.is_none()
            && let Ok(read) = rpc.call(
                "thread/read",
                json!({ "threadId": id, "includeTurns": false }),
                ack_timeout_ms,
            )
            && read.get("error").is_none()
            && let Some(res) = read.get("result")
        {
            let t = res.get("thread").unwrap_or(res);
            entry_cwd = loaded_thread_cwd(t);
        }
        if entry_cwd.as_deref() == Some(want) {
            candidates.push(id);
        }
    }
    if candidates.len() == 1 {
        candidates.into_iter().next()
    } else {
        None
    }
}

fn turn_status_of(turn: &Value) -> Option<String> {
    let status = turn.get("status")?;
    if let Some(s) = status.as_str() {
        return Some(s.to_string());
    }
    if let Some(obj) = status.as_object() {
        for k in ["type", "status", "state"] {
            if let Some(s) = obj.get(k).and_then(Value::as_str) {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn is_terminal_turn_status(status: Option<&str>) -> bool {
    let Some(s) = status.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    !ACTIVE_TURN_STATUSES.contains(&s)
}

/// Mirrors JS `idle(ctx, member, params)` with full structured result.
pub fn idle_detailed(ctx: &ChannelContext) -> CodexIdleResult {
    let p = match validate_params(&ctx.params) {
        Ok(p) => p,
        Err(errs) => {
            return CodexIdleResult {
                idle: false,
                source: "codex-app-server:invalid_params".to_string(),
                status: None,
                reason: Some(errs.join("; ")),
            };
        }
    };
    let target = match resolve_target(ctx, &p) {
        Ok(t) => t,
        Err(reason) => {
            return CodexIdleResult {
                idle: false,
                source: format!("codex-app-server:{reason}"),
                status: None,
                reason: Some(reason),
            };
        }
    };
    let flight = get_in_flight(
        &target.seat_key,
        &target.endpoint,
        target.thread_id.as_deref(),
    );
    let Some(flight) = flight else {
        if target.thread_id.is_none() {
            return CodexIdleResult {
                idle: false,
                source: "codex-app-server:missing_thread_id".to_string(),
                status: None,
                reason: None,
            };
        }
        return CodexIdleResult {
            idle: true,
            source: "codex-app-server:no-in-flight".to_string(),
            status: None,
            reason: None,
        };
    };

    let effective_thread_id = flight.thread_id.clone().or_else(|| target.thread_id.clone());
    let mut rpc = match RpcClient::open(&target.endpoint, p.connect_timeout_ms) {
        Ok(r) => r,
        Err(err) => {
            return CodexIdleResult {
                idle: false,
                source: "codex-app-server:connect_failed".to_string(),
                status: None,
                reason: Some(err),
            };
        }
    };

    let deadline = Instant::now() + Duration::from_millis(p.idle_timeout_ms);
    let poll_timeout_ms = p.ack_timeout_ms.min(2_000);
    let mut allow_poll = effective_thread_id.is_some();
    let mut next_poll = Instant::now();

    loop {
        let now = Instant::now();
        if now >= deadline {
            return CodexIdleResult {
                idle: false,
                source: "codex-app-server:timeout".to_string(),
                status: None,
                reason: None,
            };
        }

        // Check queued/incoming notifications first with a short slice so polling still runs every 400ms.
        let wait_slice = if allow_poll {
            next_poll
                .saturating_duration_since(now)
                .min(deadline.saturating_duration_since(now))
                .min(Duration::from_millis(100))
        } else {
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(200))
        };

        match rpc.recv_next_message(wait_slice.max(Duration::from_millis(5))) {
            Ok(msg) => {
                if msg.get("method").and_then(Value::as_str) == Some("turn/completed") {
                    let completed_thread = msg
                        .get("params")
                        .and_then(|p| p.get("threadId"))
                        .and_then(Value::as_str);
                    let thread_matches = match (completed_thread, effective_thread_id.as_deref()) {
                        (Some(ct), Some(et)) => ct == et,
                        _ => true,
                    };
                    if thread_matches {
                        clear_in_flight(
                            &target.seat_key,
                            &target.endpoint,
                            effective_thread_id.as_deref(),
                        );
                        let status = msg
                            .get("params")
                            .and_then(|p| p.get("turn"))
                            .and_then(turn_status_of);
                        return CodexIdleResult {
                            idle: true,
                            source: "codex-app-server:turn/completed".to_string(),
                            status,
                            reason: None,
                        };
                    }
                }
            }
            Err(e) if e == "rpc_timeout" => {}
            Err(_) => {
                // Connection closed while waiting for completion.
                return CodexIdleResult {
                    idle: false,
                    source: "codex-app-server:timeout".to_string(),
                    status: None,
                    reason: None,
                };
            }
        }

        // Fallback poll via `thread/read` every 400ms.
        if allow_poll && Instant::now() >= next_poll {
            next_poll = Instant::now() + Duration::from_millis(400);
            if let Some(ref tid) = effective_thread_id {
                match rpc.call(
                    "thread/read",
                    json!({ "threadId": tid, "includeTurns": true }),
                    poll_timeout_ms,
                ) {
                    Ok(resp) => {
                        if resp.get("error").is_some() {
                            allow_poll = false;
                            continue;
                        }
                        let thread = resp
                            .get("result")
                            .and_then(|r| r.get("thread").or(Some(r)));
                        if let Some(t) = thread {
                            let turns = t
                                .get("turns")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            if let Some(ref wanted_tid) = flight.turn_id {
                                for turn in &turns {
                                    let id = turn
                                        .get("id")
                                        .or_else(|| turn.get("turnId"))
                                        .and_then(|v| match v {
                                            Value::String(s) => Some(s.clone()),
                                            Value::Number(n) => Some(n.to_string()),
                                            _ => None,
                                        });
                                    if id.as_deref() == Some(wanted_tid.as_str()) {
                                        let st = turn_status_of(turn);
                                        if is_terminal_turn_status(st.as_deref()) {
                                            clear_in_flight(
                                                &target.seat_key,
                                                &target.endpoint,
                                                effective_thread_id.as_deref(),
                                            );
                                            return CodexIdleResult {
                                                idle: true,
                                                source: "codex-app-server:thread/read".to_string(),
                                                status: st,
                                                reason: None,
                                            };
                                        }
                                    }
                                }
                            }
                            let thread_idle = t
                                .get("status")
                                .and_then(|s| s.get("type"))
                                .and_then(Value::as_str)
                                == Some("idle");
                            if thread_idle {
                                let has_active = turns.iter().any(|turn| {
                                    turn_status_of(turn)
                                        .as_deref()
                                        .map(|s| ACTIVE_TURN_STATUSES.contains(&s.trim()))
                                        .unwrap_or(false)
                                });
                                if !has_active {
                                    clear_in_flight(
                                        &target.seat_key,
                                        &target.endpoint,
                                        effective_thread_id.as_deref(),
                                    );
                                    return CodexIdleResult {
                                        idle: true,
                                        source: "codex-app-server:thread/read".to_string(),
                                        status: Some("idle".to_string()),
                                        reason: None,
                                    };
                                }
                            }
                        }
                    }
                    Err(_) => {
                        allow_poll = false;
                    }
                }
            }
        }
    }
}

/// Mirrors JS `inject(engine, launchPath, params)` (C1444 #14: filters empty seatKey).
pub fn inject_for_launch(
    engine_or_seat: Option<&str>,
    launch_path: &str,
    params: &Map<String, Value>,
) -> Result<Value, String> {
    if !LAUNCH_PATHS.contains(&launch_path) {
        return Err(format!("invalid_launch_path:{launch_path}"));
    }
    let p = validate_params(params).map_err(|e| format!("invalid_params:{}", e.join("; ")))?;
    let seat_raw = p
        .seat_key
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| engine_or_seat.filter(|s| !s.trim().is_empty()));
    let seat_key = safe_seat_key(seat_raw)?;
    let explicit = [p.endpoint.as_deref(), p.app_server_url.as_deref()]
        .into_iter()
        .flatten()
        .find_map(normalize_endpoint);

    let endpoint = match explicit {
        Some(ep) => ep,
        None => {
            let empty_env = std::collections::BTreeMap::new();
            let dir = socket_root(&p, &empty_env);
            ensure_private_dir(&dir).map_err(|e| e.to_string())?;
            format!("unix://{}", dir.join(format!("{seat_key}.sock")).to_string_lossy())
        }
    };

    Ok(json!({
        "argv": ["--remote", endpoint],
        "env": {
            "CODINGHUB_CODEX_APP_SERVER_URL": endpoint,
        },
        "files": [],
    }))
}

/// Channel implementation for `codex-app-server` (owned by `m1c`).
pub struct CodexAppServerChannel;

impl MailChannel for CodexAppServerChannel {
    fn meta(&self) -> ChannelMeta {
        channel_meta()
    }

    fn validate_params(&self, params: &Map<String, Value>) -> Result<(), String> {
        validate_params(params)
            .map(|_| ())
            .map_err(|e| e.join("; "))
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
        let target = match resolve_target(ctx, &p) {
            Ok(t) => t,
            Err(reason) => return ChannelProbe::unavailable(reason),
        };
        let started = Instant::now();
        match RpcClient::open(&target.endpoint, p.connect_timeout_ms) {
            Ok(_rpc) => ChannelProbe {
                available: true,
                reason: None,
                details: Some(json!({
                    "connectMs": started.elapsed().as_millis() as u64,
                    "endpoint": target.endpoint,
                })),
            },
            Err(err) => ChannelProbe {
                available: false,
                reason: Some(err),
                details: Some(json!({ "endpoint": target.endpoint })),
            },
        }
    }

    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
        if ctx.payload_kind == crate::channel::PayloadKind::RawCommand {
            return ChannelOutcome::failed("codex-app-server", "raw_command_unsupported");
        }
        // C1444 #10 + explicit fields: rotate-first-sentence MUST use `ctx.fresh_pre_captured_id`.
        let is_rotate_first = ctx.is_rotate_first_sentence;
        let payload_thread_id = usable_thread_id(ctx.fresh_pre_captured_id.as_deref());
        if is_rotate_first && payload_thread_id.is_none() {
            return ChannelOutcome::failed(
                "codex-app-server",
                "rotate_first_sentence_requires_visible_tui",
            );
        }

        let p = match validate_params(&ctx.params) {
            Ok(p) => p,
            Err(errs) => {
                let mut out = ChannelOutcome::failed("codex-app-server", "invalid_params");
                out.details = Some(json!({ "errors": errs }));
                return out;
            }
        };
        if !p.enabled {
            return ChannelOutcome::failed("codex-app-server", "disabled");
        }
        if ctx.payload.is_empty() {
            return ChannelOutcome::failed("codex-app-server", "empty_text");
        }

        let expected_cwd = ctx
            .cwd
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                ctx.project_root
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
            });

        let mut target = match resolve_target(ctx, &p) {
            Ok(t) => t,
            Err(reason) => return ChannelOutcome::failed("codex-app-server", reason),
        };
        if is_rotate_first {
            // Guarantee rotate-first-sentence delivers to `fresh_pre_captured_id`, never `native_id`.
            target.thread_id = payload_thread_id;
        }
        let mut rpc_opt: Option<RpcClient> = None;

        if target.thread_id.is_none() {
            let mut rpc = match RpcClient::open(&target.endpoint, p.connect_timeout_ms) {
                Ok(r) => r,
                Err(_) => {
                    let mut out = ChannelOutcome::failed("codex-app-server", "missing_thread_id");
                    out.details = Some(json!({ "endpoint": target.endpoint }));
                    return out;
                }
            };
            let Some(discovered) =
                discover_loaded_thread_id(&mut rpc, p.ack_timeout_ms, expected_cwd.as_deref())
            else {
                let mut out = ChannelOutcome::failed("codex-app-server", "missing_thread_id");
                out.details = Some(json!({ "endpoint": target.endpoint }));
                return out;
            };
            target.thread_id = Some(discovered);
            rpc_opt = Some(rpc);
        }

        let thread_id = target.thread_id.clone().unwrap_or_default();

        // In-flight guard (C1444 #12): checks seat, session, and endpoint+session keys.
        if let Some(flight) = get_in_flight(&target.seat_key, &target.endpoint, Some(&thread_id)) {
            let mut out = ChannelOutcome::failed("codex-app-server", "turn_in_flight");
            out.ack = Some(json!({
                "turnId": flight.turn_id,
                "threadId": thread_id,
            }));
            return out;
        }

        let mut rpc = match rpc_opt {
            Some(r) => r,
            None => match RpcClient::open(&target.endpoint, p.connect_timeout_ms) {
                Ok(r) => r,
                Err(err) => {
                    return ChannelOutcome::failed(
                        "codex-app-server",
                        format!("connect_failed:{err}"),
                    );
                }
            },
        };

        let started = Instant::now();
        let make_uncertain = |err: String, tid: &str| -> ChannelOutcome {
            let reason = if err.starts_with("rpc_timeout:") {
                "ack_timeout".to_string()
            } else {
                format!("ack_lost:{err}")
            };
            let mut out = ChannelOutcome::uncertain("codex-app-server", reason);
            out.ack = Some(json!({ "threadId": tid }));
            out
        };

        if ctx.is_cancelled() {
            return ChannelOutcome::failed("codex-app-server", "cancelled");
        }
        let mut response = match rpc.call(
            "turn/start",
            json!({
                "threadId": thread_id,
                "input": [{ "type": "text", "text": ctx.payload }],
            }),
            ctx.remaining_ms(p.ack_timeout_ms),
        ) {
            Ok(resp) => resp,
            Err(err) => return make_uncertain(err, &thread_id),
        };

        if let Some(err_val) = response.get("error")
            && is_thread_not_loaded(err_val)
        {
            if ctx.is_cancelled() {
                return ChannelOutcome::failed("codex-app-server", "cancelled");
            }
            match rpc.call(
                "thread/resume",
                json!({ "threadId": thread_id }),
                ctx.remaining_ms(p.ack_timeout_ms),
            ) {
                Ok(resume_resp) => {
                    if let Some(rerr) = resume_resp.get("error") {
                        let mut out = ChannelOutcome::failed(
                            "codex-app-server",
                            format!("resume_failed:{}", format_rpc_error(rerr)),
                        );
                        out.ack = Some(json!({ "threadId": thread_id }));
                        return out;
                    }
                }
                Err(err) => {
                    let reason = if err.starts_with("rpc_timeout:") {
                        "resume_timeout".to_string()
                    } else {
                        format!("resume_failed:{err}")
                    };
                    let mut out = ChannelOutcome::failed("codex-app-server", reason);
                    out.ack = Some(json!({ "threadId": thread_id }));
                    return out;
                }
            }

            if ctx.is_cancelled() {
                return ChannelOutcome::failed("codex-app-server", "cancelled");
            }
            response = match rpc.call(
                "turn/start",
                json!({
                    "threadId": thread_id,
                    "input": [{ "type": "text", "text": ctx.payload }],
                }),
                ctx.remaining_ms(p.ack_timeout_ms),
            ) {
                Ok(resp) => resp,
                Err(err) => return make_uncertain(err, &thread_id),
            };
        }

        if let Some(err_val) = response.get("error") {
            return ChannelOutcome::failed(
                "codex-app-server",
                format!("rpc_error:{}", format_rpc_error(err_val)),
            );
        }

        let result = response.get("result");
        let turn_id = result
            .and_then(|r| {
                r.get("turn")
                    .and_then(|t| t.get("id"))
                    .or_else(|| r.get("turnId"))
                    .or_else(|| r.get("id"))
            })
            .and_then(|v| match v {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
        let Some(turn_id) = turn_id else {
            return ChannelOutcome::failed("codex-app-server", "missing_turn_id");
        };

        let ack_ms = started.elapsed().as_millis() as u64;
        let steered = result
            .map(|r| {
                r.get("turn")
                    .and_then(|t| t.get("steeredToTurnId"))
                    .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
                    || r.get("steeredToTurnId")
                        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
                    || r.get("steered").and_then(Value::as_bool).unwrap_or(false)
            })
            .unwrap_or(false);

        set_in_flight(
            &target.seat_key,
            &target.endpoint,
            Some(&thread_id),
            InFlightTurn {
                turn_id: Some(turn_id.clone()),
                thread_id: Some(thread_id.clone()),
                endpoint: target.endpoint.clone(),
                started_at_ms: now_ms(),
            },
        );

        ChannelOutcome::delivered(
            "codex-app-server",
            Some(json!({
                "turnId": turn_id,
                "threadId": thread_id,
                "ackMs": ack_ms,
                "steered": steered,
            })),
        )
    }

    fn idle(&self, ctx: &ChannelContext) -> Option<bool> {
        Some(idle_detailed(ctx).idle)
    }

    fn inject(&self, ctx: &ChannelContext) -> Result<Option<Value>, String> {
        let launch_path = ctx.launch_path.as_deref().unwrap_or("panel");
        // C1431 #10 + C1444 explicit fields: seat key comes from explicit ctx.seat / ctx.role only.
        let seat_raw = ctx
            .seat
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| ctx.role.as_deref().filter(|s| !s.trim().is_empty()));
        inject_for_launch(seat_raw, launch_path, &ctx.params).map(Some)
    }
}
