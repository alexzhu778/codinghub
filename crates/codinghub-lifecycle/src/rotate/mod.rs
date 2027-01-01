//! Session-rotate (`rotate.mjs`, 6044 lines) — 1:1 Rust port
//! (Stage 185 M2 block 4).
//!
//! Module split (by responsibility, mirroring the JS file sections):
//! - [`lock`] — lock file, lifecycle label, stale-blocker cleanup,
//!   mail-internal delivery plumbing and the file-based mail-queue
//!   subset rotate.mjs consumes from `mail.mjs`.
//! - [`handoff`] — handoff directory / pending validation / transcript
//!   cleaning / git anchor / LATEST assembly / first sentence.
//! - [`surgery`] — launch-command rewriting, stop-old / capture-new,
//!   in-place `/new`, the surgery body, panel session deletion and
//!   old-session cleanup gates.
//! - [`prepare`] — `cmdPrepare` / `cmdExec` / `cmdComplete` /
//!   `cmdForce` / `cmdCancel` (+ internal `cmdAdopt`).
//! - [`search`] — read-only archive search.
//!
//! Secret redaction is *not* re-implemented here: every archive write
//! path calls `codinghub_subcli::redact::redact_secrets` (the single
//! Node-verified module, C1419). The JS re-exports `redactSecrets` /
//! `SECRET_PATTERNS` / `scanSecretsForMergeGate` / `scanSecretsInText`
//! are therefore satisfied by re-exporting that module's items (see
//! bottom of this file) instead of a second copy.
//!
//! Only the two sanctioned external traits exist in this crate
//! ([`crate::traits::TerminalIo`], [`crate::traits::MailSender`]);
//! rotate side effects that the JS reaches through `hc` / courier /
//! engines helpers go through [`RotateDeps`], a plain struct of
//! optional closures (same pattern as `revive::HealContext`) — no
//! third trait is introduced. Absent closures fail closed (no
//! process is signalled, no letter is dropped silently) exactly
//! where the JS default would have required the real terminal/mail
//! backends that the final `M_CUT` assembly injects.

pub mod blue_green;
pub mod blue_green_ops;
pub mod handoff;
pub mod lock;
pub mod prepare;
pub mod search;
pub mod surgery;
pub mod worker;

// C1484 §1/§3: the cooperative worker-signal primitive and the
// unified lock-caller surface are re-exported at the `rotate`
// module root so the assembled binary's entrypoint (and any other
// consumer) wires exactly one implementation — never a local copy.
pub use lock::{read_rotate_lock_caller, rotate_lock_caller, write_rotate_lock_caller};
pub use worker::{
    SignalAbortOutcome, WORKER_SIGNAL_ABORT_CODE, WORKER_SIGNAL_ABORT_REASON,
    WORKER_SIGNAL_ABORT_TIMEOUT, WorkerSignalController,
};

use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Constants (rotate.mjs:73-110, 206-244, 653, 2154-2159)
// ---------------------------------------------------------------------------

/// JS `LIFECYCLE_LABEL`.
pub const LIFECYCLE_LABEL: &str = "codinghub.lifecycle";
/// JS `ROTATE_LOCK_FILENAME`.
pub const ROTATE_LOCK_FILENAME: &str = ".rotate.lock";
/// JS `PENDING_HANDOFF_FILENAME`.
pub const PENDING_HANDOFF_FILENAME: &str = ".pending-handoff.md";
/// LATEST.md byte budget (JS `LATEST_MAX_BYTES`, internal).
pub const LATEST_MAX_BYTES: usize = 16 * 1024;
/// `.pending-handoff.md` QC cap (JS `PENDING_MAX_BYTES`, internal).
pub const PENDING_MAX_BYTES: usize = 24 * 1024;
/// Tool-output head retention (JS `TOOL_OUTPUT_MAX_CHARS`, internal).
pub const TOOL_OUTPUT_MAX_CHARS: usize = 800;
/// Transcript read guard (JS `TRANSCRIPT_MAX_FILE_BYTES`, internal).
pub const TRANSCRIPT_MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
/// Surgery log filename (JS `ROTATE_LOG_FILENAME`, internal).
pub const ROTATE_LOG_FILENAME: &str = "rotate.log";
/// JS `CLAUDE_SUGGESTION_ENV_ASSIGN`.
pub const CLAUDE_SUGGESTION_ENV_ASSIGN: &str = "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false";
/// JS `CLAUDE_SUGGESTION_SETTINGS_ARGS`.
pub const CLAUDE_SUGGESTION_SETTINGS_ARGS: &str = "--settings '{\"promptSuggestionEnabled\":false}'";
/// Internal JS `AGY_HOST_ENV_PREFIX` (host form without file token).
pub const AGY_HOST_ENV_PREFIX: &str = "env -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE -u AGY_CLI_DISABLE_AUTO_UPDATE -u SSH_CONNECTION -u SSH_CLIENT -u SSH_TTY AGY_SHIM_BYPASS=1 DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus";
/// JS `AGY_HOST_FILE_TOKEN_ENV_PREFIX`.
pub const AGY_HOST_FILE_TOKEN_ENV_PREFIX: &str = "env -u AGY_CLI_DISABLE_AUTO_UPDATE -u SSH_CONNECTION -u SSH_CLIENT -u SSH_TTY AGY_SHIM_BYPASS=1 AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus";
/// JS `ROTATE_TARGET_MODEL_RE` pattern text.
pub const ROTATE_TARGET_MODEL_RE: &str = r"^[A-Za-z0-9._:/@()\[\] -]{1,128}$";
/// JS `ROTATE_TARGET_PROFILE_RE` pattern text.
pub const ROTATE_TARGET_PROFILE_RE: &str = r"^[A-Za-z0-9._:-]{1,128}$";
/// JS `AGY_DEFAULT_HOME_POINTER`.
pub const AGY_DEFAULT_HOME_POINTER: &str = "antigravity-default-home";
/// JS `SHELL_PTY_RESET_SEQ` (real ESC bytes).
pub const SHELL_PTY_RESET_SEQ: &str = "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[=0;1u\x1b[<99u\x1b[>4;0m\x1b[?1049l\x1b[?25h";
/// JS `SHELL_PTY_RESET_PRINTF` (pure-ASCII printf form).
pub const SHELL_PTY_RESET_PRINTF: &str = "\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h";
/// JS `SHELL_RESET_PRINTF_ARG` (alias of the printf form).
pub const SHELL_RESET_PRINTF_ARG: &str = SHELL_PTY_RESET_PRINTF;

/// JS `ENGINE_CONFIG_DIR_ENV_VARS` (object: engine -> config-dir env var).
pub const ENGINE_CONFIG_DIR_ENV_VARS: &[(&str, &str)] = &[
    ("claude", "CLAUDE_CONFIG_DIR"),
    ("codex", "CODEX_HOME"),
    ("kimi", "KIMI_CODE_HOME"),
    ("grok", "GROK_HOME"),
    ("agy", "HOME"),
];

/// JS `NON_AGY_SANITIZE_ENV_VARS` (order = `env -u` output order).
pub const NON_AGY_SANITIZE_ENV_VARS: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "KIMI_CODE_HOME",
    "GROK_HOME",
    "CLAUDE_SHIM_BYPASS",
    "CODEX_SHIM_BYPASS",
    "KIMI_SHIM_BYPASS",
    "GROK_SHIM_BYPASS",
    "AGY_SHIM_BYPASS",
    "CODINGHUB_CODEX_APP_SERVER_URL",
    "CODINGHUB_EDITOR_DIR",
    "CODINGHUB_EDITOR_TIMEOUT",
    "CODINGHUB_EDITOR_WRAPPER_INNER",
    "EDITOR",
    "VISUAL",
];

/// Internal JS `ALL_NON_AGY_CONFIG_DIR_VARS`.
pub const ALL_NON_AGY_CONFIG_DIR_VARS: &[&str] =
    &["CLAUDE_CONFIG_DIR", "CODEX_HOME", "KIMI_CODE_HOME", "GROK_HOME"];
/// Internal JS `IMPLICIT_SEAT_PROFILE_ENGINES`.
pub const IMPLICIT_SEAT_PROFILE_ENGINES: &[&str] = &["claude", "codex", "kimi", "grok"];
/// Internal JS `ENGINE_SHIM_BYPASS_VARS` lookup.
pub fn engine_shim_bypass_var(engine: &str) -> Option<&'static str> {
    match engine {
        "claude" => Some("CLAUDE_SHIM_BYPASS"),
        "codex" => Some("CODEX_SHIM_BYPASS"),
        "kimi" => Some("KIMI_SHIM_BYPASS"),
        "grok" => Some("GROK_SHIM_BYPASS"),
        "agy" => Some("AGY_SHIM_BYPASS"),
        _ => None,
    }
}

/// JS `ENGINE_CONFIG_DIR_ENV_VARS[engine]`.
pub fn engine_config_dir_env_var(engine: &str) -> Option<&'static str> {
    ENGINE_CONFIG_DIR_ENV_VARS
        .iter()
        .find(|(id, _)| *id == engine)
        .map(|(_, var)| *var)
}

/// Whether `value` matches JS `ROTATE_TARGET_MODEL_RE`.
pub fn rotate_target_model_matches(value: &str) -> bool {
    regex::Regex::new(ROTATE_TARGET_MODEL_RE)
        .map(|re| re.is_match(value))
        .unwrap_or(false)
}

/// Whether `value` matches JS `ROTATE_TARGET_PROFILE_RE`.
pub fn rotate_target_profile_matches(value: &str) -> bool {
    regex::Regex::new(ROTATE_TARGET_PROFILE_RE)
        .map(|re| re.is_match(value))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Re-exported unified redaction (JS lines 67-68; single implementation lives
// in codinghub-subcli — C1419 forbids a second copy here)
// ---------------------------------------------------------------------------

pub use codinghub_subcli::redact::{
    REDACTED_SECRET, SECRET_RULES, SECRET_SCAN_ALLOW_MARKER, SecretHit,
    line_allows_secret_scan, redact_secrets, scan_line_for_merge_gate,
    scan_secrets_for_merge_gate, scan_secrets_in_text,
};

/// JS `redactSecrets` name (alias of the unified
/// [`codinghub_subcli::redact::redact_secrets`]).
pub fn redact_secrets_js(text: &str) -> String {
    codinghub_subcli::redact::redact_secrets(text)
}

// ---------------------------------------------------------------------------
// Small shared types / helpers
// ---------------------------------------------------------------------------

/// Log sink mirroring JS `onLog(name, detail)`.
pub type LogFn = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// No-op log sink.
pub fn noop_log() -> LogFn {
    Arc::new(|_, _| {})
}

/// JS `shellSingleQuote` (rotate.mjs:1708).
pub fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// JS `shellSplit` (rotate.mjs:1713): minimal shell word splitter for
/// single-quote style exec lines.
pub fn shell_split(line: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut esc = false;
    let mut has = false;
    for ch in line.chars() {
        if esc {
            cur.push(ch);
            esc = false;
            continue;
        }
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    cur.push(ch);
                }
                continue;
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    esc = true;
                } else {
                    cur.push(ch);
                }
                continue;
            }
            _ => {}
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            has = true;
            continue;
        }
        if ch == '\\' {
            esc = true;
            has = true;
            continue;
        }
        if ch.is_whitespace() {
            if !cur.is_empty() || has {
                out.push(std::mem::take(&mut cur));
                has = false;
            }
            continue;
        }
        cur.push(ch);
        has = true;
    }
    if !cur.is_empty() || has {
        out.push(cur);
    }
    out
}

/// Strip ANSI escape sequences (CSI final-byte forms), the rotate-local
/// equivalent of JS `stripAnsi` for screen-read paths.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    // Consume until final byte 0x40..=0x7e.
                    for c in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC terminated by BEL or ESC\.
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\x07' {
                            break;
                        }
                        if prev_esc && c == '\\' {
                            break;
                        }
                        prev_esc = c == '\x1b';
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// JS `generateRotateId(nowMs)` (rotate.mjs:377).
pub fn generate_rotate_id(now_ms: i64) -> String {
    format!(
        "rot-{}-{}-{}",
        now_ms,
        std::process::id(),
        crate::traits::random_hex(6)
    )
}

