//! Read-only foreground session identity for opted-in Linux Copilot CLI TUIs
//! (1:1 port of `server/copilot-foreground.ts`).
//!
//! All process, `/proc`, clock, and socket operations are injectable via
//! [`ForegroundProcHost`] and [`RpcConnector`] so tests never touch public
//! networks or spawn real subprocesses.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use js_blank::{is_js_blank, is_js_whitespace, js_trim};
use ovis_agent_rules::agent_identity::program_name;
use ovis_herdr_env::env_traits::Platform;
use ovis_launch_process_utils::process_owner::{
    BirthReading, ProcessOwnerHost, read_process_birth,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::approvals::generate_uuid_v4;
use crate::error::OpsError;

/// Default JSON-RPC request and connect timeout in milliseconds.
pub const COPILOT_RPC_TIMEOUT_MS: u64 = 2000;

/// Maximum JSON-RPC message body size (64 KiB).
pub const MAX_MESSAGE: usize = 64 * 1024;

/// Maximum JSON-RPC header section size (8 KiB).
pub const MAX_HEADER_BYTES: usize = 8192;

/// Maximum open file descriptors inspected per process.
pub const MAX_FD_COUNT: usize = 4096;

/// Maximum `/proc/<pid>/net/tcp{,6}` file size (4 MiB).
pub const MAX_NET_TABLE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum pooled clients per pool.
pub const MAX_POOL_SIZE: usize = 128;

/// Idle close timeout for pooled clients (30 seconds).
pub const IDLE_TIMEOUT_MS: u64 = 30_000;

/// Maximum safe integer in JavaScript (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Diagnostic reasons when a Copilot foreground session cannot be proved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Diagnostic {
    UnsupportedPlatform,
    ProcessUnproved,
    NotOptedIn,
    EndpointUnproved,
    ProcessChanged,
    RpcFailed,
    RpcTimeout,
    MalformedRpc,
    RpcRejected,
    UnsupportedProtocol,
    ForegroundChanged,
    NoForeground,
}

/// Result of reading a Copilot process's foreground session (and optional processing flag).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CopilotForeground {
    Unavailable {
        diagnostic: Diagnostic,
    },
    Selected {
        #[serde(rename = "sessionId")]
        session_id: String,
        binding: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        processing: Option<bool>,
    },
}

/// Loopback TCP endpoint proved to be owned by the Copilot listener process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub host: String,
    pub address: String,
    pub port: u16,
    pub inode: String,
}

/// Process identity (PID + kernel birth token).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenerIdentity {
    pub pid: u64,
    pub birth: String,
}

/// Proven ownership of a Copilot process and its listening loopback socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    pub pid: u64,
    pub birth: String,
    pub listener: ListenerIdentity,
    pub endpoint: Endpoint,
}

/// Parsed entry from `/proc/<pid>/net/tcp` or `/proc/<pid>/net/tcp6`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TcpEntry {
    pub address: String,
    pub port: u16,
    pub remote_address: String,
    pub remote_port: u16,
    pub state: String,
    pub inode: String,
}

/// Parent PID and process group ID parsed from `/proc/<pid>/stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessFamily {
    pub parent: i64,
    pub group: i64,
}

/// Error returned by [`ForegroundProcHost`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcFsError {
    /// OS errno code such as `"ENOENT"`, `"ESRCH"`, `"EACCES"`, `"EPERM"`, `"EIO"`, `"ECONNRESET"`, `"ECONNREFUSED"`.
    Errno { code: String, message: String },
    /// File exceeded the bounded read limit (`process_unproved`).
    TooLarge,
    /// Unexpected non-errno failure.
    Other(String),
}

impl ProcFsError {
    /// Constructs a [`ProcFsError::Errno`] with the given POSIX code.
    #[must_use]
    pub fn errno(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Errno {
            code: code.into(),
            message: message.into(),
        }
    }

    /// Returns the POSIX errno code string if present.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Errno { code, .. } => Some(code.as_str()),
            Self::TooLarge | Self::Other(_) => None,
        }
    }

    fn from_io(err: &io::Error) -> Self {
        if let Some(raw) = err.raw_os_error()
            && let Some(code) = errno_name(raw)
        {
            return Self::Errno {
                code: code.to_string(),
                message: err.to_string(),
            };
        }
        Self::Other(err.to_string())
    }
}

fn errno_name(raw: i32) -> Option<&'static str> {
    match raw {
        libc::ENOENT => Some("ENOENT"),
        libc::ESRCH => Some("ESRCH"),
        libc::EACCES => Some("EACCES"),
        libc::EPERM => Some("EPERM"),
        libc::EIO => Some("EIO"),
        libc::ECONNRESET => Some("ECONNRESET"),
        libc::ECONNREFUSED => Some("ECONNREFUSED"),
        _ => None,
    }
}

fn is_launcher_errno(code: &str) -> bool {
    matches!(code, "ENOENT" | "ESRCH" | "EACCES" | "EPERM" | "EIO")
}

fn is_unavailable_errno(code: &str) -> bool {
    matches!(
        code,
        "ENOENT" | "ESRCH" | "EACCES" | "EPERM" | "EIO" | "ECONNRESET" | "ECONNREFUSED"
    )
}

/// Internal probe error distinguishing expected [`Diagnostic`] vs unexpected [`OpsError`].
enum ProbeError {
    Unavailable(Diagnostic),
    Errno { code: String, message: String },
    Unexpected(OpsError),
}

impl From<Diagnostic> for ProbeError {
    fn from(d: Diagnostic) -> Self {
        Self::Unavailable(d)
    }
}

