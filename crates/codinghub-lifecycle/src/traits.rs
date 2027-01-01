//! Public interface base for the lifecycle crate (Stage 185 M2 block 1).
//!
//! Only three external interface traits are retained here, ahead of
//! the final `M_CUT` assembly that wires them to the real mail office
//! and the core's in-memory seat state (contract erratum 24 update,
//! C1464 §2 — all three are **required** at construction, never
//! silently skipped):
//!
//! - [`MailSender`] — send / read / kick (催投) mail, used by schedules
//!   (this block) and by watchdog / rotate (later blocks).
//! - [`TerminalIo`] — read / write / start / stop terminals, used by
//!   watchdog / revive / rotate (later blocks).
//! - [`SeatStateSource`] — list / single-query core in-memory seat
//!   states, used by watchdog (core mode) and revive recycle so the
//!   default `core` mode reads seat state directly without any
//!   socket round-trip.
//!
//! Everything else in this crate is a real implementation. Caller
//! identity is the official
//! `codinghub_rpc_types::caller::{VerifiedCaller, require_verified_caller}`;
//! this module deliberately defines no private caller type and never
//! inspects process environment / `/proc` to guess an identity.
//!
//! Two background-loop switches live here too (contract erratum 4):
//! [`LifecycleLoopSwitches`] defaults both tickers to **OFF** and exposes
//! read-only queries so `rehearse` / `live-readonly-compare` can verify
//! the closed state.

use codinghub_rpc_types::CoreRpcError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// LifecycleLoopSwitches (contract erratum 4: two independent default-OFF switches)
// ---------------------------------------------------------------------------

/// Snapshot of both background-loop switches (read-only query result).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopSwitchesSnapshot {
    /// Whether the schedule ticker loop is enabled.
    pub schedule_ticker_enabled: bool,
    /// Whether the watchdog ticker loop is enabled.
    pub watchdog_ticker_enabled: bool,
}

/// Independent default-OFF switches for the two background loops.
///
/// Both start `false` (off). The switches themselves are public fields so
/// the final assembly can hold / share one instance; read access goes
/// through [`Self::is_schedule_ticker_enabled`],
/// [`Self::is_watchdog_ticker_enabled`] and
/// [`Self::loop_switches_snapshot`].
#[derive(Debug, Default)]
pub struct LifecycleLoopSwitches {
    /// Schedule ticker switch (default `false`).
    pub schedule_ticker_enabled: AtomicBool,
    /// Watchdog ticker switch (default `false`).
    pub watchdog_ticker_enabled: AtomicBool,
}

impl LifecycleLoopSwitches {
    /// Both switches OFF.
    pub fn new() -> Self {
        Self {
            schedule_ticker_enabled: AtomicBool::new(false),
            watchdog_ticker_enabled: AtomicBool::new(false),
        }
    }

    /// Whether the schedule ticker loop is enabled.
    pub fn is_schedule_ticker_enabled(&self) -> bool {
        self.schedule_ticker_enabled.load(Ordering::SeqCst)
    }

    /// Whether the watchdog ticker loop is enabled.
    pub fn is_watchdog_ticker_enabled(&self) -> bool {
        self.watchdog_ticker_enabled.load(Ordering::SeqCst)
    }

    /// Read-only snapshot of both switches.
    pub fn loop_switches_snapshot(&self) -> LoopSwitchesSnapshot {
        LoopSwitchesSnapshot {
            schedule_ticker_enabled: self.is_schedule_ticker_enabled(),
            watchdog_ticker_enabled: self.is_watchdog_ticker_enabled(),
        }
    }

    /// Enable / disable the schedule ticker loop.
    pub fn set_schedule_ticker_enabled(&self, enabled: bool) {
        self.schedule_ticker_enabled.store(enabled, Ordering::SeqCst);
    }