/// JS `Number(x) || fallback` for integer env knobs.
pub fn env_i64_or(env: &HashMap<String, String>, key: &str, fallback: i64) -> i64 {
    match env.get(key).and_then(|s| s.parse::<f64>().ok()) {
        Some(v) if v != 0.0 && v.is_finite() => v as i64,
        _ => fallback,
    }
}

/// Host homedir via passwd entry (JS `os.userInfo().homedir`), falling
/// back to `$HOME`. Used only where JS `hostHomedir()` is used.
pub fn host_homedir() -> PathBuf {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(uid) = rest.split_whitespace().next()
                    && let Ok(uid) = uid.parse::<u32>()
                        && let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
                            for entry in passwd.lines() {
                                let f: Vec<&str> = entry.split(':').collect();
                                if f.len() >= 6 && f.get(2).and_then(|u| u.parse::<u32>().ok()) == Some(uid) && !f[5].is_empty() {
                                    return PathBuf::from(f[5]);
                                }
                            }
                        }
                break;
            }
        }
    }
    match std::env::var("HOME") {
        Ok(h) if !h.trim().is_empty() => PathBuf::from(h.trim()),
        _ => PathBuf::from("/"),
    }
}

/// JS `effectiveHostHome(hostHome)`: explicit > `$HOME` (from `env`) >
/// passwd host home.
pub fn effective_host_home(host_home: Option<&Path>, env: &HashMap<String, String>) -> PathBuf {
    if let Some(h) = host_home.filter(|p| !p.as_os_str().is_empty()) {
        return h.to_path_buf();
    }
    match env.get("HOME").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(h) => PathBuf::from(h),
        None => host_homedir(),
    }
}

/// Default Unix signal implementation (JS `defaultSignalPid`).
/// Returns false for invalid pids / signals / permission errors.
pub fn default_signal_pid(pid: i64, sig: &str) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let signal: libc::c_int = match sig {
            "SIGTERM" | "TERM" => libc::SIGTERM,
            "SIGKILL" | "KILL" => libc::SIGKILL,
            "SIGINT" | "INT" => libc::SIGINT,
            "SIGHUP" | "HUP" => libc::SIGHUP,
            "SIGQUIT" | "QUIT" => libc::SIGQUIT,
            "SIGUSR1" | "USR1" => libc::SIGUSR1,
            "SIGUSR2" | "USR2" => libc::SIGUSR2,
            _ => return false,
        };
        #[cfg(unix)]
        unsafe {
            libc::kill(pid as libc::pid_t, signal) == 0
        }
    }
    #[cfg(not(unix))]
    {
        let _ = sig;
        false
    }
}

/// Real sleep (JS `sleep`); non-positive waits are skipped.
pub fn default_sleep(ms: i64) {
    if ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(ms as u64));
    }
}

// ---------------------------------------------------------------------------
// Terminal observation (JS `g` from `hcGet`) + hc result
// ---------------------------------------------------------------------------

/// JS `hcGet(term)` observation shape (`g`), rotate-local.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RotateTermObs {
    /// Communication error flag (`g.error` truthiness). The original
    /// error text, when the provider carries one, is in `error_text`.
    pub error: bool,
    /// Error text when `error` carries a provider message.
    pub error_text: Option<String>,
    /// Terminal liveness label (`g.state`).
    pub state: Option<String>,
    /// Structured status: `None` = JS null/undefined, `Some(String)`
    /// = string form, `Some(Object{state,msg,app})` = object form.
    pub status: Option<Value>,
    /// `status.app` (C1448 §4.3) lifted to a first-class field so
    /// snapshot-derived observations carry the running engine app
    /// even when `status` is in string form.
    pub status_app: Option<String>,
    /// Terminal labels (`g.labels`).
    pub labels: BTreeMap<String, String>,
    /// Terminal main pid (`g.pid`).
    pub pid: Option<i64>,
    /// Foreground pid (`g.fgPid`).
    pub fg_pid: Option<i64>,
    /// Foreground argv line (`g.fgArgv`, string form in JS).
    pub fg_argv: String,
    /// Main-process argv line (`g.argv`, string form in JS).
    pub argv: String,
    /// Terminal cwd (`g.cwd`).
    pub cwd: Option<String>,
    /// Pane address (`g.address`).
    pub address: Option<String>,
    /// Terminal name (`g.name`).
    pub name: Option<String>,
    /// Pre-read screen text, when the provider already read the pane.
    pub screen: Option<String>,
}

impl RotateTermObs {
    /// Effective argv text: `fgArgv` first, else `argv` (JS
    /// `g.fgArgv || g.argv`).
    pub fn argv_text(&self) -> &str {
        if !self.fg_argv.is_empty() {
            &self.fg_argv
        } else {
            &self.argv
        }
    }

    /// `g.status.state` across string/object forms (trimmed raw).
    pub fn status_state(&self) -> Option<String> {
        match &self.status {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Object(map)) => {
                map.get("state").and_then(Value::as_str).map(str::to_string)
            }
            _ => None,
        }
    }

    /// `status.app` across the lifted field and the object form.
    pub fn status_app(&self) -> Option<String> {
        if let Some(app) = self.status_app.as_deref().filter(|s| !s.trim().is_empty()) {
            return Some(app.trim().to_string());
        }
        match &self.status {
            Some(Value::Object(map)) => map
                .get("app")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            _ => None,
        }
    }

    /// Error display text (JS interpolating `${g.error}`).
    pub fn error_display(&self) -> String {
        match &self.error_text {
            Some(t) if !t.is_empty() => t.clone(),
            _ => "hc_get_failed".to_string(),
        }
    }

    /// Convert to the watchdog/revive observation shape for the
    /// seat-env probe path.
    pub fn to_terminal_observation(&self) -> crate::watchdog::TerminalObservation {
        let (status_present, status_state, status_msg) = match &self.status {
            Some(Value::String(s)) => (true, Some(s.clone()), String::new()),
            Some(Value::Object(map)) => (
                true,
                map.get("state").and_then(Value::as_str).map(str::to_string),
                map.get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            ),
            _ => (false, None, String::new()),
        };
        crate::watchdog::TerminalObservation {
            error: self.error,
            not_found: false,
            state: self.state.clone(),
            status_present,
            status_state,
            status_msg,
            status_app: self.status_app(),
            status_ms: None,
            labels: self.labels.clone(),
            fg_pid: self.fg_pid,
            pid: self.pid,
            cwd: self.cwd.clone(),
            // C1464 §4: argv/address/name carry through without loss.
            argv: codinghub_engines::tokenize_argv(&self.argv),
            fg_argv: codinghub_engines::tokenize_argv(&self.fg_argv),
            address: self.address.clone(),
            name: self.name.clone(),
            screen: self.screen.clone(),
        }
    }

    /// Build from a terminal snapshot (the `get_terminal` shape):
    /// carries argv/fg_argv/cwd/labels through, unlike the older
    /// env-only packing.
    pub fn from_terminal_snapshot(snap: &crate::traits::TerminalSnapshot) -> Self {
        let obs = crate::watchdog::observation_from_snapshot(Some(snap));
        let mut out = Self::from_terminal_observation(&obs);
        out.argv = snap.argv.join(" ");
        out.address = snap.address.clone();
        out.name = snap.name.clone();
        out
    }

    /// Build from a watchdog observation (service-layer mapping).
    pub fn from_terminal_observation(obs: &crate::watchdog::TerminalObservation) -> Self {
        let status = if obs.status_present {
            let mut map = Map::new();
            if let Some(s) = &obs.status_state {
                map.insert("state".to_string(), Value::String(s.clone()));
            }
            if !obs.status_msg.is_empty() {
                map.insert("msg".to_string(), Value::String(obs.status_msg.clone()));
            }
            if let Some(app) = obs.status_app.as_deref().filter(|s| !s.trim().is_empty()) {
                map.insert("app".to_string(), Value::String(app.to_string()));
            }
            Some(Value::Object(map))
        } else {
            None
        };
        Self {
            error: obs.error,
            state: obs.state.clone(),
            status,
            status_app: obs.status_app.clone(),
            labels: obs.labels.clone(),
            pid: obs.pid,
            fg_pid: obs.fg_pid,
            fg_argv: obs.fg_argv.join(" "),
            // C1464 §4: argv/address/name carry through without loss.
            argv: obs.argv.join(" "),
            address: obs.address.clone(),
            name: obs.name.clone(),
            cwd: obs.cwd.clone(),
            screen: obs.screen.clone(),
            ..Default::default()
        }
    }
}

/// JS `hc(...)` result subset (`{status, out, err, error}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HcResult {
    /// Exit status (`0` = success).
    pub status: i64,
    /// Captured stdout.
    pub out: String,
    /// Captured stderr.
    pub err: String,
    /// Transport-level error text, when any.
    pub error: Option<String>,
}

impl HcResult {
    /// Successful result.
    pub fn ok(out: impl Into<String>) -> Self {
        Self {
            status: 0,
            out: out.into(),
            err: String::new(),
            error: None,
        }
    }
    /// Failed result with stderr text.
    pub fn fail(err: impl Into<String>) -> Self {
        Self {
            status: 1,
            out: String::new(),
            err: err.into(),
            error: None,
        }
    }
    /// Whether the call succeeded (`status === 0`).
    pub fn is_ok(&self) -> bool {
        self.status == 0 && self.error.is_none()
    }
}

// ---------------------------------------------------------------------------
// Deps (injectable side-effect closures; NOT a trait)
// ---------------------------------------------------------------------------

/// `hc` runner closure (JS `hc(args, timeoutMs)`).
pub type HcFn = Arc<dyn Fn(&[String], i64) -> HcResult + Send + Sync>;
/// `hcGet` closure.
pub type HcGetFn = Arc<dyn Fn(&str) -> RotateTermObs + Send + Sync>;
/// Sleep closure (JS `deps.sleep`).
pub type SleepFn = Arc<dyn Fn(i64) + Send + Sync>;
/// Clock closure (JS `deps.now`).
pub type NowFn = Arc<dyn Fn() -> i64 + Send + Sync>;
/// Signal closure (JS `deps.signalPid`).
pub type SignalPidFn = Arc<dyn Fn(i64, &str) -> bool + Send + Sync>;
/// Pid-alive closure (JS `deps.isPidAlive`).
pub type IsPidAliveFn = Arc<dyn Fn(i64, &Path) -> bool + Send + Sync>;
/// Proc-env reader closure (JS `deps.readProcEnvVar`).
pub type ReadProcEnvFn = Arc<dyn Fn(i64, &str, &Path) -> Option<String> + Send + Sync>;
/// Release-keep callback (JS `keepReleases` entries).
pub type ReleaseKeepFn = Arc<dyn Fn() + Send + Sync>;
/// Raw-command deliver closure (in-place `/new`).
pub type DeliverRawFn = Arc<dyn Fn(&str) -> RawDeliverOutcome + Send + Sync>;
/// Engine session-id listing closure.
pub type ListSessionIdsFn = Arc<dyn Fn(&str, &ListSessionsCtx) -> Vec<String> + Send + Sync>;
/// Screen reader closure (`Fn() -> String` form).
pub type ScreenReadFn = Arc<dyn Fn() -> String + Send + Sync>;
/// New-id lookup closure (`Fn() -> Option<String>` form).
pub type LookupNewIdFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;
/// `&str -> Option<PathBuf>` resolver closure.
pub type StrToPathOptFn = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;
/// `&str -> Option<Value>` resolver closure (profile resolvers).
pub type StrToValueOptFn = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;
/// Roster update closure (JS `updateRoster...` seams).
pub type RosterUpdateFn = Arc<dyn Fn(&Path, &str, &str) -> Value + Send + Sync>;
/// Registry update closure (JS `syncProjectRegistry` seam).
pub type RegistryUpdateFn = Arc<dyn Fn(&Path, &Value, &str) -> Value + Send + Sync>;
/// Model/effort verifier closure.
pub type VerifyModelFn =
    Arc<dyn Fn(&str, &str, Option<&str>, Option<&str>) -> (Option<String>, Option<String>) + Send + Sync>;