impl From<ProcFsError> for ProbeError {
    fn from(err: ProcFsError) -> Self {
        match err {
            ProcFsError::TooLarge => Self::Unavailable(Diagnostic::ProcessUnproved),
            ProcFsError::Errno { code, message } => Self::Errno { code, message },
            ProcFsError::Other(message) => Self::Unexpected(OpsError::ProcessProbe {
                code: None,
                message,
            }),
        }
    }
}

/// Injectable host interface for Linux `/proc` inspection, clock, and UUID generation.
pub trait ForegroundProcHost {
    fn platform(&self) -> Platform;
    fn current_uid(&self) -> Option<u32>;
    fn proc_uid(&self, pid: u64) -> Result<u32, ProcFsError>;
    fn read_process_birth(&self, pid: u64) -> BirthReading;
    fn read_bounded_file(&self, path: &str, limit: usize) -> Result<String, ProcFsError>;
    fn list_dir(&self, path: &str) -> Result<Vec<String>, ProcFsError>;
    fn read_link(&self, path: &str) -> Result<String, ProcFsError>;
    fn now_ms(&self) -> u64;
    fn sleep_ms(&self, ms: u64);
    fn new_generation_id(&self) -> String {
        generate_uuid_v4()
    }
}

/// Injectable JSON-RPC byte stream connection.
pub trait RpcConnection {
    fn local_port(&self) -> Option<u16>;
    fn is_destroyed(&self) -> bool;
    fn write_all(&mut self, data: &[u8]) -> Result<(), Diagnostic>;
    fn read_chunk(&mut self, timeout_ms: u64) -> Result<Option<Vec<u8>>, Diagnostic>;
    fn poll_available(&mut self) -> Result<Option<Vec<u8>>, Diagnostic>;
    fn close(&mut self);
}

/// Injectable factory for opening a loopback JSON-RPC connection.
pub trait RpcConnector {
    fn connect(
        &self,
        host: &str,
        port: u16,
        timeout_ms: u64,
    ) -> Result<Box<dyn RpcConnection>, Diagnostic>;
}

/// Trait for process entries that may carry a PID (used by [`collapse_copilot_launcher`]).
pub trait HasPid {
    fn pid(&self) -> Option<u64>;
}

impl HasPid for ovis_herdr_client::PaneProcessInfoProcess {
    fn pid(&self) -> Option<u64> {
        Some(self.pid)
    }
}

/// Validates a UUID session ID (`/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i`).
#[must_use]
pub fn is_valid_session_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Maps a `/proc/<pid>/net/tcp{,6}` hex address to its loopback host string.
#[must_use]
pub fn loopback_host(hex_address: &str) -> Option<&'static str> {
    match hex_address {
        "0100007F" => Some("127.0.0.1"),
        "00000000000000000000000001000000" => Some("::1"),
        _ => None,
    }
}

fn is_launcher_runtime(name: &str) -> bool {
    matches!(name, "node" | "bun")
}