    /// Enable / disable the watchdog ticker loop.
    pub fn set_watchdog_ticker_enabled(&self, enabled: bool) {
        self.watchdog_ticker_enabled.store(enabled, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// MailSender (发信 / 读信 / 催投)
// ---------------------------------------------------------------------------

/// One outbound mail request handed to [`MailSender::send_mail`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboundMailRequest {
    /// Project root the mail belongs to.
    pub project_root: PathBuf,
    /// Sender seat / system name (`"scheduler"` for schedule deliveries).
    pub from: String,
    /// Recipient seat name.
    pub to: String,
    /// Full signed body text.
    pub body: String,
    /// Mail type tag (e.g. `"schedule_trigger"`), when system-generated.
    pub mail_type: Option<String>,
    /// Optional idempotency key.
    pub idempotency_key: Option<String>,
    /// Urgent delivery flag (JS `--urgent` routing flag).
    #[serde(default)]
    pub urgent: bool,
    /// Session-scoped delivery flag (JS `--session-scoped`).
    #[serde(default)]
    pub session_scoped: bool,
    /// Native session this letter is bound to, when session-scoped
    /// (JS `--bound-native-id`).
    #[serde(default)]
    pub bound_native_id: Option<String>,
    /// Structured system code (JS `--system-code`), when present.
    #[serde(default)]
    pub system_code: Option<String>,
    /// Bypass the rotate-queue hold (JS `--bypass-rotate-queue`):
    /// watchdog system letters always arrive through this channel.
    #[serde(default)]
    pub bypass_rotate_queue: bool,
    /// System letter (JS `enqueueMail({ system: true })`).
    #[serde(default)]
    pub system: bool,
}

/// Result of a successful [`MailSender::send_mail`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboundMailResult {
    /// Newly enqueued mail id.
    pub mail_id: String,
}

/// Read-mail request for [`MailSender::read_mail`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadMailRequest {
    /// Project root the mailbox belongs to.
    pub project_root: PathBuf,
    /// Mailbox owner seat name.
    pub to: String,
    /// Maximum number of letters to return (`None` = mailbox default).
    pub limit: Option<usize>,
}

/// Result of [`MailSender::read_mail`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadMailResult {
    /// Rendered letter lines / bodies, oldest first.
    pub lines: Vec<String>,
    /// Letters delivered during the read.
    pub delivered: Vec<String>,
    /// Letters still queued after the read.
    pub remaining: usize,
}

/// Delivery failure taxonomy mirroring the JS engine checks in
/// `core/l2/schedules.mjs` (`shouldDisableOnDeliveryError`):
/// `err.disableSchedule === true || err.code === 'RECIPIENT_NOT_IN_ROSTER'`
/// auto-disables the schedule; anything else leaves it enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailSendError {
    /// Recipient is no longer in `roster.md` (`RECIPIENT_NOT_IN_ROSTER`,
    /// `disableSchedule: true` in the JS L3 deliverFn) -> auto-disable.
    RecipientNotInRoster(String),
    /// Upstream explicitly requested schedule disable
    /// (`disableSchedule === true`) -> auto-disable.
    DisableSchedule(String),
    /// Any other failure carrying a wire `code` -> not auto-disabled
    /// unless the code is `RECIPIENT_NOT_IN_ROSTER`.
    Coded {
        /// Wire error code.
        code: String,
        /// Human-readable message.
        message: String,
    },
    /// Transient / general failure -> schedule stays enabled.
    Transient(String),
}

impl MailSendError {
    /// Human-readable error message (JS `err.message`).
    pub fn message(&self) -> &str {
        match self {
            Self::RecipientNotInRoster(m) | Self::DisableSchedule(m) | Self::Transient(m) => m,
            Self::Coded { message, .. } => message,
        }
    }

    /// Wire error code, when the failure carries one.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::RecipientNotInRoster(_) => Some("RECIPIENT_NOT_IN_ROSTER"),
            Self::Coded { code, .. } => Some(code.as_str()),
            Self::DisableSchedule(_) | Self::Transient(_) => None,
        }
    }

    /// JS `shouldDisableOnDeliveryError`: `disableSchedule === true` or
    /// `code === 'RECIPIENT_NOT_IN_ROSTER'`.
    pub fn should_disable_schedule(&self) -> bool {
        match self {
            Self::RecipientNotInRoster(_) | Self::DisableSchedule(_) => true,
            Self::Coded { code, .. } => code == "RECIPIENT_NOT_IN_ROSTER",
            Self::Transient(_) => false,
        }
    }
}