/// Terminal read closure (`hcRead` by term).
pub type TermReadFn = Arc<dyn Fn(&str) -> String + Send + Sync>;
/// Native-id-by-engine lookup closure.
pub type LookupNativeIdFn =
    Arc<dyn Fn(&str, &LookupNativeIdCtx) -> NativeIdLookupOutcome + Send + Sync>;
/// Session storage measurement closure.
pub type MeasureStorageFn = Arc<dyn Fn(&str, &ListSessionsCtx) -> StorageInfo + Send + Sync>;
/// Argv native-id extraction closure.
pub type ExtractIdFn = Arc<dyn Fn(&str, &str) -> Option<String> + Send + Sync>;
/// Transcript path resolution closure.
pub type ResolveTranscriptFn =
    Arc<dyn Fn(&str, &str, &ListSessionsCtx) -> Option<PathBuf> + Send + Sync>;
/// `(engine, id) -> bool` probe closure.
pub type StrPairBoolFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
/// `(engine, id, iso-opts) -> bool` liveness closure.
pub type StrMapBoolFn = Arc<dyn Fn(&str, &str, &BTreeMap<String, String>) -> bool + Send + Sync>;
/// System-mail delivery closure (JS `deliverSystemNowPreferServer`).
pub type DeliverSystemNowFn =
    Arc<dyn Fn(&Path, &str, &str, &DeliverCallOpts, &RotateDeps) -> DeliverOutcome + Send + Sync>;
/// Local courier delivery closure.
pub type LocalDeliverFn = Arc<dyn Fn(&LocalDeliverReq) -> DeliverOutcome + Send + Sync>;
/// Internal HTTP POST closure.
pub type PostInternalFn = Arc<dyn Fn(&Value, i64) -> PostInternalOutcome + Send + Sync>;
/// Paste-no-enter closure (draft restore).
pub type PasteNoEnterFn = Arc<dyn Fn(&str, &str) -> PasteOutcome + Send + Sync>;
/// Terminal draft clearer closure.
pub type ClearDraftFn = Arc<dyn Fn(&str) + Send + Sync>;
/// Stop-old override closure (JS `deps.stopEngine`).
pub type StopEngineFn = Arc<dyn Fn(&str, Option<i64>) -> StopOutcome + Send + Sync>;
/// Rollback override closure (JS `deps.rollbackOldSession`).
pub type RollbackFn = Arc<dyn Fn(&RollbackReq) -> RollbackOutcome + Send + Sync>;
/// Rollback notifier closure.
pub type NotifyRollbackFn = Arc<dyn Fn(&RollbackReq) + Send + Sync>;
/// Old-session panel-delete override closure.
pub type DeleteOldSessionFn = Arc<dyn Fn(&str, &str) -> PanelDeleteOutcome + Send + Sync>;
/// Pi artifact cleanup closure.
pub type CleanupPiFn = Arc<dyn Fn(&str, &PiCleanupCtx) -> PiCleanupOutcome + Send + Sync>;
/// omp snapshot capture closure.
pub type CaptureOmpFn = Arc<dyn Fn(Option<&Path>) -> Option<OmpSnapshot> + Send + Sync>;
/// omp snapshot restore closure.
pub type RestoreOmpFn = Arc<dyn Fn(&OmpSnapshot) -> OmpRestoreOutcome + Send + Sync>;
/// Capabilities fetch closure (agent-panel UDS).
pub type CapabilitiesFetchFn = Arc<dyn Fn() -> Option<Value> + Send + Sync>;
/// Redact closure (defaults to the unified subcli module).
pub type RedactFn = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
/// Unit bool closure (detached spawner).
pub type UnitBoolFn = Arc<dyn Fn() -> bool + Send + Sync>;
/// `&str -> bool` probe closure.
pub type StrBoolFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;
/// Rotate-lock reader closure.
pub type LockReaderFn = Arc<dyn Fn(&Path, &str) -> Option<Value> + Send + Sync>;
/// `(i64, i64)` pair closure.
pub type I64PairFn = Arc<dyn Fn(i64, i64) + Send + Sync>;
/// `&Path -> bool` probe closure.
pub type PathBoolFn = Arc<dyn Fn(&Path) -> bool + Send + Sync>;
/// Descendant listing closure.
pub type ListDescendantsFn = Arc<dyn Fn(i64, &Path) -> Vec<i64> + Send + Sync>;
/// PTY direct writer closure (JS `deps.writePty`).
pub type WritePtyFn = Arc<dyn Fn(i64, &str) + Send + Sync>;

/// Lookup context for native-id-by-engine (JS engines lookup ctx).
#[derive(Debug, Clone, Default)]
pub struct LookupNativeIdCtx {
    /// Agent pid.
    pub pid: Option<i64>,
    /// Foreground pid.
    pub fg_pid: Option<i64>,
    /// Terminal pid.
    pub term_pid: Option<i64>,
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// Foreground argv line.
    pub fg_argv: String,
    /// Home override.
    pub home: Option<PathBuf>,
    /// Proc root override.
    pub proc_root: Option<PathBuf>,
}

/// Native-id lookup outcome (JS `{nativeId, how}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeIdLookupOutcome {
    /// Found native id.
    pub native_id: Option<String>,
    /// Provenance label (JS `how`).
    pub how: Option<String>,
}

/// Context for session-id listing / storage measurement.
#[derive(Debug, Clone, Default)]
pub struct ListSessionsCtx {
    /// Agent pid.
    pub pid: Option<i64>,
    /// Foreground pid.
    pub fg_pid: Option<i64>,
    /// Terminal pid.
    pub term_pid: Option<i64>,
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// Foreground argv line.
    pub fg_argv: String,
    /// Home override.
    pub home: Option<PathBuf>,
    /// Proc root override.
    pub proc_root: Option<PathBuf>,
    /// Native id (measurement only).
    pub native_id: Option<String>,
}

/// Session storage measurement (JS `measureSessionStorage` result subset).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StorageInfo {
    /// Transcript jsonl path.
    pub jsonl_path: Option<PathBuf>,
    /// Transcript size bytes.
    pub jsonl_bytes: Option<i64>,
    /// Database path (agy).
    pub db_path: Option<PathBuf>,
    /// Database size bytes.
    pub db_bytes: Option<i64>,
    /// RSS MB (zcode).
    pub rss_mb: Option<f64>,
    /// Human display label (JS `displayLabel`).
    pub display_label: Option<String>,
}

/// Local (in-process) system-mail delivery request.
#[derive(Debug, Clone)]
pub struct LocalDeliverReq {
    /// Project root.
    pub root: PathBuf,
    /// Recipient role.
    pub role: String,
    /// Signed body text.
    pub signed_text: String,
    /// Await budget ms.
    pub await_ms: i64,
    /// Sender name.
    pub from: String,
    /// Mail type tag.
    pub mail_type: Option<String>,
    /// Engine filter.
    pub engine: Option<String>,
    /// Terminal filter.
    pub term: Option<String>,
    /// Session-scoped flag.
    pub session_scoped: bool,
    /// Bound native id.
    pub bound_native_id: Option<String>,
    /// Urgent flag.
    pub urgent: bool,
    /// Fresh pre-captured id.
    pub fresh_pre_captured_id: Option<String>,
    /// Already-enqueued letter id.
    pub enqueued_id: String,
}

/// System-mail delivery outcome (JS deliver result subset).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeliverOutcome {
    /// Whether delivery succeeded.
    pub ok: bool,
    /// Letter id.
    pub id: Option<String>,
    /// Whether enqueue deduped.
    pub deduped: bool,
    /// Error text.
    pub error: Option<String>,
    /// Reason text.
    pub reason: Option<String>,
    /// Wire code.
    pub code: Option<String>,
    /// Letter state after the attempt.
    pub state: Option<String>,
    /// Hold reason.
    pub hold: Option<String>,
    /// Delivery channel (`via`).
    pub via: Option<String>,
    /// Transport label (`http` / `error`).
    pub transport: Option<String>,
    /// HTTP status, when any.
    pub status: Option<i64>,
    /// Dead marker passthrough (JS `dead` field).
    pub dead: Option<Value>,
}