fn split_js_whitespace(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in s.char_indices() {
        if is_js_whitespace(ch) {
            if let Some(st) = start.take() {
                parts.push(&s[st..idx]);
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(st) = start {
        parts.push(&s[st..]);
    }
    parts
}

fn parse_hex_endpoint(field: &str) -> Option<(String, u16)> {
    let (addr, port_hex) = field.split_once(':')?;
    if addr.is_empty() || port_hex.len() != 4 {
        return None;
    }
    let is_upper_hex = |b: u8| b.is_ascii_digit() || (b'A'..=b'F').contains(&b);
    if !addr.bytes().all(is_upper_hex) || !port_hex.bytes().all(is_upper_hex) {
        return None;
    }
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    Some((addr.to_string(), port))
}

fn is_all_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Parses `/proc/<pid>/net/tcp` or `/proc/<pid>/net/tcp6` contents.
pub fn parse_tcp_table(table: &str) -> Result<Vec<TcpEntry>, Diagnostic> {
    let mut entries = Vec::new();
    for line in table.split('\n').skip(1) {
        if is_js_blank(line) {
            continue;
        }
        let fields = split_js_whitespace(js_trim(line));
        let local = fields.get(1).and_then(|f| parse_hex_endpoint(f));
        let remote = fields.get(2).and_then(|f| parse_hex_endpoint(f));
        let state = fields.get(3).copied().filter(|s| !s.is_empty());
        let inode = fields.get(9).copied().filter(|s| is_all_ascii_digits(s));
        match (local, remote, state, inode) {
            (
                Some((address, port)),
                Some((remote_address, remote_port)),
                Some(state),
                Some(inode),
            ) => {
                entries.push(TcpEntry {
                    address,
                    port,
                    remote_address,
                    remote_port,
                    state: state.to_string(),
                    inode: inode.to_string(),
                });
            }
            _ => return Err(Diagnostic::EndpointUnproved),
        }
    }
    Ok(entries)
}

/// Parses a NUL-separated `/proc/<pid>/cmdline` payload.
#[must_use]
pub fn parse_cmdline(raw: &str) -> Vec<String> {
    let mut argv: Vec<String> = raw.split('\0').map(str::to_string).collect();
    if argv.last().is_some_and(String::is_empty) {
        argv.pop();
    }
    argv
}

/// Arguments after the program (native binary) or script (node/bun launcher),
/// or `None` when an interpreter runs no script.
#[must_use]
pub fn program_args(argv: &[String]) -> Option<&[String]> {
    let first = argv.first()?;
    if is_launcher_runtime(&program_name(first)) {
        match argv.get(1) {
            Some(script) if !script.is_empty() && !script.starts_with('-') => Some(&argv[2..]),
            _ => None,
        }
    } else {
        Some(&argv[1..])
    }
}

/// Returns `true` if `--ui-server` appears before any `--` option delimiter.
#[must_use]
pub fn has_ui_server_flag(argv: &[String]) -> bool {
    let end = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    argv[..end].iter().any(|a| a == "--ui-server")
}

fn parse_js_safe_i64(field: &str) -> Option<i64> {
    let trimmed = js_trim(field);
    if trimmed.is_empty() {
        return Some(0);
    }
    let val = trimmed.parse::<i64>().ok()?;
    let limit = MAX_SAFE_INTEGER as i64;
    if (-limit..=limit).contains(&val) {
        Some(val)
    } else {
        None
    }
}

/// Parses parent PID and process group ID from `/proc/<pid>/stat` after the last `") "`.
#[must_use]
pub fn parse_proc_stat_family(stat: &str) -> Option<ProcessFamily> {
    let end = stat.rfind(") ")?;
    let fields: Vec<&str> = stat[end + 2..].split(' ').collect();
    let parent = parse_js_safe_i64(fields.get(1)?)?;
    let group = parse_js_safe_i64(fields.get(2)?)?;
    Some(ProcessFamily { parent, group })
}

/// Parses a `socket:[<inode>]` symlink target from `/proc/<pid>/fd/<n>`.
#[must_use]
pub fn parse_socket_inode(target: &str) -> Option<&str> {
    let inner = target.strip_prefix("socket:[")?.strip_suffix(']')?;
    if is_all_ascii_digits(inner) {
        Some(inner)
    } else {
        None
    }
}

/// Returns `true` if two [`Owner`] proofs identify the exact same process, listener, and socket.
#[must_use]
pub fn same_owner(a: &Owner, b: &Owner) -> bool {
    a.birth == b.birth
        && a.listener.pid == b.listener.pid
        && a.listener.birth == b.listener.birth
        && a.endpoint.inode == b.endpoint.inode
        && a.endpoint.address == b.endpoint.address
        && a.endpoint.port == b.endpoint.port
}

fn socket_inodes(pid: u64, host: &dyn ForegroundProcHost) -> Result<HashSet<String>, ProbeError> {
    let descriptors = host.list_dir(&format!("/proc/{pid}/fd"))?;
    if descriptors.len() > MAX_FD_COUNT {
        return Err(ProbeError::Unavailable(Diagnostic::ProcessUnproved));
    }
    let mut inodes = HashSet::new();
    for descriptor in descriptors {
        let target = match host.read_link(&format!("/proc/{pid}/fd/{descriptor}")) {
            Ok(t) => t,
            Err(err) if err.code() == Some("ENOENT") => continue,
            Err(err) => return Err(err.into()),
        };
        if let Some(inode) = parse_socket_inode(&target) {
            inodes.insert(inode.to_string());
        }
    }
    Ok(inodes)
}

fn tcp_entries(pid: u64, host: &dyn ForegroundProcHost) -> Result<Vec<TcpEntry>, ProbeError> {
    let mut all = Vec::new();
    for table_name in ["tcp", "tcp6"] {
        let raw = host.read_bounded_file(
            &format!("/proc/{pid}/net/{table_name}"),
            MAX_NET_TABLE_BYTES,
        )?;
        all.extend(parse_tcp_table(&raw)?);
    }
    Ok(all)
}

fn ours(pid: u64, host: &dyn ForegroundProcHost) -> Result<String, ProbeError> {
    if !(1..=MAX_SAFE_INTEGER).contains(&pid) {
        return Err(ProbeError::Unavailable(Diagnostic::ProcessUnproved));
    }
    let current = host.current_uid();
    let uid = host.proc_uid(pid)?;
    if current != Some(uid) {
        return Err(ProbeError::Unavailable(Diagnostic::ProcessUnproved));
    }
    match host.read_process_birth(pid) {
        BirthReading::Identified { birth } => Ok(birth.value),
        BirthReading::Absent | BirthReading::Unknown => {
            Err(ProbeError::Unavailable(Diagnostic::ProcessUnproved))
        }
    }
}

fn command_line(pid: u64, host: &dyn ForegroundProcHost) -> Result<Vec<String>, ProbeError> {
    let raw = host.read_bounded_file(&format!("/proc/{pid}/cmdline"), MAX_MESSAGE)?;
    Ok(parse_cmdline(&raw))
}

fn listening(pid: u64, host: &dyn ForegroundProcHost) -> Result<Vec<TcpEntry>, ProbeError> {
    let inodes = socket_inodes(pid, host)?;
    let entries = tcp_entries(pid, host)?;
    Ok(entries
        .into_iter()
        .filter(|entry| entry.state == "0A" && inodes.contains(&entry.inode))
        .collect())
}

fn family(pid: u64, host: &dyn ForegroundProcHost) -> Result<Option<ProcessFamily>, ProbeError> {
    let stat = host.read_bounded_file(&format!("/proc/{pid}/stat"), MAX_MESSAGE)?;
    Ok(parse_proc_stat_family(&stat))
}

fn launched_runtime(
    pid: u64,
    argv: &[String],
    host: &dyn ForegroundProcHost,
) -> Result<Option<ListenerIdentity>, ProbeError> {
    let first = argv.first().map(String::as_str).unwrap_or("");
    if !is_launcher_runtime(&program_name(first)) {
        return Ok(None);
    }
    match argv.get(1) {
        Some(script) if !script.is_empty() && !script.starts_with('-') => {}
        _ => return Ok(None),
    }
    let own = &argv[2..];
    if own.is_empty() {
        return Ok(None);
    }
    let tasks = host.list_dir(&format!("/proc/{pid}/task"))?;
    let mut children = Vec::new();
    for task in tasks {
        match host.read_bounded_file(&format!("/proc/{pid}/task/{task}/children"), MAX_MESSAGE) {
            Ok(text) => {
                for tok in split_js_whitespace(js_trim(&text)) {
                    if !tok.is_empty() {
                        children.push(tok.to_string());
                    }
                }
            }
            Err(err) if err.code() == Some("ENOENT") => {}
            Err(err) => return Err(err.into()),
        }
    }
    if children.len() != 1 {
        return Ok(None);
    }
    let child = match children[0].parse::<u64>() {
        Ok(c) if (1..=MAX_SAFE_INTEGER).contains(&c) => c,
        _ => return Ok(None),
    };
    let birth = ours(child, host)?;
    let launcher = family(pid, host)?;
    let runtime = family(child, host)?;
    let (Some(launcher), Some(runtime)) = (launcher, runtime) else {
        return Ok(None);
    };
    if runtime.parent != pid as i64 || runtime.group != launcher.group {
        return Ok(None);
    }
    let run = command_line(child, host)?;
    let Some(child_args) = program_args(&run) else {
        return Ok(None);
    };
    if child_args.len() == own.len()
        && child_args.iter().zip(own.iter()).all(|(a, b)| a == b)
        && ours(child, host)? == birth
    {
        Ok(Some(ListenerIdentity { pid: child, birth }))
    } else {
        Ok(None)
    }
}

fn is_launched_pair(
    launcher_pid: u64,
    child_pid: u64,
    host: &dyn ForegroundProcHost,
) -> Result<bool, OpsError> {
    let attempt = (|| -> Result<bool, ProbeError> {
        let birth = ours(launcher_pid, host)?;
        let argv = command_line(launcher_pid, host)?;
        let runtime = launched_runtime(launcher_pid, &argv, host)?;
        Ok(runtime.is_some_and(|rt| {
            rt.pid == child_pid && ours(launcher_pid, host).ok().as_deref() == Some(birth.as_str())
        }))
    })();
    match attempt {
        Ok(matched) => Ok(matched),
        Err(ProbeError::Unavailable(_)) => Ok(false),
        Err(ProbeError::Errno { code, .. }) if is_launcher_errno(&code) => Ok(false),
        Err(ProbeError::Errno { code, message }) => Err(OpsError::ProcessProbe {
            code: Some(code),
            message,
        }),
        Err(ProbeError::Unexpected(e)) => Err(e),
    }
}

/// Classic herdr lists both processes of an npm-launched Copilot job (launcher and its native child),
/// while herdr-core lists only the launcher. Collapse a proven launcher/child pair to the launcher so
/// every single-process Copilot path reads the API through the launcher PID (#5443).
pub fn collapse_copilot_launcher<T: HasPid + Clone>(
    processes: &[T],
    host: &dyn ForegroundProcHost,
) -> Result<Vec<T>, OpsError> {
    if host.platform() != Platform::Linux || processes.len() != 2 {
        return Ok(processes.to_vec());
    }
    let first = &processes[0];
    let second = &processes[1];
    let (Some(first_pid), Some(second_pid)) = (first.pid(), second.pid()) else {
        return Ok(processes.to_vec());
    };
    if first_pid == second_pid {
        return Ok(processes.to_vec());
    }
    if is_launched_pair(first_pid, second_pid, host)? {
        return Ok(vec![first.clone()]);
    }
    if is_launched_pair(second_pid, first_pid, host)? {
        return Ok(vec![second.clone()]);
    }
    Ok(processes.to_vec())
}

fn prove_owner(pid: u64, host: &dyn ForegroundProcHost) -> Result<Owner, ProbeError> {
    let birth = ours(pid, host)?;
    let argv = command_line(pid, host)?;
    if !has_ui_server_flag(&argv) {
        return Err(ProbeError::Unavailable(Diagnostic::NotOptedIn));
    }
    let mut listener = ListenerIdentity {
        pid,
        birth: birth.clone(),
    };
    let mut sockets = listening(pid, host)?;
    if sockets.is_empty()
        && let Some(runtime) = launched_runtime(pid, &argv, host)?
    {
        sockets = listening(runtime.pid, host)?;
        listener = runtime;
    }
    if sockets.len() != 1 {
        return Err(ProbeError::Unavailable(Diagnostic::EndpointUnproved));
    }
    let endpoint = &sockets[0];
    let Some(host_str) = loopback_host(&endpoint.address) else {
        return Err(ProbeError::Unavailable(Diagnostic::EndpointUnproved));
    };
    Ok(Owner {
        pid,
        birth,
        listener,
        endpoint: Endpoint {
            host: host_str.to_string(),
            address: endpoint.address.clone(),
            port: endpoint.port,
            inode: endpoint.inode.clone(),
        },
    })
}

fn unchanged(expected: &Owner, host: &dyn ForegroundProcHost) -> Result<(), ProbeError> {
    let current = prove_owner(expected.pid, host)?;
    if !same_owner(&current, expected) {
        return Err(ProbeError::Unavailable(Diagnostic::ProcessChanged));
    }
    Ok(())
}

fn accepted_by_owner(
    expected: &Owner,
    local_port: Option<u16>,
    host: &dyn ForegroundProcHost,
) -> Result<bool, ProbeError> {
    unchanged(expected, host)?;
    let Some(local_port) = local_port else {
        return Ok(false);
    };
    let inodes = socket_inodes(expected.listener.pid, host)?;
    let entries = tcp_entries(expected.listener.pid, host)?;
    Ok(entries.iter().any(|entry| {
        entry.state == "01"
            && inodes.contains(&entry.inode)
            && entry.address == expected.endpoint.address
            && entry.port == expected.endpoint.port
            && entry.remote_address == expected.endpoint.address
            && entry.remote_port == local_port
    }))
}

fn find_header_boundary(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_content_length_header(header_bytes: &[u8]) -> Result<usize, Diagnostic> {
    let header_str = String::from_utf8_lossy(header_bytes);
    let mut matched_len: Option<usize> = None;
    let mut cl_count = 0usize;
    for line in header_str.split("\r\n") {
        let bytes = line.as_bytes();
        if bytes
            .get(..15)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"Content-Length:"))
        {
            cl_count += 1;
            if bytes
                .get(..16)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"Content-Length: "))
            {
                let digits = &line[16..];
                if is_all_ascii_digits(digits) {
                    matched_len = digits.parse::<usize>().ok();
                }
            }
        }
    }
    if cl_count != 1 {
        return Err(Diagnostic::MalformedRpc);
    }
    match matched_len {
        Some(len) if (1..=MAX_MESSAGE).contains(&len) => Ok(len),
        _ => Err(Diagnostic::MalformedRpc),
    }
}