impl std::fmt::Display for MailSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RecipientNotInRoster(m) => write!(f, "RECIPIENT_NOT_IN_ROSTER: {m}"),
            Self::DisableSchedule(m) => write!(f, "disable_schedule: {m}"),
            Self::Coded { code, message } => write!(f, "[{code}] {message}"),
            Self::Transient(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for MailSendError {}

/// Injectable mail gateway (发信 / 读信 / 催投).
///
/// Decoupled from `codinghub-mail`: the final `M_CUT` assembly wires the
/// real mail office implementation; tests inject a recording double.
pub trait MailSender: Send + Sync {
    /// Enqueue one outbound mail letter.
    fn send_mail(&self, req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError>;

    /// Read a mailbox (delivering queued letters as a side effect where
    /// the backing store requires it, mirroring JS `readOwnMailbox`).
    fn read_mail(&self, req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError>;

    /// Kick (催投) a mailbox so queued letters are pushed to a live terminal.
    fn kick_mail(&self, project_root: &Path, to: &str) -> Result<(), MailSendError>;
}

// ---------------------------------------------------------------------------
// TerminalIo (读写 / 启停终端)
// ---------------------------------------------------------------------------

/// Live terminal metadata returned by [`TerminalIo::list_terminals`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSnapshot {
    /// Seat role bound to the terminal.
    pub role: String,
    /// Terminal display name.
    pub name: Option<String>,
    /// herdr terminal id/address (`hc` terminal).
    pub hc_term: String,
    /// Resolved pane address.
    pub address: Option<String>,
    /// Engine id running in the terminal.
    pub engine: String,
    /// Bound native session id.
    pub native_id: Option<String>,
    /// Whether the terminal process is live.
    pub live: bool,
    /// Lifecycle / activity state label.
    pub state: Option<String>,
    /// Structured status app (`status.app`, C1448 §4.3: e.g.
    /// `claude-code` / `codex`) when the backend reports which
    /// engine app is currently running in the terminal.
    #[serde(default)]
    pub status_app: Option<String>,
    /// Foreground pid, when known.
    pub fg_pid: Option<i64>,
    /// Terminal main-process pid, when known (C1464 §4: carried
    /// through the watchdog observation conversion without loss).
    #[serde(default)]
    pub pid: Option<i64>,
    /// Terminal main-process argv (full command line tokens).
    #[serde(default)]
    pub argv: Vec<String>,
    /// Foreground process argv (`fgArgv`).
    #[serde(default)]
    pub fg_argv: Vec<String>,
    /// Terminal working directory, when known.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Terminal labels (`hc.label` key/value pairs).
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Terminal environment snapshot.
    pub env: BTreeMap<String, String>,
}

/// Start / revive request for [`TerminalIo::start_terminal`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalStartRequest {
    /// Project root the terminal belongs to.
    pub project_root: PathBuf,
    /// Seat role to start.
    pub role: String,
    /// Existing terminal to reuse, when reviving.
    pub hc_term: Option<String>,
    /// Engine override.
    pub engine: Option<String>,
    /// Model override.
    pub model: Option<String>,
    /// Thinking-effort override.
    pub effort: Option<String>,
    /// Account profile / copy override.
    pub profile: Option<String>,
    /// Recycle (fresh native session in the same shell) instead of resume.
    pub recycle: bool,
    /// Working directory for the new shell (JS `hc run --cwd`).
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Labels applied at shell creation (JS `hc run --label k=v …`),
    /// never patched in afterwards.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Keep the shell (`hc run --keep`).
    #[serde(default)]
    pub keep: bool,
}

/// Outcome of [`TerminalIo::start_terminal`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalStartOutcome {
    /// Terminal snapshot after start.
    pub terminal: Option<TerminalSnapshot>,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// Child exit code.
    pub exit_code: i32,
}