impl DeliverOutcome {
    /// Encode as the JS result object shape.
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("ok".to_string(), Value::Bool(self.ok));
        if let Some(id) = &self.id {
            map.insert("id".to_string(), Value::String(id.clone()));
        }
        map.insert("deduped".to_string(), Value::Bool(self.deduped));
        if let Some(v) = &self.error {
            map.insert("error".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.reason {
            map.insert("reason".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.code {
            map.insert("code".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.state {
            map.insert("state".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.hold {
            map.insert("hold".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.via {
            map.insert("via".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.transport {
            map.insert("transport".to_string(), Value::String(v.clone()));
        }
        if let Some(s) = self.status {
            map.insert("status".to_string(), Value::from(s));
        }
        Value::Object(map)
    }
}

/// One internal-HTTP POST outcome (JS `postInternalMailSystemNow`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PostInternalOutcome {
    /// Whether the socket connected.
    pub connected: bool,
    /// HTTP status, when a response arrived.
    pub status: Option<i64>,
    /// Parsed JSON body, when any.
    pub body: Option<Value>,
    /// Transport error code/text.
    pub error: Option<String>,
}

/// Raw-command delivery outcome (JS unified-lock deliver result subset).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawDeliverOutcome {
    /// Outcome label (`queued` / `failed` / ...).
    pub outcome: String,
    /// Failure reason.
    pub reason: Option<String>,
}

/// Paste-no-enter outcome (JS `pasteTextNoEnter` result subset).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PasteOutcome {
    /// Whether the paste succeeded.
    pub ok: bool,
    /// Whether the paste was skipped.
    pub skipped: bool,
    /// Skip/failure reason.
    pub reason: Option<String>,
    /// Failure error text.
    pub error: Option<String>,
}

/// Rollback request (JS `deps.rollbackOldSession` argument).
#[derive(Debug, Clone)]
pub struct RollbackReq {
    /// Project root.
    pub root: PathBuf,
    /// Role.
    pub role: String,
    /// Terminal.
    pub term: String,
    /// Old engine.
    pub old_engine: String,
    /// Old native id.
    pub old_native_id: Option<String>,
    /// Target engine.
    pub target_engine: String,
    /// Failure reason being rolled back from.
    pub reason: String,
}

/// Rollback outcome (JS `{ok, reason?}`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RollbackOutcome {
    /// Whether rollback succeeded.
    pub ok: bool,
    /// Failure reason.
    pub reason: Option<String>,
}

/// Stop-old outcome shared by `stopOldForeground` /
/// `stopNativeDirectViaKeep` / custom `stopEngine` deps.
#[derive(Clone, Default)]
pub struct StopOutcome {
    /// Whether the old foreground stopped back to a shell.
    pub ok: bool,
    /// Failure reason.
    pub reason: Option<String>,
    /// Machine code (`native_direct_pane`).
    pub code: Option<String>,
    /// Pre-stop failure flag: `Some(true)` = old session untouched,
    /// `Some(false)` = failure after mutation started, `None` = n/a.
    pub pre_stop_fail: Option<bool>,
    /// Poll rounds spent.
    pub rounds: Option<i64>,
    /// New shell pid after keep-stop.
    pub new_pid: Option<i64>,
    /// Whether a `keep` is still held.
    pub keep_held: bool,
    /// Release-keep callback (JS `releaseKeep`).
    pub release_keep: Option<ReleaseKeepFn>,
}

/// Agent-panel session-delete outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PanelDeleteOutcome {
    /// Whether deletion succeeded.
    pub ok: bool,
    /// Failure reason.
    pub reason: Option<String>,
    /// Response snippet on success.
    pub response: Option<String>,
}

/// Pi cleanup outcome (JS `cleanupPiSessionArtifacts` result subset).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiCleanupOutcome {
    /// Removed directories.
    pub removed_dirs: Vec<String>,
    /// Removed files.
    pub removed_files: Vec<String>,
    /// Cleanup errors.
    pub errors: Vec<String>,
}

/// omp config snapshot (JS `captureOmpConfigSnapshot` result subset).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OmpSnapshot {
    /// Config file path.
    pub config_path: Option<PathBuf>,
    /// Captured file content.
    pub content: Option<String>,
    /// Capture error text.
    pub error: Option<String>,
}

/// omp restore outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OmpRestoreOutcome {
    /// Whether restore succeeded.
    pub ok: bool,
    /// Whether the file was changed back.
    pub changed: bool,
    /// Error/reason text.
    pub error: Option<String>,
}

/// Request handed to the detached-worker spawner (C1448 §1): the
/// full surgery context a detached `rotate-worker` process needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetachedWorkerReq {
    /// Project root.
    pub root: PathBuf,
    /// Target seat role.
    pub role: String,
    /// Target engine override.
    pub engine: Option<String>,
    /// Target model override.
    pub model: Option<String>,
    /// Target effort override.
    pub effort: Option<String>,
    /// Target profile override.
    pub profile: Option<String>,
    /// Hard-fallback surgery flag.
    pub hard_fallback: bool,
    /// Watchdog-internal launch marker (C1464 §3): the worker entry
    /// maps it to `RotateCaller::watchdog_internal()`, never `human`.
    pub watchdog_internal: bool,
    /// One-time worker nonce (C1480 §2): minted by the launcher,
    /// written into `.rotate.lock` before the spawn, and passed to
    /// the independent process as `--worker-nonce`; the worker
    /// rejects execution when it does not match the lock.
    pub worker_nonce: Option<String>,
    /// Inherited flock fd (C1490 §I.3): the launcher's per-seat
    /// `flock` fd, cleared of `FD_CLOEXEC` just before the spawn
    /// and passed to the worker as `--lock-fd <fd>` (plus
    /// [`lock::ROTATE_LOCK_FD_ENV`]) so the lock transfers with
    /// zero gap. `None` outside a flock-holding launcher.
    pub lock_fd: Option<i32>,
}

/// Detached-worker spawner closure: spawns the independent worker
/// process and returns its pid (C1448 §1).
pub type SpawnDetachedWorkerFn =
    Arc<dyn Fn(&DetachedWorkerReq) -> Result<i64, String> + Send + Sync>;

/// CLI argument vector for the detached worker process. The first
/// token is the hidden `rotate-worker` subcommand so lock-owner
/// verification recognises the process by cmdline; target
/// engine/model/effort/profile and `--hard-fallback` pass through
/// verbatim, and `--detached-worker` marks worker mode.
pub fn detached_worker_args(req: &DetachedWorkerReq) -> Vec<String> {
    let mut args = vec![
        "rotate-worker".to_string(),
        req.role.clone(),
        "--project-root".to_string(),
        req.root.to_string_lossy().to_string(),
    ];
    if req.hard_fallback {
        args.push("--hard-fallback".to_string());
    }
    if req.watchdog_internal {
        args.push("--watchdog-internal".to_string());
    }
    if let Some(nonce) = req.worker_nonce.as_deref().filter(|s| !s.is_empty()) {
        args.push("--worker-nonce".to_string());
        args.push(nonce.to_string());
    }
    if let Some(fd) = req.lock_fd.filter(|fd| *fd > 2) {
        args.push("--lock-fd".to_string());
        args.push(fd.to_string());
    }
    for (flag, value) in [
        ("--engine", &req.engine),
        ("--model", &req.model),
        ("--effort", &req.effort),
        ("--profile", &req.profile),
    ] {
        if let Some(v) = value.as_deref().filter(|s| !s.is_empty()) {
            args.push(flag.to_string());
            args.push(v.to_string());
        }
    }
    args.push("--detached-worker".to_string());
    args
}

/// Real detached spawner (C1448 §1): spawns `exe` with
/// [`detached_worker_args`] in its own session (setsid, stdio
/// nulled), reaps it on a waiter thread, and returns the child pid.
/// The executable resolves from `CODINGHUB_ROTATE_WORKER_EXE` or
/// the current executable (the assembled `codinghub-core` binary
/// exposing the hidden `rotate-worker` subcommand).
pub fn default_spawn_detached_worker(req: &DetachedWorkerReq) -> Result<i64, String> {
    let exe = std::env::var("CODINGHUB_ROTATE_WORKER_EXE")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .map(Ok)
        .unwrap_or_else(|| {
            std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))
        })?;
    spawn_detached_worker_exe(&exe, req)
}

/// Spawn the detached worker from an explicit executable path.
///
/// Unix spawns go through a raw `fork`/`execvpe` (C1490 §I.3):
/// `std::process::Command` closes every inherited fd above 2 in
/// the child before exec, which would break the seamless flock
/// handoff — the detached worker must inherit the launcher's
/// very flock fd (same open file description, same number) so
/// the seat lock never lapses between launcher exit and worker
/// adoption. argv/envp are fully built before the fork; the
/// child only runs async-signal-safe calls (`setsid`, `open`,
/// `dup2`, `execvpe`). Non-unix keeps the `Command` path.
pub fn spawn_detached_worker_exe(exe: &Path, req: &DetachedWorkerReq) -> Result<i64, String> {
    #[cfg(unix)]
    {
        spawn_detached_worker_fork(exe, req)
    }
    #[cfg(not(unix))]
    {
        let lock_fd = req.lock_fd.filter(|fd| *fd > 2);
        let mut cmd = std::process::Command::new(exe);
        cmd.args(detached_worker_args(req))
            .env_remove("HC_TERMINAL_ID")
            .env_remove("ROTATE_NOW_MS");
        if let Some(fd) = lock_fd {
            cmd.env(lock::ROTATE_LOCK_FD_ENV, fd.to_string());
        } else {
            cmd.env_remove(lock::ROTATE_LOCK_FD_ENV);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = cmd.spawn().map_err(|e| {
            format!("spawn detached rotate worker ({}) failed: {e}", exe.display())
        })?;
        let pid = child.id() as i64;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(pid)
    }
}

/// Raw fork/exec spawner (C1490 §I.3): see
/// [`spawn_detached_worker_exe`]. The lock fd's `FD_CLOEXEC` is
/// cleared just before the fork (so it survives exec at the same
/// number in the child) and restored in the parent right after.
#[cfg(unix)]
fn spawn_detached_worker_fork(exe: &Path, req: &DetachedWorkerReq) -> Result<i64, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let to_cstring = |bytes: &[u8]| -> Result<CString, String> {
        CString::new(bytes)
            .map_err(|_| format!("spawn detached rotate worker ({}) failed: NUL in argv/env", exe.display()))
    };
    let exe_c = to_cstring(exe.as_os_str().as_bytes())?;
    let mut argv_c: Vec<CString> = vec![exe_c.clone()];
    for arg in detached_worker_args(req) {
        argv_c.push(to_cstring(arg.as_bytes())?);
    }
    let mut argv: Vec<*const libc::c_char> =
        argv_c.iter().map(|c| c.as_ptr()).collect();
    argv.push(std::ptr::null());
    let lock_fd = req.lock_fd.filter(|fd| *fd > 2);
    let mut envp_c: Vec<CString> = Vec::new();
    for (key, value) in std::env::vars_os() {
        if key == "HC_TERMINAL_ID"
            || key == "ROTATE_NOW_MS"
            || key == lock::ROTATE_LOCK_FD_ENV
        {
            continue;
        }
        let mut pair = key.as_os_str().as_bytes().to_vec();
        pair.push(b'=');
        pair.extend_from_slice(value.as_os_str().as_bytes());
        envp_c.push(to_cstring(&pair)?);
    }
    if let Some(fd) = lock_fd {
        envp_c.push(to_cstring(format!("{}={fd}", lock::ROTATE_LOCK_FD_ENV).as_bytes())?);
    }
    let mut envp: Vec<*const libc::c_char> =
        envp_c.iter().map(|c| c.as_ptr()).collect();
    envp.push(std::ptr::null());

    // Clear FD_CLOEXEC on the lock fd so it survives exec at the
    // same number; restored in the parent after the fork.
    let parent_flags = lock_fd.map(|fd| unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
        }
        flags
    });

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = std::io::Error::last_os_error();
        if let (Some(fd), Some(flags)) = (lock_fd, parent_flags) {
            unsafe {
                libc::fcntl(fd, libc::F_SETFD, flags);
            }
        }
        return Err(format!(
            "spawn detached rotate worker ({}) failed: fork: {err}",
            exe.display()
        ));
    }
    if pid == 0 {
        // Child: async-signal-safe calls only, then exec.
        unsafe {
            libc::setsid();
            let devnull = libc::open(
                c"/dev/null".as_ptr(),
                libc::O_RDWR,
            );
            if devnull >= 0 {
                libc::dup2(devnull, 0);
                libc::dup2(devnull, 1);
                libc::dup2(devnull, 2);
                if devnull > 2 {
                    libc::close(devnull);
                }
            }
            // C1501 §I.4: close every inherited fd except stdio
            // and this seat's own flock fd, so a long-lived worker
            // can never leak another seat's lock fd across exec
            // (which would keep that seat's flock held after this
            // worker exits). `lock_fd` keeps its number and its
            // cleared FD_CLOEXEC through exec.
            close_inherited_fds_except_lock(lock_fd);
            libc::execvpe(exe_c.as_ptr(), argv.as_ptr(), envp.as_ptr());
            libc::_exit(127);
        }
    }
    // Parent: restore FD_CLOEXEC on our copy (the child's own
    // descriptor flag is independent after fork).
    if let (Some(fd), Some(flags)) = (lock_fd, parent_flags) {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, flags);
        }
    }
    let child_pid = pid as i64;
    // Reap on a waiter thread so the detached worker never
    // lingers as a zombie of the (long-lived) parent service.
    // C1501 §I.5: a `waitpid` interrupted by a signal (`EINTR`)
    // retries instead of abandoning the reap.
    std::thread::spawn(move || unsafe {
        let mut status: libc::c_int = 0;
        loop {
            let waited = libc::waitpid(pid, &mut status, 0);
            if waited == pid {
                break;
            }
            if waited == -1 {
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(code) if code == libc::EINTR => continue,
                    _ => break,
                }
            }
            break;
        }
    });
    Ok(child_pid)
}

/// Close every inherited fd above 2 except `keep_fd` (this seat's
/// flock fd) — the forked child's pre-exec sweep (C1501 §I.4).
/// Uses `close_range(2)`; when the syscall is unavailable or
/// fails, falls back to closing each fd up to `RLIMIT_NOFILE`
/// individually. Only async-signal-safe syscalls run here.
#[cfg(unix)]
unsafe fn close_inherited_fds_except_lock(keep_fd: Option<i32>) {
    unsafe {
        let keep = keep_fd.filter(|fd| *fd > 2);
        let mut needs_fallback = false;
        match keep {
            Some(fd) => {
                let fd_u = fd as u32;
                if fd_u > 3
                    && libc::syscall(libc::SYS_close_range, 3u32, fd_u - 1, 0u32) != 0
                {
                    needs_fallback = true;
                }
                if libc::syscall(libc::SYS_close_range, fd_u + 1, u32::MAX, 0u32) != 0 {
                    needs_fallback = true;
                }
            }
            None => {
                if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) != 0 {
                    needs_fallback = true;
                }
            }
        }
        if needs_fallback {
            let mut rl: libc::rlimit = std::mem::zeroed();
            let cap: i32 = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 {
                (rl.rlim_cur as i64).min(1_048_576) as i32
            } else {
                1024
            };
            let hi = cap.max(4);
            let mut fd: i32 = 3;
            while fd < hi {
                if Some(fd) != keep {
                    libc::close(fd);
                }
                fd += 1;
            }
        }
    }
}