/// Stateful JSON-RPC Content-Length stream decoder and notification tracker.
#[derive(Debug, Default)]
pub struct RpcFrameDecoder {
    bytes: Vec<u8>,
    revision: u64,
}

impl RpcFrameDecoder {
    /// Creates an empty decoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current lifecycle revision counter.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Increments the revision counter (e.g., when foreground selection changes).
    pub fn bump_revision(&mut self) {
        self.revision += 1;
    }

    /// Returns `true` if no unread bytes remain buffered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Feeds incoming bytes and returns `Ok(Some(result))` when a response matching `pending_id` arrives.
    pub fn feed(
        &mut self,
        chunk: &[u8],
        pending_id: Option<u64>,
    ) -> Result<Option<Value>, Diagnostic> {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > MAX_MESSAGE + MAX_HEADER_BYTES {
            return Err(Diagnostic::MalformedRpc);
        }
        loop {
            let Some(boundary) = find_header_boundary(&self.bytes) else {
                if self.bytes.len() > MAX_HEADER_BYTES {
                    return Err(Diagnostic::MalformedRpc);
                }
                return Ok(None);
            };
            if boundary > MAX_HEADER_BYTES {
                return Err(Diagnostic::MalformedRpc);
            }
            let length = parse_content_length_header(&self.bytes[..boundary])?;
            let frame_end = boundary + 4 + length;
            if self.bytes.len() < frame_end {
                return Ok(None);
            }
            let body_slice = &self.bytes[boundary + 4..frame_end];
            let body_str = std::str::from_utf8(body_slice).map_err(|_| Diagnostic::MalformedRpc)?;
            let value: Value =
                serde_json::from_str(body_str).map_err(|_| Diagnostic::MalformedRpc)?;
            self.bytes.drain(..frame_end);

            let Some(obj) = value.as_object() else {
                return Err(Diagnostic::MalformedRpc);
            };
            if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                return Err(Diagnostic::MalformedRpc);
            }
            if !obj.contains_key("id") {
                let Some(method) = obj.get("method").and_then(Value::as_str) else {
                    return Err(Diagnostic::MalformedRpc);
                };
                if method == "session.lifecycle" {
                    let Some(params) = obj.get("params").and_then(Value::as_object) else {
                        return Err(Diagnostic::MalformedRpc);
                    };
                    let Some(ev_type) = params.get("type").and_then(Value::as_str) else {
                        return Err(Diagnostic::MalformedRpc);
                    };
                    let Some(sid) = params.get("sessionId").and_then(Value::as_str) else {
                        return Err(Diagnostic::MalformedRpc);
                    };
                    if !is_valid_session_id(sid) {
                        return Err(Diagnostic::MalformedRpc);
                    }
                    if ev_type != "session.created" && ev_type != "session.updated" {
                        self.revision += 1;
                    }
                }
                continue;
            }

            let Some(expected_id) = pending_id else {
                return Err(Diagnostic::MalformedRpc);
            };
            if obj.get("id").and_then(Value::as_u64) != Some(expected_id)
                || obj.contains_key("method")
            {
                return Err(Diagnostic::MalformedRpc);
            }
            if obj.contains_key("error") {
                return Err(Diagnostic::RpcRejected);
            }
            let Some(result) = obj.get("result") else {
                return Err(Diagnostic::MalformedRpc);
            };
            return Ok(Some(result.clone()));
        }
    }
}