/// Injectable terminal gateway (读写 / 启停终端) for watchdog / revive /
/// rotate. Implemented by the final assembly over the real terminal
/// backend; tests inject a recording double.
pub trait TerminalIo: Send + Sync {
    /// List terminals for a project.
    fn list_terminals(&self, project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError>;

    /// Fetch one terminal directly (JS `hc get <term>`). Callers use
    /// this when a list snapshot lacks foreground argv or state
    /// instead of treating the terminal as dead.
    fn get_terminal(
        &self,
        term: &str,
    ) -> Result<Option<TerminalSnapshot>, CoreRpcError>;

    /// Send one key to a terminal (JS `hc keys <term> <key>`).
    ///
    /// The default implementation fails closed: backends without a
    /// keys channel must say so instead of silently dropping keys.
    /// Final-assembly implementations override it over the real
    /// terminal backend.
    fn send_keys(&self, _term: &str, _key: &str) -> Result<(), CoreRpcError> {
        Err(CoreRpcError::internal(
            "terminal backend does not support send_keys".to_string(),
        ))
    }

    /// Set one label on a terminal (JS `hc label <term> k=v`).
    ///
    /// The default implementation fails closed, mirroring
    /// [`Self::send_keys`]; label writes that must survive are
    /// expected to travel through [`TerminalStartRequest::labels`]
    /// at shell creation instead.
    fn set_label(&self, _term: &str, _key: &str, _value: &str) -> Result<(), CoreRpcError> {
        Err(CoreRpcError::internal(
            "terminal backend does not support set_label".to_string(),
        ))
    }

    /// Read the visible content of one terminal.
    fn read_terminal(&self, term: &str) -> Result<String, CoreRpcError>;

    /// Write text into one terminal (paste / send-keys semantics are the
    /// implementation's concern).
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError>;

    /// Start or revive a seat terminal.
    fn start_terminal(
        &self,
        req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError>;

    /// Stop one terminal.
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError>;

    /// Set whether the shell behind `term` is kept alive
    /// (`hc keep <term>` when `keep == true`, `hc keep <term> --off`
    /// when `keep == false`). Used by rotate's native-direct-pane
    /// stop-old path so the pane repopulates a shell instead of
    /// dying with the engine process.
    ///
    /// The default implementation fails closed with an explicit
    /// "does not support set_keep" error: existing downstream
    /// `TerminalIo` implementations keep compiling unchanged, and
    /// the final assembly overrides this over the real terminal
    /// backend (`hc keep` / `hc keep --off`).
    fn set_keep(&self, _term: &str, _keep: bool) -> Result<(), CoreRpcError> {
        Err(CoreRpcError::internal(
            "terminal backend does not support set_keep".to_string(),
        ))
    }
}

// ---------------------------------------------------------------------------
// SeatStateSource (核心内存席位状态：列表与单个查询，C1464 §2 必填)
// ---------------------------------------------------------------------------

/// Core in-memory seat-state source (JS `seatState.list` /
/// `seat.state.get` over the core's memory snapshot): the third
/// required external interface (contract erratum 24 update, C1464 §2).
///
/// Every constructor that used to default the core seat-state hooks
/// to `None` (`LifecycleService::new`, `WatchdogDeps::new`,
/// `RecycleContext`) now takes this trait as a **required**
/// argument, so the default `core` mode reads seat state directly
/// from the core's memory with no socket round-trip. Records are
/// the core's seat-state JSON objects (`seat`, `terminal`, `state`,
/// `effectiveState`, `watchArmed`, `stateSinceMs`, … — the same
/// shapes `fetch_core_seat_state_map` and
/// `resolve_effective_state_for_watchdog` consume).
pub trait SeatStateSource: Send + Sync {
    /// List every seat-state record for a project (core mode).
    fn list_seat_states(&self, project_root: &Path) -> Result<Vec<Value>, CoreRpcError>;

    /// Fetch one seat-state record by seat role (recycle gate and
    /// effective-state resolution pass their lookup key here).
    fn get_seat_state(
        &self,
        project_root: &Path,
        role: &str,
    ) -> Result<Option<Value>, CoreRpcError>;
}

// ---------------------------------------------------------------------------
// Small shared helpers (crate-internal)
// ---------------------------------------------------------------------------

static RANDOM_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Lowercase hex string of `nibbles` random nibbles (xorshift seeded from
/// wall-clock nanos + pid + a process counter). Used for tmp-file suffixes
/// and schedule ids (`sch-<now_ms>-<4 hex>` in the JS engine).
pub(crate) fn random_hex(nibbles: usize) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos
        ^ ((std::process::id() as u64) << 32)
        ^ RANDOM_COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::SeqCst);
    let mut out = String::with_capacity(nibbles);
    while out.len() < nibbles {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push_str(&format!("{state:016x}"));
    }
    out.truncate(nibbles);
    out
}

/// Atomic file write with `0o600` permissions (tmp file in the same
/// directory, `chmod 0600`, `rename`, final `chmod 0600`), mirroring the
/// JS `writeStore` / rotate-config writers. Parent directories are
/// created as needed; the tmp file is cleaned up on failure.
pub(crate) fn atomic_write_0600(path: &Path, content: &str) -> Result<(), CoreRpcError> {
    use crate::error::internal;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| internal(format!("failed to create directory {}: {e}", parent.display())))?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let tmp = parent.join(format!(
        ".{file_name}.tmp-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
        random_hex(8)
    ));
    let write_result = (|| -> Result<(), CoreRpcError> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp)
            .map_err(|e| internal(format!("failed to create temp file {}: {e}", tmp.display())))?;
        use std::io::Write;
        file.write_all(content.as_bytes())
            .map_err(|e| internal(format!("failed to write temp file {}: {e}", tmp.display())))?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            internal(format!(
                "failed to rename temp file {} -> {}: {e}",
                tmp.display(),
                path.display()
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
}

/// Absolute-ize `path` like JS `resolve()` (relative paths join the
/// process cwd; `.` / `..` are normalized lexically; no symlink chasing).
pub(crate) fn resolve_absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    normalize_path(&joined)
}

/// Lexical `.` / `..` normalization (keeps the root component).
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// JS `Number(value)` conversion for the JSON shapes the legacy engines
/// accept on read paths. Returns `None` for `NaN`.
pub(crate) fn js_to_number(value: &Value) -> Option<f64> {
    match value {
        Value::Null => Some(0.0),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => js_parse_number_string(s),
        Value::Array(items) => match items.as_slice() {
            [] => Some(0.0),
            [single] => js_to_number(single),
            _ => None,
        },
        Value::Object(_) => None,
    }
}

/// JS `Number(string)` grammar (subset-exact for config / engine inputs):
/// trims whitespace, empty -> 0, `Infinity` forms, `0x`/`0b`/`0o` integer
/// forms (unsigned), otherwise a decimal float. `None` means `NaN`.
pub(crate) fn js_parse_number_string(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return Some(0.0);
    }
    match s {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16).ok().map(|v| v as f64);
    }
    if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        return u64::from_str_radix(bin, 2).ok().map(|v| v as f64);
    }
    if let Some(oct) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        return u64::from_str_radix(oct, 8).ok().map(|v| v as f64);
    }
    // Reject spellings Rust's parser accepts but JS Number() maps to NaN
    // ("inf", "infinity", "NaN", hex-float leftovers, underscores).
    let plausible = s
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'));
    if !plausible {
        return None;
    }
    s.parse::<f64>().ok().filter(|v| v.is_finite() || s.contains("Infinity"))
}

/// JS `typeof value` for error messages.
pub(crate) fn js_typeof(value: &Value) -> &'static str {
    match value {
        Value::Null | Value::Array(_) | Value::Object(_) => "object",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
    }
}

/// JS `String(value)` for the scalar shapes used in error messages and
/// id normalization.
pub(crate) fn js_to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                format!("{f}")
            } else {
                n.to_string()
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => {
            serde_json::to_string(value).unwrap_or_default()
        }
    }
}

/// JS string `.length` (UTF-16 code units), as used by every legacy
/// length cap in schedules / system-prompts.
pub(crate) fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Current wall-clock milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Format epoch milliseconds as the JS `Date#toISOString()` shape
/// (`2026-12-09T15:52:57.175Z`).
pub(crate) fn millis_to_iso(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Utc
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