/// `hc` runner mapped onto the mandatory [`crate::traits::TerminalIo`]
/// gateway (C1448: no silent `hc_not_configured` skip). Commands
/// without a gateway equivalent (`run`) fail honestly. `keep`
/// delegates to [`crate::traits::TerminalIo::set_keep`] (C1490 §II.3):
/// `hc keep <term>` enables keep, `hc keep <term> --off` disables it.
pub fn hc_result_via_terminal_io(
    io: &dyn crate::traits::TerminalIo,
    args: &[String],
) -> HcResult {
    let fail = |msg: String| HcResult {
        status: 1,
        err: msg,
        ..Default::default()
    };
    let Some(cmd) = args.first().map(|s| s.as_str()) else {
        return fail("hc_no_command".to_string());
    };
    match cmd {
        "label" => {
            let Some(term) = args.get(1) else {
                return fail("hc_label_missing_term".to_string());
            };
            for assignment in &args[2..] {
                let Some((key, value)) = assignment.split_once('=') else {
                    return fail(format!("hc_label_bad_assignment:{assignment}"));
                };
                if let Err(e) = io.set_label(term, key, value) {
                    return fail(e.message);
                }
            }
            HcResult::ok("")
        }
        "interrupt" => {
            let Some(term) = args.get(1) else {
                return fail("hc_interrupt_missing_term".to_string());
            };
            match io.send_keys(term, "ctrl+c") {
                Ok(()) => HcResult::ok(""),
                Err(e) => fail(e.message),
            }
        }
        "send" => {
            let Some(term) = args.get(1) else {
                return fail("hc_send_missing_term".to_string());
            };
            let text = args[2..].join(" ");
            match io.write_terminal(term, &text) {
                Ok(()) => HcResult::ok(""),
                Err(e) => fail(e.message),
            }
        }
        "keys" => {
            let Some(term) = args.get(1) else {
                return fail("hc_keys_missing_term".to_string());
            };
            for key in &args[2..] {
                if let Err(e) = io.send_keys(term, key) {
                    return fail(e.message);
                }
            }
            HcResult::ok("")
        }
        "get" => {
            let Some(term) = args.get(1) else {
                return fail("hc_get_missing_term".to_string());
            };
            match io.get_terminal(term) {
                Ok(Some(snap)) => match serde_json::to_string(&snap) {
                    Ok(out) => HcResult::ok(out),
                    Err(e) => fail(e.to_string()),
                },
                Ok(None) => fail("terminal_not_found".to_string()),
                Err(e) => fail(e.message),
            }
        }
        "keep" => {
            let Some(term) = args.get(1).filter(|t| !t.is_empty()) else {
                return fail("hc_keep_missing_term".to_string());
            };
            let keep = !args[2..].iter().any(|a| a == "--off");
            match io.set_keep(term, keep) {
                Ok(()) => HcResult::ok(""),
                Err(e) => fail(e.message),
            }
        }
        "ls" | "list" => match io.list_terminals(Path::new("")) {
            Ok(snaps) => match serde_json::to_string(&snaps) {
                Ok(out) => HcResult::ok(out),
                Err(e) => fail(e.to_string()),
            },
            Err(e) => fail(e.message),
        },
        other => fail(format!("hc_command_unsupported:{other}")),
    }
}

/// Injectable side-effect bundle for rotate (JS `deps` object).
/// The two external gateways are **required**; library-internal
/// hooks default to their real implementations in
/// [`RotateDeps::new`] and absent closures fail closed.
/// Stage 206-S1 (Gate 5): closure signature for stashing `t_old` draft bound to `t_new`.
pub type StashOldDraftFn =
    Arc<dyn Fn(&Path, &str, &str, &str) -> Result<Option<String>, String> + Send + Sync>;

#[derive(Clone)]
pub struct RotateDeps {
    /// Environment map snapshot (JS `process.env` stand-in).
    pub env: HashMap<String, String>,
    /// `hc` runner.
    pub hc: Option<HcFn>,
    /// `hcGet` observation provider.
    pub hc_get: Option<HcGetFn>,
    /// Read-screen provider (JS `deps.hcRead`).
    pub hc_read: Option<TermReadFn>,
    /// Clock (JS `deps.now`).
    pub now_fn: Option<NowFn>,
    /// Sleep (JS `deps.sleep`).
    pub sleep_fn: Option<SleepFn>,
    /// Poll interval provider (JS `deps.pollMs`).
    pub poll_ms_fn: Option<NowFn>,
    /// Signal sender (JS `deps.signalPid`).
    pub signal_pid: Option<SignalPidFn>,
    /// Pid liveness (JS `deps.isPidAlive`).
    pub is_pid_alive: Option<IsPidAliveFn>,
    /// Proc env reader (JS `deps.readProcEnvVar`).
    pub read_proc_env_var: Option<ReadProcEnvFn>,
    /// PTY direct writer (JS `deps.writePty`).
    pub write_pty: Option<WritePtyFn>,
    /// PTY settle provider (JS `deps.ptySettleMs`).
    pub pty_settle_ms: Option<NowFn>,
    /// Stop-old timeout provider.
    pub stop_timeout_ms_fn: Option<NowFn>,
    /// Engine-foreground wait provider.
    pub engine_wait_ms_fn: Option<NowFn>,
    /// Ready-settle provider.
    pub ready_settle_ms_fn: Option<NowFn>,
    /// Null-status protection-window provider.
    pub null_status_wait_ms_fn: Option<NowFn>,
    /// New-id capture timeout provider.
    pub new_id_timeout_ms_fn: Option<NowFn>,
    /// Force-write window provider.
    pub force_wait_ms_fn: Option<NowFn>,
    /// First-sentence wait override (ms; JS `deps.firstSentenceWaitMs`).
    pub first_sentence_wait_ms: Option<i64>,
    /// First-sentence poll override (ms).
    pub first_sentence_poll_ms: Option<i64>,
    /// Proc root override.
    pub proc_root: Option<PathBuf>,
    /// Terminal gateway (required; sanctioned trait).
    pub terminal_io: Arc<dyn crate::traits::TerminalIo>,
    /// Mail gateway (required; sanctioned trait).
    pub mail_sender: Arc<dyn crate::traits::MailSender>,
    /// Descendant listing override.
    pub list_descendant_pids: Option<ListDescendantsFn>,
    /// Argv native-id extraction override.
    pub extract_id_from_argv: Option<ExtractIdFn>,
    /// Native-id lookup override.
    pub lookup_native_id: Option<LookupNativeIdFn>,
    /// Engine session listing override.
    pub list_engine_session_ids: Option<ListSessionIdsFn>,
    /// Storage measurement override.
    pub measure_session_storage: Option<MeasureStorageFn>,
    /// Transcript path resolution override.
    pub resolve_transcript_path: Option<ResolveTranscriptFn>,
    /// Native-file existence override.
    pub native_file_exists: Option<StrPairBoolFn>,
    /// Native-process liveness override (iso opts as sorted map).
    pub native_process_alive: Option<StrMapBoolFn>,
    /// System-mail delivery override (JS `deps.deliverSystemNowPreferServer`).
    pub deliver_system_now: Option<DeliverSystemNowFn>,
    /// Local courier delivery override.
    pub local_deliver: Option<LocalDeliverFn>,
    /// Internal HTTP POST override.
    pub post_internal: Option<PostInternalFn>,
    /// Raw-command delivery override (for in-place `/new`).
    pub deliver_raw_command: Option<DeliverRawFn>,
    /// Paste-no-enter override (draft restore).
    pub paste_no_enter: Option<PasteNoEnterFn>,
    /// Terminal draft clearer (JS `clearTerminalDraft`).
    pub clear_terminal_draft: Option<ClearDraftFn>,
    /// Whole stop-old override (JS `deps.stopEngine`).
    pub stop_engine: Option<StopEngineFn>,
    /// Rollback override (JS `deps.rollbackOldSession`).
    pub rollback_old_session: Option<RollbackFn>,
    /// Rollback notifier (JS `deps.notifyRollback`).
    pub notify_rollback: Option<NotifyRollbackFn>,
    /// Old-session delete override (JS `deps.deleteOldSession`).
    pub delete_old_session: Option<DeleteOldSessionFn>,
    /// Pi artifact cleanup override.
    pub cleanup_pi_artifacts: Option<CleanupPiFn>,
    /// omp snapshot capture override.
    pub capture_omp_snapshot: Option<CaptureOmpFn>,
    /// omp snapshot restore override.
    pub restore_omp_snapshot: Option<RestoreOmpFn>,
    /// omp config home override.
    pub omp_config_home: Option<PathBuf>,
    /// omp config path override.
    pub omp_config_path: Option<PathBuf>,
    /// Mail-inject explicit override: outer `None` = assemble by
    /// default, `Some(None)` = explicitly none, `Some(Some(plan))` =
    /// use plan.
    pub mail_inject: Option<Option<codinghub_engines::MailInjectPlan>>,
    /// Mail-inject enable switch (JS `deps.enableMailInject`).
    pub enable_mail_inject: Option<bool>,
    /// Stage 206-S1 (Erratum #2): caller terminal override for staging `--complete`.
    pub caller_hc_term: Option<String>,
    /// Stage 206-S1 (Erratum #2): max wait (ms) for staging `--complete` (default 60_000).
    pub staging_wait_timeout_ms: Option<u64>,
    /// Stage 206-S1 (Erratum #2): poll interval (ms) for staging `--complete` (default 200).
    pub staging_poll_interval_ms: Option<u64>,
    /// Stage 206-S1 (Gate 5): hook to stash `t_old` draft bound to `t_new`.
    pub stash_old_draft_fn: Option<StashOldDraftFn>,
    pub screen_transport: Option<Arc<dyn codinghub_mail::steps::screen::ScreenTransport>>,
    /// Stage 206-S1 (R2 #5): max wait (ms) for `agy` idle before watch re-arm (default 180_000).
    pub agy_rearm_timeout_ms: Option<u64>,
    /// Seat-env sync switch (JS `deps.seatEnvSync`).
    pub seat_env_sync: Option<bool>,
    /// Host home override (JS `deps.hostHome`).
    pub host_home: Option<PathBuf>,
    /// Home dir override (JS `deps.homeDir`).
    pub home_dir: Option<PathBuf>,
    /// Profile resolver options (JS `deps.profileEnvOpts` + flat keys).
    pub profile_env_opts: surgery::ProfileEnvOpts,
    /// Roster override (JS `deps.roster`).
    pub roster: Option<codinghub_project::roster::Roster>,
    /// Pi home override.
    pub pi_home: Option<PathBuf>,
    /// Pi sessions dir override.
    pub pi_sessions_dir: Option<PathBuf>,
    /// Pane launcher resolver override.
    pub resolve_pane_launcher: Option<StrToPathOptFn>,
    /// Rotate script self-path override (JS module URL stand-in).
    pub self_path: Option<PathBuf>,
    /// Registry file override (registry sync default impl).
    pub registry_path: Option<PathBuf>,
    /// Capabilities fetch override (agent-panel UDS).
    pub capabilities_fetch: Option<CapabilitiesFetchFn>,
    /// Capabilities snapshot path override.
    pub capabilities_snapshot_path: Option<PathBuf>,
    /// Runtime-probe env override (engines probe isolation).
    pub runtime_env_override: Option<BTreeMap<String, String>>,
    /// Redact closure (defaults to the unified subcli module).
    pub redact: Option<RedactFn>,
    /// Detached-worker spawner (final assembly; library never spawns
    /// itself by default).
    pub spawn_detached_worker: Option<UnitBoolFn>,
    /// Detached-worker spawner returning the child pid (C1448 §1;
    /// wired to [`default_spawn_detached_worker`] in
    /// [`RotateDeps::new`]). Preferred over `spawn_detached_worker`.
    pub spawn_detached_worker_fn: Option<SpawnDetachedWorkerFn>,
    /// Cooperative detached-worker stop controller (C1484 §1): the
    /// worker wrapper installs it before dispatching the surgery;
    /// `exec_surgery` checks it between steps and stops itself on
    /// request. `None` outside a detached worker — inline paths
    /// never cooperatively abort on a signal they do not own.
    pub worker_signal: Option<Arc<worker::WorkerSignalController>>,
    /// Detached-worker adoption wait override (C1490 §I.5, ms):
    /// `Some(0)` skips the `workerAdoptedAt` handshake wait (legacy
    /// fake spawners); `None` resolves env
    /// `ROTATE_WORKER_ADOPTION_TIMEOUT_MS`, else the 3000ms default.
    pub worker_adoption_timeout_ms: Option<i64>,
}