struct ForegroundClient {
    generation: String,
    expected: Owner,
    conn: Box<dyn RpcConnection>,
    decoder: RpcFrameDecoder,
    sequence: u64,
    ready: bool,
    /// `None` = never queried (`undefined`), `Some(None)` = `null`, `Some(Some(id))` = selected ID.
    selected: Option<Option<String>>,
    failure: Option<Diagnostic>,
    last_used_ms: Option<u64>,
}

impl ForegroundClient {
    fn new(expected: Owner, conn: Box<dyn RpcConnection>, generation: String) -> Self {
        Self {
            generation,
            expected,
            conn,
            decoder: RpcFrameDecoder::new(),
            sequence: 0,
            ready: false,
            selected: None,
            failure: None,
            last_used_ms: None,
        }
    }

    fn close(&mut self, error: Diagnostic) {
        if self.failure.is_some() {
            return;
        }
        self.failure = Some(error);
        self.conn.close();
    }

    fn check(&self) -> Result<(), Diagnostic> {
        if let Some(err) = self.failure {
            Err(err)
        } else {
            Ok(())
        }
    }

    fn drain_incoming(&mut self) {
        if self.failure.is_some() || self.conn.is_destroyed() {
            return;
        }
        loop {
            match self.conn.poll_available() {
                Ok(Some(chunk)) if !chunk.is_empty() => {
                    if let Err(diag) = self.decoder.feed(&chunk, None) {
                        self.close(diag);
                        return;
                    }
                }
                Ok(_) => return,
                Err(diag) => {
                    self.close(diag);
                    return;
                }
            }
        }
    }

    fn still_selected(&mut self, session_id: &str, binding: &str) -> bool {
        self.drain_incoming();
        self.failure.is_none()
            && !self.conn.is_destroyed()
            && self.decoder.is_empty()
            && self.selected.as_ref().and_then(|s| s.as_deref()) == Some(session_id)
            && format!("{}:{}", self.generation, self.decoder.revision()) == binding
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        host: &dyn ForegroundProcHost,
    ) -> Result<Value, Diagnostic> {
        self.check()?;
        self.sequence += 1;
        let id = self.sequence;
        let body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|_| Diagnostic::MalformedRpc)?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        let mut frame = Vec::with_capacity(header.len() + body.len());
        frame.extend_from_slice(header.as_bytes());
        frame.extend_from_slice(&body);
        self.conn.write_all(&frame)?;

        // First drain any already-buffered bytes before blocking on read_chunk.
        if let Some(res) = self.decoder.feed(&[], Some(id))? {
            return Ok(res);
        }

        let deadline = host.now_ms().saturating_add(COPILOT_RPC_TIMEOUT_MS);
        loop {
            let now = host.now_ms();
            if now > deadline {
                return Err(Diagnostic::RpcTimeout);
            }
            let remaining = deadline.saturating_sub(now).max(1);
            match self.conn.read_chunk(remaining)? {
                Some(chunk) if !chunk.is_empty() => {
                    if let Some(res) = self.decoder.feed(&chunk, Some(id))? {
                        return Ok(res);
                    }
                }
                Some(_) => {
                    // Empty chunk without EOF: yield briefly and re-check deadline.
                    if host.now_ms() >= deadline {
                        return Err(Diagnostic::RpcTimeout);
                    }
                    host.sleep_ms(5);
                }
                None => return Err(Diagnostic::RpcFailed),
            }
        }
    }

    fn ensure_ready(&mut self, host: &dyn ForegroundProcHost) -> Result<(), ProbeError> {
        if self.ready {
            return Ok(());
        }
        let deadline = host.now_ms().saturating_add(COPILOT_RPC_TIMEOUT_MS);
        while !accepted_by_owner(&self.expected, self.conn.local_port(), host)? {
            self.check()?;
            if host.now_ms() > deadline {
                return Err(ProbeError::Unavailable(Diagnostic::RpcTimeout));
            }
            host.sleep_ms(5);
        }
        let result = self.request("connect", json!({}), host)?;
        let Some(obj) = result.as_object() else {
            return Err(ProbeError::Unavailable(Diagnostic::UnsupportedProtocol));
        };
        let proto = obj.get("protocolVersion").and_then(Value::as_u64);
        if proto != Some(3) && proto != Some(4) {
            return Err(ProbeError::Unavailable(Diagnostic::UnsupportedProtocol));
        }
        if obj.get("ok") != Some(&Value::Bool(true)) {
            return Err(ProbeError::Unavailable(Diagnostic::MalformedRpc));
        }
        self.ready = true;
        Ok(())
    }

    fn selection(&mut self, host: &dyn ForegroundProcHost) -> Result<String, Diagnostic> {
        let result = self.request("session.getForeground", json!({}), host)?;
        self.check()?;
        let Some(obj) = result.as_object() else {
            return Err(Diagnostic::MalformedRpc);
        };
        let selected = match obj.get("sessionId") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if is_valid_session_id(s) => Some(s.clone()),
            _ => return Err(Diagnostic::MalformedRpc),
        };
        if let Some(prev) = &self.selected
            && prev != &selected
        {
            self.decoder.bump_revision();
        }
        self.selected = Some(selected.clone());
        selected.ok_or(Diagnostic::NoForeground)
    }

    fn read(
        &mut self,
        activity: bool,
        host: &dyn ForegroundProcHost,
    ) -> Result<CopilotForeground, ProbeError> {
        self.ensure_ready(host)?;
        let first = self.selection(host)?;
        let revision = self.decoder.revision();
        let processing = if activity {
            let reply = self.request(
                "session.metadata.isProcessing",
                json!({ "sessionId": first }),
                host,
            )?;
            let Some(flag) = reply
                .as_object()
                .and_then(|o| o.get("processing"))
                .and_then(Value::as_bool)
            else {
                return Err(ProbeError::Unavailable(Diagnostic::MalformedRpc));
            };
            Some(flag)
        } else {
            None
        };
        let second = self.selection(host)?;
        self.check()?;
        if !accepted_by_owner(&self.expected, self.conn.local_port(), host)? {
            return Err(ProbeError::Unavailable(Diagnostic::ProcessChanged));
        }
        self.check()?;
        if first != second || revision != self.decoder.revision() || !self.decoder.is_empty() {
            return Err(ProbeError::Unavailable(Diagnostic::ForegroundChanged));
        }
        self.last_used_ms = Some(host.now_ms());
        Ok(CopilotForeground::Selected {
            session_id: second,
            binding: format!("{}:{}", self.generation, self.decoder.revision()),
            processing,
        })
    }
}

/// Pooled Copilot foreground/activity JSON-RPC client manager.
#[derive(Default)]
pub struct ForegroundClientPool {
    clients: HashMap<u64, ForegroundClient>,
    activity_clients: HashMap<u64, ForegroundClient>,
}