/// Options for one `deliverSystemNowPreferServer` call.
#[derive(Debug, Clone, Default)]
pub struct DeliverCallOpts {
    /// Await budget ms (default 60000).
    pub await_ms: i64,
    /// Sender name (default `rotate`).
    pub from: String,
    /// Mail type tag.
    pub mail_type: Option<String>,
    /// Target engine filter.
    pub engine: Option<String>,
    /// Target terminal.
    pub term: Option<String>,
    /// Session-scoped flag.
    pub session_scoped: bool,
    /// Bound native id.
    pub bound_native_id: Option<String>,
    /// Urgent flag.
    pub urgent: bool,
    /// Fresh pre-captured id.
    pub fresh_pre_captured_id: Option<String>,
    /// Environment map for URL/HC_BIN resolution (empty = defaults).
    pub env: HashMap<String, String>,
    /// Independent-worker delivery mode (C1460 §1): enqueue, then
    /// `mail.systemNow` only — never fall back to direct terminal
    /// delivery when the core is unreachable. The letter stays
    /// queued for the core delivery loop.
    pub detached_worker: bool,
}

/// Pi cleanup context (JS opts subset).
#[derive(Debug, Clone, Default)]
pub struct PiCleanupCtx {
    /// Agent pid.
    pub pid: Option<i64>,
    /// Home override.
    pub home: Option<PathBuf>,
    /// Sessions dir override.
    pub sessions_dir: Option<PathBuf>,
    /// Proc root override.
    pub proc_root: Option<PathBuf>,
    /// Known session stems.
    pub known_stems: Vec<String>,
}

impl RotateDeps {
    /// Fully wired deps: both external gateways are required
    /// arguments. Terminal reads (`hc_get` / `hc_read`) derive from
    /// `TerminalIo::get_terminal` / `read_terminal`; library-internal
    /// hooks (argv id extraction, native-id lookup, session listing,
    /// storage measurement, descendant listing) default to the real
    /// implementations. The generic `hc` runner stays fail-closed
    /// until the final assembly wires the real backend.
    pub fn new(
        terminal_io: Arc<dyn crate::traits::TerminalIo>,
        mail_sender: Arc<dyn crate::traits::MailSender>,
    ) -> Self {
        let get_io = terminal_io.clone();
        let read_io = terminal_io.clone();
        let list_io = terminal_io.clone();
        let list_mail = mail_sender.clone();
        let measure_io = terminal_io.clone();
        let measure_mail = mail_sender.clone();
        // C1448: real wiring for every side-effect seam, all routed
        // through the two mandatory gateways (never silent skips).
        let hc_io = terminal_io.clone();
        let paste_io = terminal_io.clone();
        let transcript_io = terminal_io.clone();
        let stash_io = terminal_io.clone();
        let transcript_mail = mail_sender.clone();
        let rollback_io = terminal_io.clone();
        let local_mail = mail_sender.clone();
        Self {
            env: codinghub_project::test_guard::process_env(),
            hc: Some(Arc::new(move |args: &[String], _timeout_ms: i64| {
                hc_result_via_terminal_io(hc_io.as_ref(), args)
            })),
            hc_get: Some(Arc::new(move |term: &str| {
                let failed = || RotateTermObs {
                    error: true,
                    error_text: Some("hc_get_failed".to_string()),
                    ..Default::default()
                };
                match get_io.get_terminal(term) {
                    Ok(Some(snap)) => RotateTermObs::from_terminal_snapshot(&snap),
                    Ok(None) => failed(),
                    Err(_) => failed(),
                }
            })),
            hc_read: Some(Arc::new(move |term: &str| {
                read_io.read_terminal(term).unwrap_or_default()
            })),
            now_fn: None,
            sleep_fn: None,
            poll_ms_fn: None,
            signal_pid: None,
            is_pid_alive: None,
            read_proc_env_var: None,
            write_pty: None,
            pty_settle_ms: None,
            stop_timeout_ms_fn: None,
            engine_wait_ms_fn: None,
            ready_settle_ms_fn: None,
            null_status_wait_ms_fn: None,
            new_id_timeout_ms_fn: None,
            force_wait_ms_fn: None,
            first_sentence_wait_ms: None,
            first_sentence_poll_ms: None,
            proc_root: None,
            terminal_io,
            mail_sender,
            list_descendant_pids: Some(Arc::new(|pid: i64, proc_root: &Path| {
                surgery::list_descendant_pids(pid, proc_root)
            })),
            extract_id_from_argv: Some(Arc::new(|engine: &str, fg_argv: &str| {
                surgery::extract_id_from_argv_default(engine, fg_argv)
            })),
            lookup_native_id: Some(Arc::new(|engine: &str, ctx: &LookupNativeIdCtx| {
                let req = crate::watchdog::LookupNativeIdRequest {
                    engine: Some(engine.to_string()),
                    pid: ctx.pid.or(ctx.fg_pid).unwrap_or(0),
                    fg_pid: ctx.fg_pid,
                    term_pid: ctx.term_pid,
                    fg_argv: codinghub_engines::tokenize_argv(&ctx.fg_argv),
                    proc_root: ctx
                        .proc_root
                        .clone()
                        .unwrap_or_else(|| PathBuf::from("/proc")),
                };
                // C1490 §V.1: the rotate capture path may use the
                // same-directory-most-recent route; watchdog roster
                // backfill (strict default) never does.
                match crate::watchdog::lookup_native_id_for_capture(&req) {
                    Ok(out) => NativeIdLookupOutcome {
                        native_id: out
                            .native_id
                            .filter(|id| id != "?" && id != "—" && !id.trim().is_empty()),
                        how: out.how,
                    },
                    Err(e) => NativeIdLookupOutcome {
                        native_id: None,
                        how: Some(e),
                    },
                }
            })),
            list_engine_session_ids: Some(Arc::new(move |engine: &str, ctx: &ListSessionsCtx| {
                let deps = RotateDeps::new(list_io.clone(), list_mail.clone());
                surgery::list_engine_session_ids_default(engine, ctx, &deps)
            })),
            measure_session_storage: Some(Arc::new(move |engine: &str, ctx: &ListSessionsCtx| {
                let deps = RotateDeps::new(measure_io.clone(), measure_mail.clone());
                surgery::measure_session_storage_default(engine, ctx, &deps)
            })),
            resolve_transcript_path: Some(Arc::new(
                move |engine: &str, id: &str, ctx: &ListSessionsCtx| {
                    let deps = RotateDeps::new(transcript_io.clone(), transcript_mail.clone());
                    surgery::resolve_session_transcript_path_default(
                        engine,
                        id,
                        ctx.home.as_deref(),
                        None,
                        &deps,
                    )
                },
            )),
            native_file_exists: None,
            native_process_alive: None,
            deliver_system_now: None,
            local_deliver: Some(Arc::new(move |req: &LocalDeliverReq| {
                match local_mail.kick_mail(&req.root, &req.role) {
                    Ok(()) => DeliverOutcome {
                        ok: true,
                        id: Some(req.enqueued_id.clone()),
                        ..Default::default()
                    },
                    Err(e) => DeliverOutcome {
                        ok: false,
                        id: Some(req.enqueued_id.clone()),
                        error: Some(e.message().to_string()),
                        state: Some("queued".to_string()),
                        ..Default::default()
                    },
                }
            })),
            post_internal: None,
            deliver_raw_command: None,
            // C1480 §3: draft restore goes through the settled
            // `codinghub-mail` safe paste (`paste_text_no_enter_sync`:
            // ESC stripped, CR normalized to LF so a bare CR can
            // never submit). The cleaned text is framed in a
            // bracketed paste (`ESC[200~ … ESC[201~`, exactly the
            // mail socket path's payload) and handed to the
            // terminal gateway — never a raw multi-line write that
            // the terminal would submit line by line, and never a
            // trailing Enter. A gateway failure surfaces as
            // `ok:false`, so callers keep the stash draft.
            paste_no_enter: Some(Arc::new(move |term: &str, text: &str| {
                let io = paste_io.clone();
                let bracketed_writer = move |t: &str,
                                             clean: &str|
                      -> codinghub_mail::pty_lock::PasteOutcome {
                    let payload = format!("\u{1b}[200~{clean}\u{1b}[201~");
                    match io.write_terminal(t, &payload) {
                        Ok(()) => codinghub_mail::pty_lock::PasteOutcome {
                            ok: true,
                            skipped: false,
                            reason: None,
                            error: None,
                            bytes: clean.len(),
                            cols: 0,
                            rows: 0,
                        },
                        Err(e) => codinghub_mail::pty_lock::PasteOutcome {
                            ok: false,
                            skipped: false,
                            reason: None,
                            error: Some(e.message),
                            bytes: 0,
                            cols: 0,
                            rows: 0,
                        },
                    }
                };
                let out = codinghub_mail::pty_lock::paste_text_no_enter_sync(
                    term,
                    text,
                    &codinghub_mail::pty_lock::PasteOpts {
                        paste_fn: Some(&bracketed_writer),
                        ..Default::default()
                    },
                );
                PasteOutcome {
                    ok: out.ok,
                    skipped: out.skipped,
                    reason: out.reason,
                    error: out.error,
                }
            })),
            clear_terminal_draft: None,
            stop_engine: None,
            rollback_old_session: Some(Arc::new(move |req: &RollbackReq| {
                let env = codinghub_project::test_guard::process_env();
                surgery::rollback_via_heal_member(req, &rollback_io, &env)
            })),
            notify_rollback: None,
            delete_old_session: None,
            cleanup_pi_artifacts: None,
            // omp capture/restore fall back to the surgery defaults
            // at their call sites, exactly like the JS deps defaults.
            capture_omp_snapshot: None,
            restore_omp_snapshot: None,
            omp_config_home: None,
            omp_config_path: None,
            mail_inject: None,
            enable_mail_inject: None,
            caller_hc_term: None,
            staging_wait_timeout_ms: None,
            staging_poll_interval_ms: None,
            stash_old_draft_fn: Some(blue_green::default_stash_old_draft(stash_io)),
            screen_transport: None,
            agy_rearm_timeout_ms: None,
            seat_env_sync: None,
            host_home: None,
            home_dir: None,
            profile_env_opts: surgery::ProfileEnvOpts::default(),
            roster: None,
            pi_home: None,
            pi_sessions_dir: None,
            resolve_pane_launcher: None,
            self_path: std::env::current_exe().ok(),
            registry_path: None,
            capabilities_fetch: None,
            capabilities_snapshot_path: None,
            runtime_env_override: None,
            redact: None,
            spawn_detached_worker: None,
            spawn_detached_worker_fn: Some(Arc::new(|req: &DetachedWorkerReq| {
                default_spawn_detached_worker(req)
            })),
            worker_signal: None,
            worker_adoption_timeout_ms: None,
        }
    }

    /// Environment value (trimmed-empty aware helpers do their own
    /// trimming, mirroring JS).
    pub fn env_get(&self, key: &str) -> String {
        self.env.get(key).cloned().unwrap_or_default()
    }