impl ForegroundClientPool {
    /// Creates an empty client pool.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Closes and removes all pooled foreground and activity clients.
    pub fn forget_copilot_foreground(&mut self) {
        for client in self.clients.values_mut() {
            client.close(Diagnostic::RpcFailed);
        }
        self.clients.clear();
        for client in self.activity_clients.values_mut() {
            client.close(Diagnostic::RpcFailed);
        }
        self.activity_clients.clear();
    }

    /// Invalidate a completed lookup if this same event stream changed or broke during the screen read.
    pub fn copilot_selection_unchanged(
        &mut self,
        pid: u64,
        session_id: &str,
        binding: &str,
    ) -> bool {
        self.clients
            .get_mut(&pid)
            .is_some_and(|c| c.still_selected(session_id, binding))
    }

    /// Returns the number of currently pooled clients (for diagnostics/testing).
    #[must_use]
    pub fn pool_len(&self, activity: bool) -> usize {
        if activity {
            self.activity_clients.len()
        } else {
            self.clients.len()
        }
    }

    /// Attach only to an already-enabled, process-owned endpoint; never launch a server or send control methods.
    pub fn read_copilot_foreground(
        &mut self,
        pid: u64,
        activity: bool,
        host: &dyn ForegroundProcHost,
        connector: &dyn RpcConnector,
    ) -> Result<CopilotForeground, OpsError> {
        if host.platform() != Platform::Linux {
            return Ok(CopilotForeground::Unavailable {
                diagnostic: Diagnostic::UnsupportedPlatform,
            });
        }
        let pool = if activity {
            &mut self.activity_clients
        } else {
            &mut self.clients
        };

        let attempt = (|| -> Result<CopilotForeground, ProbeError> {
            let expected = prove_owner(pid, host)?;
            // Evict idle or mismatched client before reusing.
            let should_evict = pool.get(&pid).is_some_and(|existing| {
                let idle_expired = existing
                    .last_used_ms
                    .is_some_and(|ts| host.now_ms().saturating_sub(ts) >= IDLE_TIMEOUT_MS);
                existing.failure.is_some()
                    || existing.conn.is_destroyed()
                    || idle_expired
                    || !same_owner(&existing.expected, &expected)
            });
            if should_evict && let Some(mut old) = pool.remove(&pid) {
                let diag = if !same_owner(&old.expected, &expected) {
                    Diagnostic::ProcessChanged
                } else {
                    Diagnostic::RpcFailed
                };
                old.close(diag);
            }

            if !pool.contains_key(&pid) {
                if pool.len() >= MAX_POOL_SIZE {
                    return Err(ProbeError::Unavailable(Diagnostic::EndpointUnproved));
                }
                let conn = connector.connect(
                    &expected.endpoint.host,
                    expected.endpoint.port,
                    COPILOT_RPC_TIMEOUT_MS,
                )?;
                let generation = host.new_generation_id();
                pool.insert(pid, ForegroundClient::new(expected, conn, generation));
            }

            let Some(client) = pool.get_mut(&pid) else {
                return Err(ProbeError::Unavailable(Diagnostic::RpcFailed));
            };
            client.read(activity, host)
        })();

        match attempt {
            Ok(selected) => Ok(selected),
            Err(ProbeError::Unavailable(diagnostic)) => {
                let keep_open = matches!(
                    diagnostic,
                    Diagnostic::ForegroundChanged | Diagnostic::NoForeground
                ) || (activity && diagnostic == Diagnostic::RpcRejected);
                if !keep_open && let Some(mut client) = pool.remove(&pid) {
                    client.close(diagnostic);
                }
                Ok(CopilotForeground::Unavailable { diagnostic })
            }
            Err(ProbeError::Errno { code, .. }) if is_unavailable_errno(&code) => {
                if let Some(mut client) = pool.remove(&pid) {
                    client.close(Diagnostic::ProcessUnproved);
                }
                Ok(CopilotForeground::Unavailable {
                    diagnostic: Diagnostic::ProcessUnproved,
                })
            }
            Err(ProbeError::Errno { code, message }) => Err(OpsError::ProcessProbe {
                code: Some(code),
                message,
            }),
            Err(ProbeError::Unexpected(err)) => Err(err),
        }
    }
}

/// Real Linux [`ForegroundProcHost`] backed by `/proc` and monotonic clock.
pub struct SystemForegroundProcHost {
    epoch: Instant,
}

impl Default for SystemForegroundProcHost {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemForegroundProcHost {
    #[must_use]
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }
}

struct LinuxBirthHost;

impl ProcessOwnerHost for LinuxBirthHost {
    fn platform(&self) -> Platform {
        Platform::current()
    }

    fn probe_process(&self, pid: u64) -> ovis_launch_process_utils::process_owner::ProcessProbe {
        if fs::metadata(format!("/proc/{pid}")).is_ok() {
            ovis_launch_process_utils::process_owner::ProcessProbe::Running
        } else {
            ovis_launch_process_utils::process_owner::ProcessProbe::Absent
        }
    }

    fn read_proc_stat(
        &self,
        pid: u64,
    ) -> Result<String, ovis_launch_process_utils::LaunchProcessError> {
        let path = format!("/proc/{pid}/stat");
        fs::read_to_string(&path)
            .map_err(|e| ovis_launch_process_utils::LaunchProcessError::io(Some(path), e))
    }

    fn read_boot_id(&self) -> Result<String, ovis_launch_process_utils::LaunchProcessError> {
        let path = "/proc/sys/kernel/random/boot_id".to_string();
        fs::read_to_string(&path)
            .map_err(|e| ovis_launch_process_utils::LaunchProcessError::io(Some(path), e))
    }

    fn run_command(
        &self,
        _req: &ovis_herdr_env::env_traits::CommandRequest,
    ) -> Result<
        ovis_herdr_env::env_traits::CommandOutput,
        ovis_launch_process_utils::LaunchProcessError,
    > {
        Err(ovis_launch_process_utils::LaunchProcessError::io(
            None,
            io::Error::new(
                io::ErrorKind::Unsupported,
                "LinuxBirthHost does not spawn subprocesses",
            ),
        ))
    }
}

impl ForegroundProcHost for SystemForegroundProcHost {
    fn platform(&self) -> Platform {
        Platform::current()
    }

    fn current_uid(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            fs::metadata("/proc/self").ok().map(|m| m.uid())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn proc_uid(&self, pid: u64) -> Result<u32, ProcFsError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(format!("/proc/{pid}"))
                .map(|m| m.uid())
                .map_err(|e| ProcFsError::from_io(&e))
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            Err(ProcFsError::Other("unsupported platform".to_string()))
        }
    }

    fn read_process_birth(&self, pid: u64) -> BirthReading {
        read_process_birth(pid, &LinuxBirthHost)
    }

    fn read_bounded_file(&self, path: &str, limit: usize) -> Result<String, ProcFsError> {
        let mut file = File::open(path).map_err(|e| ProcFsError::from_io(&e))?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let max_read = (limit + 1).saturating_sub(buf.len()).min(chunk.len());
            if max_read == 0 {
                return Err(ProcFsError::TooLarge);
            }
            let n = file
                .read(&mut chunk[..max_read])
                .map_err(|e| ProcFsError::from_io(&e))?;
            if n == 0 {
                return Ok(String::from_utf8_lossy(&buf).into_owned());
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > limit {
                return Err(ProcFsError::TooLarge);
            }
        }
    }

    fn list_dir(&self, path: &str) -> Result<Vec<String>, ProcFsError> {
        let rd = fs::read_dir(path).map_err(|e| ProcFsError::from_io(&e))?;
        let mut names = Vec::new();
        for entry in rd {
            let entry = entry.map_err(|e| ProcFsError::from_io(&e))?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }

    fn read_link(&self, path: &str) -> Result<String, ProcFsError> {
        fs::read_link(path)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| ProcFsError::from_io(&e))
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// Real loopback TCP [`RpcConnection`] implementation.
struct TcpRpcConnection {
    stream: TcpStream,
    destroyed: bool,
}

impl RpcConnection for TcpRpcConnection {
    fn local_port(&self) -> Option<u16> {
        self.stream.local_addr().ok().map(|a| a.port())
    }

    fn is_destroyed(&self) -> bool {
        self.destroyed
    }

    fn write_all(&mut self, data: &[u8]) -> Result<(), Diagnostic> {
        self.stream
            .write_all(data)
            .map_err(|_| Diagnostic::RpcFailed)
    }

    fn read_chunk(&mut self, timeout_ms: u64) -> Result<Option<Vec<u8>>, Diagnostic> {
        self.stream
            .set_nonblocking(false)
            .map_err(|_| Diagnostic::RpcFailed)?;
        self.stream
            .set_read_timeout(Some(Duration::from_millis(timeout_ms)))
            .map_err(|_| Diagnostic::RpcFailed)?;
        let mut buf = [0u8; 8192];
        match self.stream.read(&mut buf) {
            Ok(0) => Ok(None),
            Ok(n) => Ok(Some(buf[..n].to_vec())),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Err(Diagnostic::RpcTimeout)
            }
            Err(_) => Err(Diagnostic::RpcFailed),
        }
    }

    fn poll_available(&mut self) -> Result<Option<Vec<u8>>, Diagnostic> {
        self.stream
            .set_nonblocking(true)
            .map_err(|_| Diagnostic::RpcFailed)?;
        let mut buf = [0u8; 8192];
        let res = match self.stream.read(&mut buf) {
            Ok(0) => Err(Diagnostic::RpcFailed),
            Ok(n) => Ok(Some(buf[..n].to_vec())),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(_) => Err(Diagnostic::RpcFailed),
        };
        let _ = self.stream.set_nonblocking(false);
        res
    }

    fn close(&mut self) {
        self.destroyed = true;
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Real loopback TCP [`RpcConnector`] (only connects to `127.0.0.1` or `::1`).
#[derive(Debug, Clone, Copy, Default)]
pub struct LoopbackTcpConnector;

impl RpcConnector for LoopbackTcpConnector {
    fn connect(
        &self,
        host: &str,
        port: u16,
        timeout_ms: u64,
    ) -> Result<Box<dyn RpcConnection>, Diagnostic> {
        let addr: SocketAddr = match host {
            "127.0.0.1" => SocketAddr::from(([127, 0, 0, 1], port)),
            "::1" => SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
            _ => return Err(Diagnostic::EndpointUnproved),
        };
        let stream =
            TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)).map_err(|e| {
                if e.kind() == io::ErrorKind::TimedOut {
                    Diagnostic::RpcTimeout
                } else {
                    Diagnostic::RpcFailed
                }
            })?;
        Ok(Box::new(TcpRpcConnection {
            stream,
            destroyed: false,
        }))
    }
}

#[cfg(test)]
mod utf8_header_tests {
    use super::*;

    #[test]
    fn parse_content_length_header_handles_multibyte_utf8_crossing_byte_15_16() {
        // 5 Chinese chars = 15 bytes, 6th char crosses byte 15..18 — must never panic.
        let header = "一二三四五六\r\nContent-Length: 42".as_bytes();
        assert_eq!(parse_content_length_header(header), Ok(42));
        // 14 ASCII bytes + 3-byte UTF-8 char crosses byte 15.
        let bad = "12345678901234中".as_bytes();
        assert_eq!(parse_content_length_header(bad), Err(Diagnostic::MalformedRpc));
    }
}