    /// Effective environment map for a call: the explicitly carried
    /// map when non-empty, else this deps snapshot.
    pub fn env_or(&self, carried: &HashMap<String, String>) -> HashMap<String, String> {
        if carried.is_empty() {
            self.env.clone()
        } else {
            carried.clone()
        }
    }

    /// JS `NOW_MS()` (deps.now override > ROTATE_NOW_MS > wall clock).
    pub fn now_ms(&self) -> i64 {
        if let Some(f) = &self.now_fn {
            return f();
        }
        match self.env.get("ROTATE_NOW_MS") {
            Some(raw) if !raw.trim().is_empty() => {
                // JS: Number(env) verbatim (NaN would poison callers;
                // Rust callers need a sane clock, so NaN falls back).
                raw.trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .map(|v| v as i64)
                    .unwrap_or_else(crate::traits::now_ms)
            }
            _ => crate::traits::now_ms(),
        }
    }

    /// Sleep through the injected sink or the real thread sleep.
    pub fn sleep_ms(&self, ms: i64) {
        match &self.sleep_fn {
            Some(f) => f(ms),
            None => default_sleep(ms),
        }
    }

    /// Interruptible sleep (C1490 §II.1): sleep `ms` in short
    /// slices through the injected sink, checking the worker
    /// signal controller between slices. Returns `false` as soon
    /// as a stop is requested (the long waits then abort at their
    /// step boundary instead of sleeping through the signal);
    /// `true` when the full duration elapsed (or no controller is
    /// installed — inline paths keep the plain `sleep_ms`).
    pub fn sleep_interruptible_ms(&self, ms: i64) -> bool {
        let Some(controller) = &self.worker_signal else {
            self.sleep_ms(ms);
            return true;
        };
        if ms <= 0 {
            return !controller.is_stop_requested();
        }
        let mut remaining = ms;
        while remaining > 0 {
            if controller.is_stop_requested() {
                return false;
            }
            let slice = remaining.min(20);
            self.sleep_ms(slice);
            remaining -= slice;
        }
        !controller.is_stop_requested()
    }

    /// Detached-worker adoption timeout (C1490 §I.5): explicit
    /// deps override, else `ROTATE_WORKER_ADOPTION_TIMEOUT_MS`
    /// (deps env, then process env), else the 3000ms default.
    pub fn worker_adoption_timeout_ms_resolved(&self) -> i64 {
        if let Some(v) = self.worker_adoption_timeout_ms {
            return v;
        }
        if let Some(raw) = self.env.get("ROTATE_WORKER_ADOPTION_TIMEOUT_MS")
            && let Ok(v) = raw.trim().parse::<i64>()
        {
            return v;
        }
        if let Ok(raw) = std::env::var("ROTATE_WORKER_ADOPTION_TIMEOUT_MS")
            && let Ok(v) = raw.trim().parse::<i64>()
        {
            return v;
        }
        3_000
    }

    /// Force-takeover flock options from this deps bundle (C1490
    /// §I.4): signal/sleep/proot from the injected hooks, grace
    /// windows from `ROTATE_FLOCK_FORCE_TERM_MS` /
    /// `ROTATE_FLOCK_FORCE_KILL_MS` (defaults 7000/5000).
    pub fn flock_force_opts(&self) -> lock::RotateFlockForceOpts {
        let grace = |key: &str, default: i64| -> i64 {
            self.env
                .get(key)
                .and_then(|raw| raw.trim().parse::<i64>().ok())
                .filter(|v| *v >= 0)
                .unwrap_or(default)
        };
        lock::RotateFlockForceOpts {
            proc_root: Some(self.proc_root_path()),
            signal_pid: self.signal_pid.clone(),
            sleep_fn: self.sleep_fn.clone(),
            term_wait_ms: grace("ROTATE_FLOCK_FORCE_TERM_MS", 7_000),
            kill_wait_ms: grace("ROTATE_FLOCK_FORCE_KILL_MS", 5_000),
        }
    }

    /// JS `POLL_MS()` (deps.pollMs > ROTATE_POLL_MS > 400; 0 -> 400).
    pub fn poll_ms(&self) -> i64 {
        if let Some(f) = &self.poll_ms_fn {
            return f();
        }
        env_i64_or(&self.env, "ROTATE_POLL_MS", 400)
    }

    /// Proc root (deps override > `/proc`).
    pub fn proc_root_path(&self) -> PathBuf {
        self.proc_root.clone().unwrap_or_else(|| PathBuf::from("/proc"))
    }

    /// `hcGet` through the injected provider, else a fail-closed
    /// error observation (never a fabricated live terminal).
    pub fn hc_get_obs(&self, term: &str) -> RotateTermObs {
        match &self.hc_get {
            Some(f) => f(term),
            None => RotateTermObs {
                error: true,
                error_text: Some("hc_get_not_configured".to_string()),
                ..Default::default()
            },
        }
    }

    /// `hc` through the injected runner, else a fail-closed result.
    pub fn hc_call(&self, args: &[String], timeout_ms: i64) -> HcResult {
        match &self.hc {
            Some(f) => f(args, timeout_ms),
            None => HcResult::fail("hc_not_configured"),
        }
    }

    /// Signal through the injected sender or the real kill default.
    pub fn signal(&self, pid: i64, sig: &str) -> bool {
        match &self.signal_pid {
            Some(f) => f(pid, sig),
            None => default_signal_pid(pid, sig),
        }
    }

    /// Pid liveness through the injected probe or the real `/proc`
    /// probe (`revive::is_pid_alive`).
    pub fn pid_alive(&self, pid: i64, proc_root: &Path) -> bool {
        match &self.is_pid_alive {
            Some(f) => f(pid, proc_root),
            None => crate::revive::is_pid_alive(pid, proc_root),
        }
    }

    /// Proc env read through the injected reader or the real one.
    pub fn read_proc_env(&self, pid: i64, name: &str, proc_root: &Path) -> Option<String> {
        match &self.read_proc_env_var {
            Some(f) => f(pid, name, proc_root),
            None => crate::seat_env::read_proc_env_var_real(pid, name, proc_root),
        }
    }

    /// `ROTATE_STOP_TIMEOUT_MS` (default 20000).
    pub fn stop_timeout_ms(&self) -> i64 {
        if let Some(f) = &self.stop_timeout_ms_fn {
            return f();
        }
        env_i64_or(&self.env, "ROTATE_STOP_TIMEOUT_MS", 20_000)
    }

    /// `ROTATE_ENGINE_WAIT_MS` (default 25000).
    pub fn engine_wait_ms(&self) -> i64 {
        if let Some(f) = &self.engine_wait_ms_fn {
            return f();
        }
        env_i64_or(&self.env, "ROTATE_ENGINE_WAIT_MS", 25_000)
    }

    /// `ROTATE_READY_SETTLE_MS` (default 500).
    pub fn ready_settle_ms(&self) -> i64 {
        if let Some(f) = &self.ready_settle_ms_fn {
            return f();
        }
        match self.env.get("ROTATE_READY_SETTLE_MS") {
            Some(raw) => raw.trim().parse::<f64>().ok().map(|v| v as i64).unwrap_or(0),
            None => 500,
        }
    }

    /// `ROTATE_NULL_STATUS_WAIT_MS` (default 4000).
    pub fn null_status_wait_ms(&self) -> i64 {
        if let Some(f) = &self.null_status_wait_ms_fn {
            return f();
        }
        match self.env.get("ROTATE_NULL_STATUS_WAIT_MS") {
            Some(raw) => raw.trim().parse::<f64>().ok().map(|v| v as i64).unwrap_or(0),
            None => 4_000,
        }
    }

    /// `ROTATE_NEWID_TIMEOUT_MS` (default 120000).
    pub fn new_id_timeout_ms(&self) -> i64 {
        if let Some(f) = &self.new_id_timeout_ms_fn {
            return f();
        }
        env_i64_or(&self.env, "ROTATE_NEWID_TIMEOUT_MS", 120_000)
    }

    /// `ROTATE_FORCE_WAIT_MS` or rotate-settings prepare timeout.
    pub fn force_wait_ms(&self) -> i64 {
        if let Some(f) = &self.force_wait_ms_fn {
            return f();
        }
        let from_env = env_i64_or(&self.env, "ROTATE_FORCE_WAIT_MS", 0);
        if from_env != 0 {
            return from_env;
        }
        let path = crate::rotate_config::get_rotate_settings_path_with_env(Some(&self.env));
        crate::rotate_config::read_rotate_settings(&path).prepare_timeout_min * 60_000
    }

    /// Host home (deps override > `$HOME` > passwd home).
    pub fn host_home_path(&self) -> PathBuf {
        effective_host_home(self.host_home.as_deref(), &self.env)
    }

    /// Home dir (deps override > `$HOME` > passwd home).
    pub fn home_dir_path(&self) -> PathBuf {
        if let Some(h) = &self.home_dir {
            return h.clone();
        }
        match self.env.get("HOME").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            Some(h) => PathBuf::from(h),
            None => host_homedir(),
        }
    }

    /// Redact through the injected closure or the unified module.
    pub fn redact_with(&self, text: &str) -> Result<String, String> {
        match &self.redact {
            Some(f) => f(text),
            None => Ok(codinghub_subcli::redact::redact_secrets(text)),
        }
    }

    /// Whether the fake-hc test harness env is present
    /// (JS `process.env.HC_BIN` truthiness, via deps env).
    pub fn hc_bin_present(&self) -> bool {
        matches!(self.env.get("HC_BIN"), Some(v) if !v.is_empty())
    }
}

// ---------------------------------------------------------------------------
// Caller identity for cmd* (JS `caller` object: {role, inHc, position?})
// ---------------------------------------------------------------------------

/// Rotate caller identity derived from `VerifiedCaller` at the RPC
/// layer (never guessed from env/proc here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotateCaller {
    /// Seat name (`human` for verified host human, else the seat
    /// name, else `unknown`). A position name is NEVER used as the
    /// seat name (C1448 §4.6): positions live in `position` only.
    pub role: String,
    /// Whether the caller runs inside an hc terminal.
    pub in_hc: bool,
    /// Position (`leader`/`supervisor`/...), when known.
    pub position: Option<String>,
    /// Subcli worker marker (C1448 §4.6): rotate verbs always
    /// refuse subcli callers.
    pub is_subcli: bool,
    /// External (non-seat) caller marker (C1448 §4.6): rotate verbs
    /// always refuse external callers.
    pub is_external: bool,
}

impl RotateCaller {
    /// Host human caller.
    pub fn human() -> Self {
        Self {
            role: "human".to_string(),
            in_hc: false,
            position: None,
            is_subcli: false,
            is_external: false,
        }
    }

    /// Watchdog-internal caller (C1464 §3): the dedicated marker the
    /// watchdog tick uses when it launches a hard-fallback surgery —
    /// never impersonates `human`.
    pub fn watchdog_internal() -> Self {
        Self {
            role: "watchdog".to_string(),
            in_hc: false,
            position: Some("watchdog".to_string()),
            is_subcli: false,
            is_external: false,
        }
    }

    /// Whether this caller must be refused by every rotate verb
    /// (subcli workers and external callers).
    pub fn is_refused(&self) -> bool {
        self.is_subcli || self.is_external
    }

    /// Map a verified caller: host-human -> `human`, seat ->
    /// seat name, else `unknown`. The position is carried in
    /// `position` only — never substituted as the seat name.
    pub fn from_verified(caller: &codinghub_rpc_types::caller::VerifiedCaller) -> Self {
        let role = if caller.is_verified_host_human() {
            "human".to_string()
        } else if let Some(seat) = caller.seat.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            seat.to_string()
        } else {
            "unknown".to_string()
        };
        Self {
            role,
            in_hc: caller.hc_term.is_some(),
            position: caller
                .position
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            is_subcli: caller.is_subcli,
            is_external: caller.is_external,
        }
    }
}

/// Mint a one-time worker nonce (C1480 §2): 16 `/dev/urandom` bytes
/// hex-encoded, with a pid/clock/counter mix as the fallback when
/// urandom is unavailable. The nonce is a lock credential, never a
/// human-readable token, so it carries no spaces or shell syntax.
pub(crate) fn generate_worker_nonce() -> String {
    use std::io::Read;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut buf = [0u8; 16];
    let have_random = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if have_random {
        let mut out = String::with_capacity(buf.len() * 2);
        for b in buf {
            out.push_str(&format!("{b:02x}"));
        }
        return out;
    }
    let mix = (std::process::id() as u64)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (crate::traits::now_ms() as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9)
        ^ seq.wrapping_mul(0x94d0_49bb_1331_11eb);
    format!("{mix:016x}{seq:016x}")
}

/// Serialize a caller credential for `.rotate.lock` (C1480 §2:
/// the `caller` lock field the detached worker acts under).
pub(crate) fn rotate_caller_to_lock_value(caller: &RotateCaller) -> Value {
    serde_json::json!({
        "role": caller.role,
        "inHc": caller.in_hc,
        "position": caller.position,
        "isSubcli": caller.is_subcli,
        "isExternal": caller.is_external,
    })
}

/// Parse a lock-recorded `caller` credential back into a
/// [`RotateCaller`]. Accepts the object written by
/// [`rotate_caller_to_lock_value`] and a legacy bare role string;
/// anything else (or an empty role) is not a credential.
pub(crate) fn rotate_caller_from_lock_value(value: &Value) -> Option<RotateCaller> {
    if let Some(role) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(RotateCaller {
            role: role.to_string(),
            in_hc: false,
            position: None,
            is_subcli: false,
            is_external: false,
        });
    }
    let obj = value.as_object()?;
    // C1484 §3: tolerate the legacy role keys (`name`/`from`) some
    // historical writers used for the caller object; the
    // authoritative written form remains `role`.
    let role = ["role", "name", "from"]
        .iter()
        .find_map(|key| {
            obj.get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })?;
    let flag = |key: &str| obj.get(key).and_then(Value::as_bool).unwrap_or(false);
    Some(RotateCaller {
        role: role.to_string(),
        in_hc: flag("inHc") || flag("in_hc"),
        position: obj
            .get("position")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        is_subcli: flag("isSubcli") || flag("is_subcli"),
        is_external: flag("isExternal") || flag("is_external"),
    })
}

/// Persist the detached-worker credential (C1480 §2) before the
/// spawn: mint a fresh `workerNonce`, merge `{workerNonce, caller}`
/// into `.rotate.lock`, and return the nonce for the
/// `--worker-nonce` argument. C1501 §I.1: the write also removes
/// any residual `workerAdoptedAt` / `workerAdoptedNonce` markers
/// from a previous launch, so the launcher's adoption wait can
/// never mistake a stale marker for this launch's adoption
/// report. A lock-write failure aborts the launch (the caller
/// maps it to its pre-surgery failure path); the worker process
/// is never derived without its credential.
///
/// C1484 §2/§3 discipline: the existing lock is strictly read
/// first ([`lock::strict_read_rotate_lock`]) — a missing, empty,
/// corrupt, or pid/phase-less lock returns `Err` here and nothing
/// is written (above all never a residual lock holding only the
/// nonce + caller); callers must not spawn the worker on `Err`.
/// The write itself replaces the recorded initiator wholesale
/// ([`lock::apply_rotate_lock_caller`]): a later writer wins and
/// every legacy `watchdogInternal`/`origin` marker is cleared, so
/// a human retry after a watchdog launch reads back as human.
pub fn write_worker_credential_to_lock(
    root: &Path,
    role: &str,
    caller: &RotateCaller,
) -> Result<String, codinghub_rpc_types::CoreRpcError> {
    let mut lock = lock::strict_read_rotate_lock(root, role)?;
    let nonce = generate_worker_nonce();
    lock::apply_rotate_lock_caller(&mut lock, caller);
    if let Some(obj) = lock.as_object_mut() {
        // C1501 §I.1: clear the previous launch's adoption markers
        // so only this launch's worker report can satisfy the wait.
        obj.remove("workerAdoptedAt");
        obj.remove("workerAdoptedNonce");
        obj.insert(
            "workerNonce".to_string(),
            Value::String(nonce.clone()),
        );
    }
    lock::write_rotate_lock_value(root, role, &lock)?;
    Ok(nonce)
}

/// CLI failure carrying the JS `failCli` exit code + message.
/// RPC entry points map this to `CoreRpcError` with the same exit
/// code; library callers read `code` directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotateCliError {
    /// JS exit code (2 usage, 3 not-found, 4 permission, 5 conflict,
    /// 6 QC reject, 7 surgery failure).
    pub code: i32,
    /// Human-readable message (JS failCli text, byte-identical).
    pub message: String,
    /// Optional wire error code (C1467 §2: `rotate_in_progress` /
    /// `profile_not_found`); wins over the numeric-code taxonomy
    /// when mapping to `CoreRpcError`.
    pub wire_code: Option<String>,
}

impl std::fmt::Display for RotateCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RotateCliError {}

/// JS `failCli(code,msg)` as a value.
pub fn fail_cli(code: i32, message: impl Into<String>) -> RotateCliError {
    RotateCliError {
        code,
        message: message.into(),
        wire_code: None,
    }
}

/// `failCli` with an explicit wire code (C1467 §2).
pub fn fail_cli_code(
    code: i32,
    wire_code: impl Into<String>,
    message: impl Into<String>,
) -> RotateCliError {
    RotateCliError {
        code,
        message: message.into(),
        wire_code: Some(wire_code.into()),
    }
}

impl From<RotateCliError> for codinghub_rpc_types::CoreRpcError {
    fn from(e: RotateCliError) -> Self {
        // JS exit codes preserved verbatim; wire code names follow
        // the frozen rpc-types taxonomy (explicit wire code wins).
        if let Some(wire) = &e.wire_code {
            return codinghub_rpc_types::CoreRpcError::new(wire.clone(), e.message, e.code);
        }
        let code_str = match e.code {
            2 => codinghub_rpc_types::codes::INVALID_PARAMS,
            3 => codinghub_rpc_types::codes::PROJECT_NOT_FOUND,
            4 => codinghub_rpc_types::codes::ROLE_FORBIDDEN,
            5 | 6 => codinghub_rpc_types::codes::ROTATE_STATE_MISMATCH,
            _ => codinghub_rpc_types::codes::OPS_FAILED,
        };
        codinghub_rpc_types::CoreRpcError::new(code_str, e.message, e.code)
    }
}

// ---------------------------------------------------------------------------
// Permission matrix (rotate.mjs:1645-1677)
// ---------------------------------------------------------------------------

/// M-mode leader may intervene only with these target positions.
pub const LEADER_INTERVENE_TARGETS: &[&str] = &["supervisor", "verifier"];

/// JS `canIntervene` (six-arg name form, rotate.mjs:1645).
pub fn can_intervene(
    from_role: &str,
    _in_hc: bool,
    target_role: &str,
    mode: &str,
    lifecycle: Option<&str>,
    action: &str,
) -> bool {
    if from_role == "human" {
        return true;
    }
    // C1464 §3: the dedicated watchdog-internal host marker may drive
    // exec/force surgeries (the tick's hard-fallback launch path) —
    // it never impersonates `human` and gets no other verb.
    if from_role == "watchdog" {
        return matches!(action, "exec" | "force");
    }
    let self_role = from_role == target_role;
    match action {
        "prepare" | "exec" | "complete" => self_role,
        "force" | "cancel" => {
            mode == "M"
                && from_role == "leader"
                && LEADER_INTERVENE_TARGETS.contains(&target_role)
                && lifecycle == Some("rotating_blocked")
        }
        _ => false,
    }
}

/// JS position-aware `canIntervene` wrapper (rotate.mjs:1663):
/// force/cancel compare positions when supplied, everything else
/// falls back to the name form.
#[allow(clippy::too_many_arguments)]
pub fn can_intervene_with_position(
    from_role: &str,
    in_hc: bool,
    target_role: &str,
    mode: &str,
    lifecycle: Option<&str>,
    action: &str,
    from_position: Option<&str>,
    target_position: Option<&str>,
) -> bool {
    if action != "force" && action != "cancel" {
        return can_intervene(from_role, in_hc, target_role, mode, lifecycle, action);
    }
    let from = from_position.filter(|s| !s.is_empty()).unwrap_or(from_role);
    let target = target_position
        .filter(|s| !s.is_empty())
        .unwrap_or(target_role);
    can_intervene(from, in_hc, target, mode, lifecycle, action)
}

// ---------------------------------------------------------------------------
// Engine catalog helpers (dynamic engines.json; JS `loadEngines` subset
// rotate actually reads)
// ---------------------------------------------------------------------------

/// Engines table (`engines.json` `engines` object values), read
/// dynamically at runtime through `codinghub-engines`
/// (C1448 §4.10: env/data-dir discovery first, bundled copy as
/// the loader's own fallback) instead of a compile-time snapshot.
pub fn bundled_engines() -> serde_json::Map<String, Value> {
    // C1464 §9: corrupt on-disk engines.json errors, never falls back.
    if let Err(e) = crate::seat_env::try_load_engine_specs() {
        panic!("engines.json corrupt: {e}");
    }
    let raw: Value = match codinghub_engines::load_raw_engines_json(None, None, None) {
        Ok((value, _)) => value,
        Err(_) => {
            serde_json::from_str(codinghub_engines::BUNDLED_ENGINES_JSON)
                .unwrap_or(Value::Null)
        }
    };
    raw.get("engines")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// JS `loadEngines().engines[id]?.seat === true` ids, registry order.
pub fn engine_seat_ids() -> Vec<String> {
    bundled_engines()
        .iter()
        .filter(|(_, spec)| spec.get("seat") == Some(&Value::Bool(true)))
        .map(|(id, _)| id.clone())
        .collect()
}

/// JS `cliEngineChoices()` (rotate.mjs:4423).
pub fn cli_engine_choices() -> Vec<String> {
    engine_seat_ids()
}

/// JS `panelDeleteAgents()` (rotate.mjs:4431): seat engines as a set,
/// with `agy` also mapped to `antigravity`.
pub fn panel_delete_agents() -> HashSet<String> {
    let mut agents: HashSet<String> = engine_seat_ids().into_iter().collect();
    if agents.contains("agy") {
        agents.insert("antigravity".to_string());
    }
    agents
}

/// JS `normalizeEngineForProfileMatch` (rotate.mjs:4578).
pub fn normalize_engine_for_profile_match(value: &str) -> String {
    let s = value.trim().to_lowercase();
    if s == "antigravity" {
        "agy".to_string()
    } else {
        s
    }
}

/// All session flags across the catalog plus JS
/// `FALLBACK_SESSION_FLAGS` (engines.mjs `getAllSessionFlags`).
pub fn all_session_flags() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |f: &str| {
        if !f.is_empty() && seen.insert(f.to_string()) {
            out.push(f.to_string());
        }
    };
    for spec in bundled_engines().values() {
        if let Some(sa) = spec.get("sessionArg") {
            let kind = sa.get("kind").and_then(Value::as_str).unwrap_or("");
            let flag = sa.get("flag").and_then(Value::as_str).unwrap_or("");
            if kind == "flag" || !flag.is_empty() {
                push(flag);
                if let Some(aliases) = sa.get("aliases").and_then(Value::as_array) {
                    for a in aliases {
                        if let Some(s) = a.as_str() {
                            push(s);
                        }
                    }
                }
            }
        }
    }
    for f in [
        "--conversation",
        "--resume",
        "--session",
        "--session-id",
        "-S",
        "-r",
        "-s",
    ] {
        push(f);
    }
    out
}

/// Sorted unique set helper for tests/callers.
pub fn string_set(items: &[String]) -> BTreeSet<String> {
    items.iter().cloned().collect()
}
