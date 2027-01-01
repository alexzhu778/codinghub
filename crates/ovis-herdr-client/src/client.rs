//! Herdr JSON-RPC client, streaming event subscriber, layout/worktree/pane helpers,
//! and injectable transport abstraction.
//!
//! Ported from `server/herdr/client.ts`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};

use ovis_herdr_core_proto::{
    EnvMap, LineReader, Platform, live_sessions_refused, posix_join, same_socket_with_cwd,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

// ============================================================================
// Constants
// ============================================================================

/// Default RPC timeout when `OVIS_HC_MACHINE` is not set (10 seconds).
pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;
/// Default RPC timeout when `OVIS_HC_MACHINE` is set (30 seconds).
pub const HC_MACHINE_DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// `agent.prompt` timeout: past the herdr-core adapter's 30 s send timeout.
pub const PROMPT_TIMEOUT_MS: u64 = 35_000;
/// `git worktree add` / `remove` timeout (60 seconds).
pub const WORKTREE_GIT_TIMEOUT_MS: u64 = 60_000;
/// Duration to hold passing focus after a refocused same-tab move (5 seconds).
pub const PASSING_FOCUS_MS: u64 = 5_000;
/// Maximum line length for large-reply methods (`pane.read`, `pane.selection.read`, `session.snapshot`).
pub const LARGE_REPLY_BYTES: usize = 64 * 1024 * 1024;
/// Maximum line length for all other replies and event stream frames.
pub const LINE_BYTES: usize = 16 * 1024 * 1024;
/// Default timeout for `herdr_may_listen` probe (1 second).
pub const MAY_LISTEN_TIMEOUT_MS: u64 = 1_000;

/// Returns the default RPC timeout for the given environment.
#[must_use]
pub fn default_timeout_ms(env: &EnvMap) -> u64 {
    if env.get("OVIS_HC_MACHINE").is_some_and(|v| !v.is_empty()) {
        HC_MACHINE_DEFAULT_TIMEOUT_MS
    } else {
        DEFAULT_TIMEOUT_MS
    }
}

/// Returns the maximum reply line byte limit for `method`.
#[must_use]
pub fn reply_line_limit(method: &str) -> usize {
    if matches!(
        method,
        "pane.read" | "pane.selection.read" | "session.snapshot"
    ) {
        LARGE_REPLY_BYTES
    } else {
        LINE_BYTES
    }
}

// ============================================================================
// Socket path & live-herdr protection
// ============================================================================

/// Returns herdr's default socket path: `~/.config/herdr/herdr.sock` on Unix,
/// `%APPDATA%\herdr\herdr.sock` on Windows, or `HERDR_SOCKET` when set and non-empty.
#[must_use]
pub fn herdr_socket_path(env: &EnvMap, platform: Platform) -> String {
    if let Some(sock) = env.get("HERDR_SOCKET")
        && !sock.is_empty()
    {
        return sock.clone();
    }
    if platform.is_win32() {
        let appdata = env.get("APPDATA").map(String::as_str).unwrap_or("");
        return format!(r"{appdata}\herdr\herdr.sock");
    }
    let home = env.get("HOME").map(String::as_str).unwrap_or("");
    format!("{home}/.config/herdr/herdr.sock")
}

fn join_platform(platform: Platform, parts: &[&str]) -> String {
    if platform.is_win32() {
        let mut out = String::new();
        for part in parts {
            if part.is_empty() {
                continue;
            }
            if !out.is_empty() && !out.ends_with('\\') && !out.ends_with('/') {
                out.push('\\');
            }
            out.push_str(part);
        }
        out
    } else {
        posix_join(parts)
    }
}

/// Refuses connecting to the user's own default herdr socket when `HERDR_TEST_SESSION`
/// is set and live sessions are not explicitly allowed.
pub fn refuse_live_herdr(
    socket_path: &str,
    env: &EnvMap,
    os_homedir: Option<&str>,
    platform: Platform,
    cwd: &str,
) -> Result<(), HerdrError> {
    if !live_sessions_refused(env) {
        return Ok(());
    }
    let mut homes: Vec<&str> = Vec::new();
    if let Some(h) = env.get("HOME")
        && !h.is_empty()
    {
        homes.push(h.as_str());
    }
    if let Some(h) = os_homedir
        && !h.is_empty()
        && !homes.contains(&h)
    {
        homes.push(h);
    }

    let config = env
        .get("OVIS_TEST_USER_XDG_CONFIG_HOME")
        .or_else(|| env.get("XDG_CONFIG_HOME"));

    let mut defaults: Vec<String> = Vec::new();
    for home in homes {
        let candidate = join_platform(platform, &[home, ".config", "herdr", "herdr.sock"]);
        defaults.push(same_socket_with_cwd(&candidate, platform, cwd));
    }
    if let Some(cfg) = config
        && !cfg.is_empty()
    {
        let candidate = join_platform(platform, &[cfg, "herdr", "herdr.sock"]);
        defaults.push(same_socket_with_cwd(&candidate, platform, cwd));
    }
    if platform.is_win32()
        && let Some(appdata) = env.get("APPDATA")
        && !appdata.is_empty()
    {
        let candidate = format!(r"{appdata}\herdr\herdr.sock");
        defaults.push(same_socket_with_cwd(&candidate, platform, cwd));
    }

    let target = same_socket_with_cwd(socket_path, platform, cwd);
    if defaults.iter().any(|d| d == &target) {
        let session = env
            .get("HERDR_TEST_SESSION")
            .map(String::as_str)
            .unwrap_or("");
        return Err(HerdrError::new(
            "live_herdr_refused",
            format!(
                "HERDR_TEST_SESSION={session} is set, but this call would reach the user's own herdr at {socket_path}: import scripts/test-herdr.ts for its effect (import \"./test-herdr.ts\"), or set OVIS_ALLOW_LIVE_HERDR=1"
            ),
        ));
    }
    Ok(())
}

/// Resolves a socket path to its connect address after live-herdr guard and optional socket check.
/// On Windows, prefixes `\\.\pipe\` unless already prefixed.
pub fn socket_address_with(
    socket_path: &str,
    env: &EnvMap,
    os_homedir: Option<&str>,
    platform: Platform,
    cwd: &str,
    socket_check: Option<&dyn Fn(&str) -> String>,
) -> Result<String, HerdrError> {
    refuse_live_herdr(socket_path, env, os_homedir, platform, cwd)?;
    let checked = match socket_check {
        Some(check) => check(socket_path),
        None => socket_path.to_owned(),
    };
    if platform.is_win32() && !checked.starts_with(r"\\.\pipe\") {
        Ok(format!(r"\\.\pipe\{checked}"))
    } else {
        Ok(checked)
    }
}

/// Whether `terminal attach` is supported: explicit boolean `direct_terminal_attach` capability,
/// otherwise `true` on Unix and `false` on Windows.
#[must_use]
pub fn terminal_attach_supported(
    capabilities: Option<&Map<String, Value>>,
    platform: Platform,
) -> bool {
    if let Some(declared) = capabilities
        .and_then(|c| c.get("direct_terminal_attach"))
        .and_then(Value::as_bool)
    {
        return declared;
    }
    !platform.is_win32()
}

/// Returns `true` when `HERDR_RPC_COUNT=1` is set in `env`.
#[must_use]
pub fn herdr_rpc_count_requested(env: &EnvMap) -> bool {
    env.get("HERDR_RPC_COUNT").map(String::as_str) == Some("1")
}

/// Returns whether `code` is a known transport failure code (matching `connection-diagnostics.ts`).
#[must_use]
pub fn transport_failure_code(code: &str) -> Option<&'static str> {
    match code {
        "timeout" => Some("timeout"),
        "connect_failed" => Some("connect_failed"),
        "socket_error" => Some("socket_error"),
        "closed" => Some("closed"),
        "bad_frame" => Some("bad_frame"),
        "server_unavailable" => Some("server_unavailable"),
        _ => None,
    }
}

// ============================================================================
// HerdrError & fault helpers
// ============================================================================

/// Error returned by herdr client RPCs, streaming subscriptions, and bridge refusals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HerdrError {
    pub code: String,
    pub message: String,
    pub from_reply: bool,
    pub failed_call: bool,
    pub outcome: Option<String>,
}

impl HerdrError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            from_reply: false,
            failed_call: false,
            outcome: None,
        }
    }

    #[must_use]
    pub fn with_flags(
        code: impl Into<String>,
        message: impl Into<String>,
        from_reply: bool,
        failed_call: bool,
        outcome: Option<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            from_reply,
            failed_call,
            outcome,
        }
    }

    pub fn mark_failed_call(&mut self) {
        self.failed_call = true;
    }

    /// Returns the enumerable JSON representation matching JS `JSON.stringify(new HerdrError(...))`
    /// (`{ "code": ..., "name": "HerdrError" }`), omitting non-enumerable `fromReply`, `failedCall`, `outcome`.
    #[must_use]
    pub fn to_enumerable_json(&self) -> Value {
        json!({
            "code": self.code,
            "name": "HerdrError",
        })
    }
}

impl fmt::Display for HerdrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for HerdrError {}

/// Rendered code/message pair returned by [`herdr_fault`] and [`fault_of`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureViewOutput {
    pub code: String,
    pub message: String,
}

/// Applies `view` only when `error.failed_call` is true; otherwise returns `error`'s own code and message.
#[must_use]
pub fn herdr_fault(
    error: &HerdrError,
    view: Option<&dyn Fn(&HerdrError) -> FailureViewOutput>,
) -> FailureViewOutput {
    if let Some(v) = view
        && error.failed_call
    {
        return v(error);
    }
    FailureViewOutput {
        code: error.code.clone(),
        message: error.message.clone(),
    }
}

/// Maps either a [`HerdrError`] (`Ok`) or an arbitrary error message (`Err`) through an optional failure view.
#[must_use]
pub fn fault_of(
    error: Result<&HerdrError, &str>,
    code: &str,
    view: Option<&dyn Fn(&HerdrError) -> FailureViewOutput>,
) -> FailureViewOutput {
    match error {
        Ok(herdr_err) => herdr_fault(herdr_err, view),
        Err(other_msg) => {
            let message = match view {
                Some(v) => v(&HerdrError::new(code, "")).message,
                None => other_msg.to_owned(),
            };
            FailureViewOutput {
                code: code.to_owned(),
                message,
            }
        }
    }
}

// ============================================================================
// Wire reply validation
// ============================================================================

/// Parsed JSON-RPC reply payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Reply {
    Result { result: Value },
    Error { error: ReplyError },
}

/// Error object inside a JSON-RPC reply envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyError {
    pub code: String,
    pub message: String,
}

/// Whether `reply_id` matches herdr 0.9.0 / 0.9.1's error addressing (`""` or `<id>:sub:...`).
#[must_use]
pub fn is_older_herdr_error_id(reply_id: Option<&Value>, id: &str) -> bool {
    match reply_id.and_then(Value::as_str) {
        Some("") => true,
        Some(s) => s.starts_with(&format!("{id}:sub:")),
        None => false,
    }
}

/// Validates a parsed JSON reply frame against request `id`.
///
/// Returns `Ok(Reply)` on a valid envelope, or `Err(reason)` with the exact reason string
/// used in `bad_frame` messages.
pub fn read_reply(frame: &Value, id: &str) -> Result<Reply, &'static str> {
    let Some(obj) = frame.as_object() else {
        return Err("not an object");
    };
    let has_result = obj.contains_key("result");
    let has_error = obj.contains_key("error");
    let id_matches = obj.get("id").and_then(Value::as_str) == Some(id);
    if !(id_matches || (has_error && !has_result && is_older_herdr_error_id(obj.get("id"), id))) {
        return Err("reply to another request");
    }
    if has_result == has_error {
        return Err(if has_result {
            "both result and error"
        } else {
            "neither result nor error"
        });
    }
    if has_result {
        return Ok(Reply::Result {
            result: obj.get("result").cloned().unwrap_or(Value::Null),
        });
    }
    let Some(err_obj) = obj.get("error").and_then(Value::as_object) else {
        return Err("malformed error");
    };
    let (Some(code), Some(message)) = (
        err_obj.get("code").and_then(Value::as_str),
        err_obj.get("message").and_then(Value::as_str),
    ) else {
        return Err("malformed error");
    };
    Ok(Reply::Error {
        error: ReplyError {
            code: code.to_owned(),
            message: message.to_owned(),
        },
    })
}

// ============================================================================
// stripVTControlCharacters (Node.js / Bun `node:util` parity)
// ============================================================================

/// Strips VT/ANSI control sequences using the exact grammar of Node.js / Bun
/// `util.stripVTControlCharacters`.
#[must_use]
pub fn strip_vt_control_characters(input: &str) -> String {
    if !input.contains('\u{001B}') && !input.contains('\u{009B}') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        let start_len = if bytes[i] == 0x1B {
            Some(1)
        } else if bytes[i] == 0xC2 && i + 1 < bytes.len() && bytes[i + 1] == 0x9B {
            Some(2)
        } else {
            None
        };

        if let Some(prefix_len) = start_len
            && let Some(end) = match_ansi_sequence(bytes, i + prefix_len)
        {
            i = end;
            continue;
        }

        // Advance one UTF-8 scalar value.
        let ch_len = input[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&input[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn is_ansi_intro_punct(b: u8) -> bool {
    matches!(b, b'[' | b']' | b'(' | b')' | b'#' | b';' | b'?')
}

fn is_osc_param_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'/' | b'#' | b'&' | b'.' | b':' | b'=' | b'?' | b'%' | b'@' | b'~' | b'_'
        )
}

fn is_csi_final(b: u8) -> bool {
    b.is_ascii_digit()
        || matches!(
            b,
            b'A'..=b'P'
                | b'R'..=b'T'
                | b'Z'
                | b'c'
                | b'f'..=b'n'
                | b'q'..=b'u'
                | b'y'
                | b'='
                | b'>'
                | b'<'
                | b'~'
        )
}

/// Matches `[[\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z\d\/#&.:=?%@~_]+)*|[a-zA-Z\d]+(?:;[-a-zA-Z\d\/#&.:=?%@~_]*)*)?\u0007)|(?:(?:\d{1,4}(?:;\d{0,4})*)?[\dA-PR-TZcf-nq-uy=><~]))`
/// starting at `pos` (just after `\x1B` or `\u009B`), returning the end byte index on match.
fn match_ansi_sequence(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut p = pos;
    while p < bytes.len() && is_ansi_intro_punct(bytes[p]) {
        p += 1;
    }
    // Alternative 1 (OSC-like ending with BEL 0x07) — tried first, matching JS regex alternation.
    // Note: `[[\]()#;?]*` is greedy, so if backtracking into intro punct is ever needed for `;`,
    // try from the furthest `p` down to `pos`.
    let max_p = p;
    for cur in (pos..=max_p).rev() {
        if let Some(end) = match_osc_alt(bytes, cur) {
            return Some(end);
        }
        if let Some(end) = match_csi_alt(bytes, cur) {
            return Some(end);
        }
    }
    None
}

fn match_osc_alt(bytes: &[u8], start: usize) -> Option<usize> {
    if start >= bytes.len() {
        return None;
    }
    // Empty optional body followed by BEL
    if bytes[start] == 0x07 {
        return Some(start + 1);
    }
    // Branch A: `(?:;[-a-zA-Z\d\/#&.:=?%@~_]+)*\x07`
    if bytes[start] == b';' {
        let mut p = start;
        while p < bytes.len() && bytes[p] == b';' {
            p += 1;
            let seg_start = p;
            while p < bytes.len() && is_osc_param_char(bytes[p]) {
                p += 1;
            }
            if p == seg_start {
                return None;
            }
        }
        if p < bytes.len() && bytes[p] == 0x07 {
            return Some(p + 1);
        }
        return None;
    }
    // Branch B: `[a-zA-Z\d]+(?:;[-a-zA-Z\d\/#&.:=?%@~_]*)*\x07`
    if bytes[start].is_ascii_alphanumeric() {
        let mut p = start;
        while p < bytes.len() && bytes[p].is_ascii_alphanumeric() {
            p += 1;
        }
        while p < bytes.len() && bytes[p] == b';' {
            p += 1;
            while p < bytes.len() && is_osc_param_char(bytes[p]) {
                p += 1;
            }
        }
        if p < bytes.len() && bytes[p] == 0x07 {
            return Some(p + 1);
        }
    }
    None
}

fn match_csi_alt(bytes: &[u8], start: usize) -> Option<usize> {
    if start >= bytes.len() {
        return None;
    }
    // Greedy: try `(?:\d{1,4}(?:;\d{0,4})*)` first, then backtrack if needed.
    // Because `\d` is also in `is_csi_final`, we record candidate prefix end positions.
    let mut prefix_ends: Vec<usize> = Vec::new();
    prefix_ends.push(start);

    // First group: 1..=4 digits
    let mut d1 = 0usize;
    while d1 < 4 && start + d1 < bytes.len() && bytes[start + d1].is_ascii_digit() {
        d1 += 1;
        prefix_ends.push(start + d1);
    }
    if d1 > 0 {
        let mut p = start + d1;
        // Repeated `(?:;\d{0,4})*`
        while p < bytes.len() && bytes[p] == b';' {
            p += 1;
            prefix_ends.push(p);
            let mut d = 0usize;
            while d < 4 && p < bytes.len() && bytes[p].is_ascii_digit() {
                p += 1;
                d += 1;
                prefix_ends.push(p);
            }
        }
    }

    for &end in prefix_ends.iter().rev() {
        if end < bytes.len() && is_csi_final(bytes[end]) {
            return Some(end + 1);
        }
    }
    None
}

// ============================================================================
// Data types matching `shared/herdr-api.generated.ts`, `shared/protocol.ts`,
// `shared/machines.ts`, `shared/find.ts`, `shared/pane-layout.ts`, `worktree-info.ts`
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrCoreLayout {
    pub rename: bool,
    pub split: bool,
    #[serde(rename = "move")]
    pub move_: bool,
    pub arrange: bool,
    pub worktrees: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrIdentity {
    pub version: String,
    pub protocol: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_attach: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_mirror: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<HerdrCoreLayout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_screen: Option<bool>,
}

/// Extracts `herdr-core` runtime identity fields from ping `capabilities`,
/// matching `server/runtime/capabilities.ts:runtimeIdentity`.
#[must_use]
pub fn runtime_identity(
    capabilities: Option<&Map<String, Value>>,
) -> (Option<String>, Option<HerdrCoreLayout>, Option<bool>) {
    let Some(said) = capabilities else {
        return (None, None, None);
    };
    if said.get("runtime").and_then(Value::as_str) != Some("herdr-core") {
        return (None, None, None);
    }
    let offered = said.get("layout").and_then(Value::as_object);
    let yes = |key: &str| offered.and_then(|o| o.get(key)) == Some(&Value::Bool(true));
    let layout = HerdrCoreLayout {
        rename: yes("rename"),
        split: yes("split"),
        move_: yes("move"),
        arrange: yes("arrange"),
        worktrees: yes("worktrees"),
    };
    let restore_screen = if said.get("restore_screen") == Some(&Value::Bool(true)) {
        Some(true)
    } else {
        None
    };
    (Some("herdr-core".to_owned()), Some(layout), restore_screen)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneScrollInfo {
    pub max_offset_from_bottom: i64,
    pub offset_from_bottom: i64,
    pub viewport_rows: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneTextPoint {
    pub row: i64,
    pub col: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLayoutRect {
    pub height: i64,
    pub width: i64,
    pub x: i64,
    pub y: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLayoutPane {
    pub focused: bool,
    pub pane_id: String,
    pub rect: PaneLayoutRect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneLayoutSplit {
    pub direction: String,
    pub id: String,
    pub ratio: f64,
    pub rect: PaneLayoutRect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneLayoutSnapshot {
    pub area: PaneLayoutRect,
    pub focused_pane_id: String,
    pub panes: Vec<PaneLayoutPane>,
    #[serde(default)]
    pub splits: Vec<PaneLayoutSplit>,
    pub tab_id: String,
    pub workspace_id: String,
    pub zoomed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneInfo {
    pub pane_id: String,
    pub tab_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub terminal_id: String,
    #[serde(default)]
    pub agent_status: String,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub scroll: Option<PaneScrollInfo>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabInfo {
    pub tab_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub pane_count: u64,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub agent_status: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub workspace_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub active_tab_id: String,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub agent_status: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub pane_id: String,
    pub tab_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub terminal_id: String,
    #[serde(default)]
    pub agent_status: String,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    #[serde(default)]
    pub agents: Vec<AgentInfo>,
    #[serde(default)]
    pub focused_pane_id: Option<String>,
    #[serde(default)]
    pub focused_tab_id: Option<String>,
    #[serde(default)]
    pub focused_workspace_id: Option<String>,
    #[serde(default)]
    pub layouts: Vec<PaneLayoutSnapshot>,
    #[serde(default)]
    pub panes: Vec<PaneInfo>,
    #[serde(default)]
    pub protocol: u64,
    #[serde(default)]
    pub tabs: Vec<TabInfo>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub workspaces: Vec<WorkspaceInfo>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentManifestInfo {
    pub agent: String,
    pub source: String,
    pub source_kind: String,
    #[serde(default)]
    pub local_override_shadowing_remote: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstalledPluginInfo {
    pub plugin_id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginActionInfo {
    pub plugin_id: String,
    pub action_id: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub contexts: Option<Vec<String>>,
    pub command: Vec<String>,
    #[serde(default)]
    pub platforms: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PluginInvocationContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused_pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused_pane_cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused_pane_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused_pane_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invocation_source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandLog {
    pub log_id: String,
    pub plugin_id: String,
    #[serde(default)]
    pub action_id: Option<String>,
    pub status: String,
    #[serde(default)]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub stdout: Option<String>,
    #[serde(default)]
    pub stderr: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceCreateOptions {
    pub cwd: Option<String>,
    pub label: Option<String>,
    pub env: Option<BTreeMap<String, String>>,
    pub move_: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceCreateResult {
    #[serde(rename = "type")]
    pub kind: String,
    pub workspace: WorkspaceInfo,
    pub tab: TabInfo,
    pub root_pane: PaneInfo,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabCreateOptions {
    pub workspace_id: String,
    pub cwd: Option<String>,
    pub label: Option<String>,
    pub env: Option<BTreeMap<String, String>>,
    pub move_: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabCreateResult {
    #[serde(rename = "type")]
    pub kind: String,
    pub tab: TabInfo,
    pub root_pane: PaneInfo,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabMoveResult {
    #[serde(rename = "type")]
    pub kind: String,
    pub tabs: Vec<TabInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneMoveToNewTabResult {
    pub pane: PaneInfo,
    #[serde(default)]
    pub closed_tab_id: Option<String>,
    #[serde(default)]
    pub closed_workspace_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDoor {
    pub socket: String,
    pub token_file: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserDoor {
    pub url: String,
    pub token_file: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStartOptions {
    pub name: String,
    pub kind: String,
    pub pane_id: String,
    pub args: Option<Vec<String>>,
    pub timeout_ms: Option<u64>,
    pub program: Option<String>,
    pub agent_program: Option<String>,
    pub tool_door: Option<ToolDoor>,
    pub browser_door: Option<BrowserDoor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub path: String,
    pub branch: Option<String>,
    pub label: String,
    pub is_linked_worktree: bool,
    pub is_bare: bool,
    pub is_detached: bool,
    pub is_prunable: bool,
    pub open_workspace_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeSourceInfo {
    pub repo_key: String,
    pub repo_name: String,
    pub repo_root: String,
    pub source_checkout_path: String,
    pub source_workspace_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorktreeOpenResult {
    #[serde(rename = "type")]
    pub kind: String,
    pub workspace: WorkspaceInfo,
    pub tab: TabInfo,
    pub root_pane: PaneInfo,
    pub worktree: WorktreeInfo,
    #[serde(default)]
    pub already_open: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRemoveResult {
    #[serde(rename = "type")]
    pub kind: String,
    pub workspace_id: String,
    pub path: String,
    pub forced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeListResult {
    pub source: WorktreeSourceInfo,
    pub worktrees: Vec<WorktreeInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorktreeRemoveExpected {
    pub expected_checkout: Option<String>,
    pub expected_git_id: Option<String>,
    pub expected_core: Option<String>,
    pub expected_repo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeExpectation {
    pub expected_core: String,
    pub expected_repo: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeCreateOptions {
    pub workspace_id: String,
    pub branch: String,
    pub base: Option<String>,
    pub label: Option<String>,
    pub path: Option<String>,
    pub expected: Option<WorktreeExpectation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeOpenOptions {
    pub workspace_id: String,
    pub path: Option<String>,
    pub branch: Option<String>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneReadOptions {
    pub pane_id: String,
    pub source: Option<String>,
    pub format: Option<String>,
    pub lines: Option<u32>,
    pub strip_ansi: Option<bool>,
    pub timeout_ms: Option<u64>,
}

impl PaneReadOptions {
    #[must_use]
    pub fn new(pane_id: impl Into<String>) -> Self {
        Self {
            pane_id: pane_id.into(),
            source: None,
            format: None,
            lines: None,
            strip_ansi: None,
            timeout_ms: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneReadResult {
    pub format: String,
    pub pane_id: String,
    #[serde(default)]
    pub revision: u64,
    pub source: String,
    #[serde(default)]
    pub tab_id: String,
    pub text: String,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneFindMatch {
    pub start: PaneTextPoint,
    pub end: PaneTextPoint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneFindRequest {
    pub pane_id: String,
    pub query: String,
    pub direction: String,
    #[serde(default)]
    pub jump: Option<bool>,
    #[serde(default)]
    pub previous: Option<PaneFindMatch>,
    #[serde(default)]
    pub content_revision: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneFindResponse {
    pub total: usize,
    pub current: Option<usize>,
    pub match_: Option<PaneFindMatch>,
    pub content_revision: u64,
    pub matches: Vec<PaneFindMatch>,
    pub scroll: Option<PaneScrollInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneProcessInfoProcess {
    #[serde(default)]
    pub argv: Option<Vec<String>>,
    #[serde(default)]
    pub argv0: Option<String>,
    #[serde(default)]
    pub cmdline: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    pub name: String,
    pub pid: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneProcessInfo {
    #[serde(default)]
    pub foreground_process_group_id: Option<u64>,
    #[serde(default)]
    pub foreground_processes: Vec<PaneProcessInfoProcess>,
    pub pane_id: String,
    #[serde(default)]
    pub shell_pid: Option<u64>,
    #[serde(default)]
    pub tty: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneLayoutOutcome {
    pub changed: bool,
    #[serde(default)]
    pub reason: Option<String>,
    pub focused_pane_id: String,
    pub layout: PaneLayoutSnapshot,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneZoomResult {
    pub changed: bool,
    #[serde(default)]
    pub reason: Option<String>,
    pub focused_pane_id: String,
    pub layout: PaneLayoutSnapshot,
    pub zoomed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneSwapResult {
    pub changed: bool,
    #[serde(default)]
    pub reason: Option<String>,
    pub focused_pane_id: String,
    pub layout: PaneLayoutSnapshot,
    #[serde(default)]
    pub target_pane_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneMoveBesideResult {
    pub changed: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HerdrSubscription {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl HerdrSubscription {
    #[must_use]
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            pane_id: None,
            extra: Map::new(),
        }
    }

    #[must_use]
    pub fn for_pane(kind: impl Into<String>, pane_id: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            pane_id: Some(pane_id.into()),
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventFrame {
    pub event: Option<String>,
    pub data: Option<Map<String, Value>>,
}

/// Computes the top row of the viewport in scrollback coordinates.
#[must_use]
pub fn viewport_top(scroll: Option<&PaneScrollInfo>) -> Option<i64> {
    scroll.map(|s| s.max_offset_from_bottom - s.offset_from_bottom)
}

// ============================================================================
// Injectable Transport Abstraction
// ============================================================================

/// Error returned when a transport fails to establish a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectError {
    pub message: String,
    pub errno_code: Option<String>,
}

impl ConnectError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            errno_code: None,
        }
    }

    #[must_use]
    pub fn with_errno(message: impl Into<String>, errno_code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            errno_code: Some(errno_code.into()),
        }
    }
}

/// Result of writing bytes to a [`HerdrSocket`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// Accepted `n` bytes (may be partial, including `0` for backpressure).
    Written(usize),
    /// Socket is closed (equivalent to Bun's `-1`).
    Closed,
    /// Socket error during write.
    Error(String),
}

/// Result of reading one chunk from a [`HerdrSocket`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    /// Received raw bytes.
    Data(Vec<u8>),
    /// Peer closed the connection cleanly.
    Closed,
    /// Read timed out after the caller's deadline.
    Timeout,
    /// Socket error during read.
    Error(String),
}

/// A single open connection to a herdr server.
pub trait HerdrSocket: Send {
    fn write(&mut self, data: &[u8]) -> WriteOutcome;
    fn read_chunk(&mut self, timeout_ms: u64) -> ReadOutcome;
    fn close(&mut self);
}

/// Injectable transport factory for [`HerdrClient`].
pub trait HerdrTransport: Send + Sync {
    fn connect(&self, address: &str) -> Result<Box<dyn HerdrSocket>, ConnectError>;
}

// ============================================================================
// In-Memory Mock Transport
// ============================================================================

/// Handler callback invoked when a complete newline-terminated request arrives on a
/// [`MockHerdrSocket`], returning scripted [`ReadOutcome`] responses.
pub type MockRequestResponder =
    Arc<dyn Fn(&str, &Value) -> Vec<ReadOutcome> + Send + Sync + 'static>;

/// Scripted behavior for one connection accepted by [`MockHerdrTransport`].
pub enum MockConnectionScript {
    /// Fail `connect` with this error.
    ConnectError(ConnectError),
    /// Open a socket that scripts writes and reads.
    Socket {
        /// Optional cap on bytes accepted per `write` call (to test partial writes / drain).
        max_write_chunk: Option<usize>,
        /// Optional scripted `WriteOutcome` overrides popped on each `write` call.
        write_overrides: VecDeque<WriteOutcome>,
        /// Pre-queued read outcomes (delivered before any responder outputs).
        reads: VecDeque<ReadOutcome>,
        /// Optional dynamic responder called once a `\n`-terminated JSON request is received.
        responder: Option<MockRequestResponder>,
    },
}

impl MockConnectionScript {
    /// Creates a socket that responds to the incoming JSON-RPC request via `f`.
    pub fn responder<F>(f: F) -> Self
    where
        F: Fn(&str, &Value) -> Vec<ReadOutcome> + Send + Sync + 'static,
    {
        Self::Socket {
            max_write_chunk: None,
            write_overrides: VecDeque::new(),
            reads: VecDeque::new(),
            responder: Some(Arc::new(f)),
        }
    }

    /// Creates a socket that replies with `{"id": <req_id>, "result": <value>}\n`.
    #[must_use]
    pub fn json_result(value: Value) -> Self {
        Self::responder(move |id, _req| {
            let line = format!("{}\n", json!({ "id": id, "result": value }));
            vec![ReadOutcome::Data(line.into_bytes())]
        })
    }

    /// Creates a socket that replies with `{"id": <req_id>, "error": {"code": code, "message": message}}\n`.
    #[must_use]
    pub fn json_error(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        let message = message.into();
        Self::responder(move |id, _req| {
            let line = format!(
                "{}\n",
                json!({ "id": id, "error": { "code": code, "message": message } })
            );
            vec![ReadOutcome::Data(line.into_bytes())]
        })
    }

    /// Creates a socket that emits raw read outcomes regardless of the request.
    #[must_use]
    pub fn raw_reads(reads: Vec<ReadOutcome>) -> Self {
        Self::Socket {
            max_write_chunk: None,
            write_overrides: VecDeque::new(),
            reads: reads.into(),
            responder: None,
        }
    }
}

/// Recorded outbound request captured by [`MockHerdrTransport`].
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedRequest {
    pub address: String,
    pub raw_bytes: Vec<u8>,
    pub json: Option<Value>,
}

struct MockTransportState {
    scripts: VecDeque<MockConnectionScript>,
    default_responder: Option<MockRequestResponder>,
    connected_addresses: Vec<String>,
    recorded_requests: Vec<RecordedRequest>,
    closed_connections: usize,
}

/// Deterministic in-memory [`HerdrTransport`] for offline unit tests and differential testing.
#[derive(Clone)]
pub struct MockHerdrTransport {
    state: Arc<Mutex<MockTransportState>>,
}

impl Default for MockHerdrTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl MockHerdrTransport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockTransportState {
                scripts: VecDeque::new(),
                default_responder: None,
                connected_addresses: Vec::new(),
                recorded_requests: Vec::new(),
                closed_connections: 0,
            })),
        }
    }

    pub fn push_script(&self, script: MockConnectionScript) {
        if let Ok(mut guard) = self.state.lock() {
            guard.scripts.push_back(script);
        }
    }

    pub fn set_default_responder<F>(&self, f: F)
    where
        F: Fn(&str, &Value) -> Vec<ReadOutcome> + Send + Sync + 'static,
    {
        if let Ok(mut guard) = self.state.lock() {
            guard.default_responder = Some(Arc::new(f));
        }
    }

    #[must_use]
    pub fn connected_addresses(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|g| g.connected_addresses.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn recorded_requests(&self) -> Vec<RecordedRequest> {
        self.state
            .lock()
            .map(|g| g.recorded_requests.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn closed_connections(&self) -> usize {
        self.state.lock().map(|g| g.closed_connections).unwrap_or(0)
    }
}

struct MockHerdrSocket {
    address: String,
    state: Arc<Mutex<MockTransportState>>,
    max_write_chunk: Option<usize>,
    write_overrides: VecDeque<WriteOutcome>,
    reads: VecDeque<ReadOutcome>,
    responder: Option<MockRequestResponder>,
    write_buf: Vec<u8>,
    responded: bool,
    closed: bool,
}

impl HerdrSocket for MockHerdrSocket {
    fn write(&mut self, data: &[u8]) -> WriteOutcome {
        if self.closed {
            return WriteOutcome::Closed;
        }
        if let Some(override_outcome) = self.write_overrides.pop_front() {
            if let WriteOutcome::Written(n) = override_outcome {
                let take = n.min(data.len());
                self.write_buf.extend_from_slice(&data[..take]);
                self.maybe_trigger_responder();
                return WriteOutcome::Written(take);
            }
            return override_outcome;
        }
        let take = match self.max_write_chunk {
            Some(cap) => cap.min(data.len()),
            None => data.len(),
        };
        self.write_buf.extend_from_slice(&data[..take]);
        self.maybe_trigger_responder();
        WriteOutcome::Written(take)
    }

    fn read_chunk(&mut self, _timeout_ms: u64) -> ReadOutcome {
        if self.closed {
            return ReadOutcome::Closed;
        }
        self.reads.pop_front().unwrap_or(ReadOutcome::Closed)
    }

    fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            if let Ok(mut guard) = self.state.lock() {
                guard.closed_connections += 1;
            }
        }
    }
}

impl MockHerdrSocket {
    fn maybe_trigger_responder(&mut self) {
        if self.responded {
            return;
        }
        let Some(nl) = self.write_buf.iter().position(|&b| b == b'\n') else {
            return;
        };
        self.responded = true;
        let raw = self.write_buf[..nl].to_vec();
        let parsed = serde_json::from_slice::<Value>(&raw).ok();
        if let Ok(mut guard) = self.state.lock() {
            guard.recorded_requests.push(RecordedRequest {
                address: self.address.clone(),
                raw_bytes: self.write_buf.clone(),
                json: parsed.clone(),
            });
        }
        if let (Some(responder), Some(val)) = (&self.responder, &parsed) {
            let id = val
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            for item in responder(&id, val) {
                self.reads.push_back(item);
            }
        }
    }
}

impl HerdrTransport for MockHerdrTransport {
    fn connect(&self, address: &str) -> Result<Box<dyn HerdrSocket>, ConnectError> {
        let script = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| ConnectError::new("mock transport lock poisoned"))?;
            guard.connected_addresses.push(address.to_owned());
            match guard.scripts.pop_front() {
                Some(s) => s,
                None => match guard.default_responder.clone() {
                    Some(resp) => MockConnectionScript::Socket {
                        max_write_chunk: None,
                        write_overrides: VecDeque::new(),
                        reads: VecDeque::new(),
                        responder: Some(resp),
                    },
                    None => MockConnectionScript::ConnectError(ConnectError::with_errno(
                        format!("ENOENT: no mock server at {address}"),
                        "ENOENT",
                    )),
                },
            }
        };
        match script {
            MockConnectionScript::ConnectError(err) => Err(err),
            MockConnectionScript::Socket {
                max_write_chunk,
                write_overrides,
                reads,
                responder,
            } => Ok(Box::new(MockHerdrSocket {
                address: address.to_owned(),
                state: Arc::clone(&self.state),
                max_write_chunk,
                write_overrides,
                reads,
                responder,
                write_buf: Vec::new(),
                responded: false,
                closed: false,
            })),
        }
    }
}

// ============================================================================
// Local Unix Domain Socket Transport (optional, local filesystem paths only)
// ============================================================================

#[cfg(unix)]
#[derive(Debug, Default, Clone, Copy)]
pub struct UnixHerdrTransport;

#[cfg(unix)]
struct UnixHerdrSocket {
    stream: std::os::unix::net::UnixStream,
    closed: bool,
}

#[cfg(unix)]
impl HerdrSocket for UnixHerdrSocket {
    fn write(&mut self, data: &[u8]) -> WriteOutcome {
        use std::io::Write;
        if self.closed {
            return WriteOutcome::Closed;
        }
        match self.stream.write(data) {
            Ok(n) => WriteOutcome::Written(n),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                WriteOutcome::Closed
            }
            Err(err) => WriteOutcome::Error(err.to_string()),
        }
    }

    fn read_chunk(&mut self, timeout_ms: u64) -> ReadOutcome {
        use std::io::Read;
        use std::time::Duration;
        if self.closed {
            return ReadOutcome::Closed;
        }
        let _ = self
            .stream
            .set_read_timeout(Some(Duration::from_millis(timeout_ms.max(1))));
        let mut buf = [0u8; 8192];
        match self.stream.read(&mut buf) {
            Ok(0) => ReadOutcome::Closed,
            Ok(n) => ReadOutcome::Data(buf[..n].to_vec()),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                ReadOutcome::Timeout
            }
            Err(err) => WriteOutcome_to_read_error(err),
        }
    }

    fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[cfg(unix)]
#[allow(non_snake_case)]
fn WriteOutcome_to_read_error(err: std::io::Error) -> ReadOutcome {
    if matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
    ) {
        ReadOutcome::Closed
    } else {
        ReadOutcome::Error(err.to_string())
    }
}

#[cfg(unix)]
impl HerdrTransport for UnixHerdrTransport {
    fn connect(&self, address: &str) -> Result<Box<dyn HerdrSocket>, ConnectError> {
        match std::os::unix::net::UnixStream::connect(address) {
            Ok(stream) => Ok(Box::new(UnixHerdrSocket {
                stream,
                closed: false,
            })),
            Err(err) => {
                let errno = match err.kind() {
                    std::io::ErrorKind::NotFound => Some("ENOENT".to_owned()),
                    std::io::ErrorKind::ConnectionRefused => Some("ECONNREFUSED".to_owned()),
                    std::io::ErrorKind::PermissionDenied => Some("EACCES".to_owned()),
                    _ => None,
                };
                Err(ConnectError {
                    message: err.to_string(),
                    errno_code: errno,
                })
            }
        }
    }
}

// ============================================================================
// Streaming Subscription Handle & Callbacks
// ============================================================================

/// Event handler trait for [`HerdrClient::subscribe_events`].
pub trait SubscribeHandlers {
    fn on_event(&mut self, frame: EventFrame);
    fn on_started(&mut self) {}
    fn on_error(&mut self, _err: HerdrError) {}
    fn on_close(&mut self) {}
}

/// Active event subscription driven over an injectable [`HerdrSocket`].
pub struct EventSubscription {
    id: String,
    socket: Option<Box<dyn HerdrSocket>>,
    reader: LineReader,
    started: bool,
    closed: bool,
}

impl EventSubscription {
    #[must_use]
    pub const fn is_started(&self) -> bool {
        self.started
    }

    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Closes the subscription idempotently (does not call `on_close`, matching `client.ts`).
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if let Some(sock) = self.socket.as_mut() {
            sock.close();
        }
    }

    /// Reads and processes a single chunk from the socket.
    /// Returns `true` if the subscription remains open, `false` once closed.
    pub fn pump_once<H: SubscribeHandlers>(&mut self, timeout_ms: u64, handlers: &mut H) -> bool {
        if self.closed {
            return false;
        }
        let outcome = match self.socket.as_mut() {
            Some(sock) => sock.read_chunk(timeout_ms),
            None => ReadOutcome::Closed,
        };
        match outcome {
            ReadOutcome::Data(chunk) => {
                self.feed_bytes(&chunk, handlers);
            }
            ReadOutcome::Closed => {
                if !self.closed {
                    self.closed = true;
                    handlers.on_close();
                }
            }
            ReadOutcome::Error(msg) => {
                if !self.closed {
                    self.closed = true;
                    if let Some(mut sock) = self.socket.take() {
                        sock.close();
                    }
                    handlers.on_error(HerdrError::new("socket_error", msg));
                    handlers.on_close();
                }
            }
            ReadOutcome::Timeout => {}
        }
        !self.closed
    }

    /// Feeds raw bytes directly into the subscription's line reader & protocol state machine.
    pub fn feed_bytes<H: SubscribeHandlers>(&mut self, chunk: &[u8], handlers: &mut H) {
        if self.closed {
            return;
        }
        let res = self.reader.feed(chunk);
        for item in res.lines {
            if self.closed {
                return;
            }
            self.handle_line(&item.line, item.bytes, handlers);
        }
        if let Some(bytes) = res.oversize
            && !self.closed
        {
            self.invalid(
                &format!("over the {LINE_BYTES}-byte line limit"),
                bytes,
                handlers,
            );
        }
    }

    /// Pumps the subscription until it closes.
    pub fn run_to_end<H: SubscribeHandlers>(&mut self, timeout_ms: u64, handlers: &mut H) {
        while self.pump_once(timeout_ms, handlers) {}
    }

    fn invalid<H: SubscribeHandlers>(&mut self, reason: &str, bytes: usize, handlers: &mut H) {
        if self.closed {
            return;
        }
        self.closed = true;
        handlers.on_error(HerdrError::new(
            "bad_frame",
            format!("herdr sent an invalid events.subscribe frame ({reason}, {bytes} bytes)"),
        ));
        if let Some(sock) = self.socket.as_mut() {
            sock.close();
        }
        handlers.on_close();
    }

    fn handle_line<H: SubscribeHandlers>(&mut self, line: &str, bytes: usize, handlers: &mut H) {
        if self.closed {
            return;
        }
        let Ok(frame) = serde_json::from_str::<Value>(line) else {
            self.invalid("unparseable frame", bytes, handlers);
            return;
        };
        let is_event = self.started
            && frame
                .as_object()
                .and_then(|o| o.get("event"))
                .is_some_and(Value::is_string);
        let has_error_key = frame.as_object().is_some_and(|o| o.contains_key("error"));

        if !self.started || (!is_event && has_error_key) {
            match read_reply(&frame, &self.id) {
                Err(reason) => self.invalid(reason, bytes, handlers),
                Ok(Reply::Error { error }) => {
                    handlers.on_error(HerdrError::with_flags(
                        error.code,
                        error.message,
                        true,
                        false,
                        None,
                    ));
                }
                Ok(Reply::Result { result }) => {
                    let is_ack = result
                        .as_object()
                        .and_then(|o| o.get("type"))
                        .and_then(Value::as_str)
                        == Some("subscription_started");
                    if self.started || !is_ack {
                        self.invalid("unexpected acknowledgement", bytes, handlers);
                    } else {
                        self.started = true;
                        handlers.on_started();
                    }
                }
            }
            return;
        }

        let Some(obj) = frame.as_object() else {
            self.invalid("malformed event", bytes, handlers);
            return;
        };
        let Some(event) = obj.get("event").and_then(Value::as_str) else {
            self.invalid("malformed event", bytes, handlers);
            return;
        };
        let Some(data) = obj.get("data").and_then(Value::as_object) else {
            self.invalid("malformed event", bytes, handlers);
            return;
        };
        handlers.on_event(EventFrame {
            event: Some(event.to_owned()),
            data: Some(data.clone()),
        });
    }
}

// ============================================================================
// HerdrClient
// ============================================================================

#[derive(Debug, Clone)]
struct PassingFocusHold {
    moved: BTreeSet<String>,
    siblings: BTreeSet<String>,
    expires_at_ms: Option<u64>,
}

/// Stateful herdr JSON-RPC client with injectable transport, environment, platform, and clock.
pub type SocketCheckFn = Box<dyn Fn(&str) -> String + Send + Sync>;

pub struct HerdrClient<T: HerdrTransport> {
    transport: T,
    env: EnvMap,
    platform: Platform,
    os_homedir: Option<String>,
    cwd: String,
    socket_check: Option<SocketCheckFn>,
    rpc_counts: Option<BTreeMap<String, usize>>,
    request_counter: u64,
    now_ms: u64,
    passing_focus: Vec<PassingFocusHold>,
    process_info_asks: BTreeMap<String, u64>,
    last_diagnostic_events: Vec<(String, String)>,
}

impl<T: HerdrTransport> HerdrClient<T> {
    #[must_use]
    pub fn new(transport: T) -> Self {
        Self::with_env(transport, EnvMap::new(), Platform::current())
    }

    #[must_use]
    pub fn with_env(transport: T, env: EnvMap, platform: Platform) -> Self {
        let rpc_counts = if herdr_rpc_count_requested(&env) {
            Some(BTreeMap::new())
        } else {
            None
        };
        Self {
            transport,
            env,
            platform,
            os_homedir: None,
            cwd: "/".to_owned(),
            socket_check: None,
            rpc_counts,
            request_counter: 0,
            now_ms: 1_700_000_000_000,
            passing_focus: Vec::new(),
            process_info_asks: BTreeMap::new(),
            last_diagnostic_events: Vec::new(),
        }
    }

    #[must_use]
    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn set_os_homedir(&mut self, home: Option<String>) {
        self.os_homedir = home;
    }

    pub fn set_cwd(&mut self, cwd: impl Into<String>) {
        self.cwd = cwd.into();
    }

    pub fn set_now_ms(&mut self, now_ms: u64) {
        self.now_ms = now_ms;
    }

    pub fn advance_time_ms(&mut self, delta_ms: u64) {
        self.now_ms = self.now_ms.saturating_add(delta_ms);
    }

    /// Registers a socket check function (matching `checkHerdrSockets`).
    pub fn check_herdr_sockets<F>(&mut self, check: F)
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        self.socket_check = Some(Box::new(check));
    }

    pub fn clear_socket_check(&mut self) {
        self.socket_check = None;
    }

    /// Returns `socket_path`, unless a socket check redirects it.
    #[must_use]
    pub fn checked_herdr_socket(&self, socket_path: &str) -> String {
        match &self.socket_check {
            Some(check) => check(socket_path),
            None => socket_path.to_owned(),
        }
    }

    #[must_use]
    pub fn default_socket_path(&self) -> String {
        herdr_socket_path(&self.env, self.platform)
    }

    pub fn socket_address(&self, socket_path: &str) -> Result<String, HerdrError> {
        let check_ref: Option<&dyn Fn(&str) -> String> = self
            .socket_check
            .as_deref()
            .map(|f| f as &dyn Fn(&str) -> String);
        socket_address_with(
            socket_path,
            &self.env,
            self.os_homedir.as_deref(),
            self.platform,
            &self.cwd,
            check_ref,
        )
    }

    pub fn herdr_rpc_counting_for_tests(&mut self, enabled: bool) {
        self.rpc_counts = if enabled { Some(BTreeMap::new()) } else { None };
    }

    #[must_use]
    pub fn herdr_rpc_counts(&self) -> BTreeMap<String, usize> {
        self.rpc_counts.clone().unwrap_or_default()
    }

    #[must_use]
    pub fn diagnostic_events(&self) -> &[(String, String)] {
        &self.last_diagnostic_events
    }

    fn next_id(&mut self) -> String {
        self.request_counter += 1;
        let ts = encode_base36(self.now_ms);
        format!("br-{ts}-{}", self.request_counter)
    }

    fn record_rpc_count(&mut self, method: &str) {
        if let Some(counts) = self.rpc_counts.as_mut() {
            *counts.entry(method.to_owned()).or_insert(0) += 1;
        }
    }

    /// Executes a single one-shot JSON-RPC call over a fresh connection.
    pub fn herdr_rpc(
        &mut self,
        method: &str,
        params: Value,
        socket_path: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<Value, HerdrError> {
        self.herdr_rpc_guarded(method, params, socket_path, timeout_ms, None, None)
    }

    /// Executes a single one-shot JSON-RPC call with optional `guard` and `confirm` hooks
    /// checked before every write chunk (matching `herdrRpc` in `client.ts`).
    pub fn herdr_rpc_guarded(
        &mut self,
        method: &str,
        params: Value,
        socket_path: Option<&str>,
        timeout_ms: Option<u64>,
        mut guard: Option<&mut dyn FnMut() -> bool>,
        mut confirm: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<Value, HerdrError> {
        self.record_rpc_count(method);
        let id = self.next_id();
        let sock_path = socket_path
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.default_socket_path());
        let timeout = timeout_ms.unwrap_or_else(|| default_timeout_ms(&self.env));

        let res = self.herdr_rpc_inner(
            &id,
            method,
            &params,
            &sock_path,
            timeout,
            &mut guard,
            &mut confirm,
        );

        match res {
            Ok(val) => {
                self.last_diagnostic_events
                    .push(("recovered".to_owned(), method.to_owned()));
                Ok(val)
            }
            Err(mut err) => {
                if let Some(code) = transport_failure_code(&err.code) {
                    self.last_diagnostic_events
                        .push((format!("failed:{code}"), method.to_owned()));
                }
                err.mark_failed_call();
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn herdr_rpc_inner(
        &self,
        id: &str,
        method: &str,
        params: &Value,
        socket_path: &str,
        timeout_ms: u64,
        guard: &mut Option<&mut dyn FnMut() -> bool>,
        confirm: &mut Option<&mut dyn FnMut() -> bool>,
    ) -> Result<Value, HerdrError> {
        let addr = self.socket_address(socket_path)?;
        let mut sock = self.transport.connect(&addr).map_err(|err| {
            HerdrError::new(
                "connect_failed",
                format!("cannot reach herdr at {socket_path}: {}", err.message),
            )
        })?;

        let mut request_bytes: Option<Vec<u8>> = None;
        let mut written = 0usize;

        loop {
            let confirmed = match confirm.as_deref_mut() {
                Some(f) => f(),
                None => true,
            };
            let allowed = confirmed
                && match guard.as_deref_mut() {
                    Some(f) => f(),
                    None => true,
                };
            if !allowed {
                sock.close();
                return Err(if written == 0 {
                    HerdrError::new(
                        "cancelled",
                        format!("herdr {method} was not sent: the sender may no longer send"),
                    )
                } else {
                    HerdrError::new(
                        "socket_error",
                        format!(
                            "herdr {method} was cut short: the sender lost the right to send mid-request"
                        ),
                    )
                });
            }

            let req = match &request_bytes {
                Some(buf) => buf,
                None => {
                    let encoded = serde_json::to_string(&json!({
                        "id": id,
                        "method": method,
                        "params": params,
                    }))
                    .map_err(|e| HerdrError::new("socket_error", e.to_string()))?;
                    let mut buf = encoded.into_bytes();
                    buf.push(b'\n');
                    request_bytes = Some(buf);
                    // Safe because we just assigned Some(buf).
                    match &request_bytes {
                        Some(b) => b,
                        None => return Err(HerdrError::new("socket_error", "empty request")),
                    }
                }
            };

            if written >= req.len() {
                break;
            }
            match sock.write(&req[written..]) {
                WriteOutcome::Written(0) => {
                    sock.close();
                    return Err(HerdrError::new(
                        "closed",
                        format!("herdr closed the connection before answering {method}"),
                    ));
                }
                WriteOutcome::Written(n) => {
                    written += n;
                    if written >= req.len() {
                        break;
                    }
                }
                WriteOutcome::Closed => {
                    sock.close();
                    return Err(HerdrError::new(
                        "closed",
                        format!("herdr closed the connection before answering {method}"),
                    ));
                }
                WriteOutcome::Error(msg) => {
                    sock.close();
                    return Err(HerdrError::new("socket_error", msg));
                }
            }
        }

        let limit = reply_line_limit(method);
        let mut reader = LineReader::new(limit);

        loop {
            match sock.read_chunk(timeout_ms) {
                ReadOutcome::Timeout => {
                    sock.close();
                    return Err(HerdrError::new(
                        "timeout",
                        format!("herdr {method} timed out after {timeout_ms}ms"),
                    ));
                }
                ReadOutcome::Closed => {
                    sock.close();
                    return Err(HerdrError::new(
                        "closed",
                        format!("herdr closed the connection before answering {method}"),
                    ));
                }
                ReadOutcome::Error(msg) => {
                    sock.close();
                    return Err(HerdrError::new("socket_error", msg));
                }
                ReadOutcome::Data(chunk) => {
                    let res = reader.feed(&chunk);
                    if let Some(item) = res.lines.into_iter().next() {
                        let Ok(frame) = serde_json::from_str::<Value>(&item.line) else {
                            sock.close();
                            return Err(HerdrError::new(
                                "bad_frame",
                                format!(
                                    "herdr sent an invalid reply to {method} (unparseable frame, {} bytes)",
                                    item.bytes
                                ),
                            ));
                        };
                        match read_reply(&frame, id) {
                            Err(reason) => {
                                sock.close();
                                return Err(HerdrError::new(
                                    "bad_frame",
                                    format!(
                                        "herdr sent an invalid reply to {method} ({reason}, {} bytes)",
                                        item.bytes
                                    ),
                                ));
                            }
                            Ok(Reply::Error { error }) => {
                                sock.close();
                                return Err(HerdrError::with_flags(
                                    error.code,
                                    error.message,
                                    true,
                                    false,
                                    None,
                                ));
                            }
                            Ok(Reply::Result { result }) => {
                                sock.close();
                                return Ok(result);
                            }
                        }
                    }
                    if let Some(bytes) = res.oversize {
                        sock.close();
                        return Err(HerdrError::new(
                            "bad_frame",
                            format!(
                                "herdr sent an invalid reply to {method} (over the {limit}-byte line limit, {bytes} bytes)"
                            ),
                        ));
                    }
                }
            }
        }
    }

    /// Probes whether herdr may be listening on its socket without sending any request.
    /// Only `ECONNREFUSED` or `ENOENT` proves it is stopped (`false`); anything else returns `true`.
    pub fn herdr_may_listen(&self, socket_path: Option<&str>) -> Result<bool, HerdrError> {
        let sock_path = socket_path
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.default_socket_path());
        let addr = self.socket_address(&sock_path)?;
        match self.transport.connect(&addr) {
            Ok(mut sock) => {
                sock.close();
                Ok(true)
            }
            Err(err) => {
                let is_stopped =
                    matches!(err.errno_code.as_deref(), Some("ECONNREFUSED" | "ENOENT"));
                Ok(!is_stopped)
            }
        }
    }

    /// Returns `true` only if a connection to `socket_path` actually succeeds.
    #[must_use]
    pub fn herdr_accepts_connection(&self, socket_path: &str) -> bool {
        let Ok(addr) = self.socket_address(socket_path) else {
            return false;
        };
        match self.transport.connect(&addr) {
            Ok(mut sock) => {
                sock.close();
                true
            }
            Err(_) => false,
        }
    }

    // ------------------------------------------------------------------------
    // High-level RPC wrappers
    // ------------------------------------------------------------------------

    pub fn ping(
        &mut self,
        socket_path: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<HerdrIdentity, HerdrError> {
        let val = self.herdr_rpc("ping", json!({}), socket_path, timeout_ms)?;
        let obj = val
            .as_object()
            .ok_or_else(|| HerdrError::new("bad_frame", "ping result is not an object"))?;
        let version = obj
            .get("version")
            .and_then(Value::as_str)
            .ok_or_else(|| HerdrError::new("bad_frame", "ping missing version"))?
            .to_owned();
        let protocol = obj
            .get("protocol")
            .and_then(Value::as_u64)
            .ok_or_else(|| HerdrError::new("bad_frame", "ping missing protocol"))?;
        let caps = obj.get("capabilities").and_then(Value::as_object);
        let attach = terminal_attach_supported(caps, self.platform);
        let (runtime, layout, restore_screen) = runtime_identity(caps);
        Ok(HerdrIdentity {
            version,
            protocol,
            terminal_attach: Some(attach),
            terminal_mirror: if attach { None } else { Some(true) },
            runtime,
            layout,
            restore_screen,
        })
    }

    pub fn session_snapshot(
        &mut self,
        socket_path: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<SessionSnapshot, HerdrError> {
        let val = self.herdr_rpc("session.snapshot", json!({}), socket_path, timeout_ms)?;
        let snap = val
            .get("snapshot")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "session.snapshot missing snapshot"))?;
        serde_json::from_value(snap).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn pane_get(
        &mut self,
        pane_id: &str,
        socket_path: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<PaneInfo, HerdrError> {
        let val = self.herdr_rpc(
            "pane.get",
            json!({ "pane_id": pane_id }),
            socket_path,
            timeout_ms,
        )?;
        let pane = val
            .get("pane")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.get missing pane"))?;
        serde_json::from_value(pane).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn agent_manifests(
        &mut self,
        socket_path: Option<&str>,
    ) -> Result<Vec<AgentManifestInfo>, HerdrError> {
        let val = self.herdr_rpc("server.agent_manifests", json!({}), socket_path, None)?;
        let manifests = val
            .get("manifests")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "missing manifests"))?;
        serde_json::from_value(manifests).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn plugin_list(
        &mut self,
        socket_path: Option<&str>,
    ) -> Result<Vec<InstalledPluginInfo>, HerdrError> {
        let val = self.herdr_rpc("plugin.list", json!({}), socket_path, None)?;
        let plugins = val
            .get("plugins")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "missing plugins"))?;
        serde_json::from_value(plugins).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn plugin_action_list(
        &mut self,
        socket_path: Option<&str>,
    ) -> Result<Vec<PluginActionInfo>, HerdrError> {
        let val = self.herdr_rpc("plugin.action.list", json!({}), socket_path, None)?;
        let actions = val
            .get("actions")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "missing actions"))?;
        serde_json::from_value(actions).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn plugin_action_invoke(
        &mut self,
        plugin_id: &str,
        action_id: &str,
        context: Option<&PluginInvocationContext>,
        socket_path: Option<&str>,
    ) -> Result<PluginCommandLog, HerdrError> {
        let mut params = Map::new();
        params.insert("plugin_id".to_owned(), json!(plugin_id));
        params.insert("action_id".to_owned(), json!(action_id));
        if let Some(ctx) = context {
            let ctx_val = serde_json::to_value(ctx)
                .map_err(|e| HerdrError::new("bad_frame", e.to_string()))?;
            params.insert("context".to_owned(), ctx_val);
        }
        let val = self.herdr_rpc(
            "plugin.action.invoke",
            Value::Object(params),
            socket_path,
            None,
        )?;
        let log = val
            .get("log")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "missing log"))?;
        serde_json::from_value(log).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn plugin_log_list(
        &mut self,
        plugin_id: &str,
        limit: u32,
        socket_path: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<Vec<PluginCommandLog>, HerdrError> {
        let val = self.herdr_rpc(
            "plugin.log.list",
            json!({ "plugin_id": plugin_id, "limit": limit }),
            socket_path,
            timeout_ms,
        )?;
        let logs = val
            .get("logs")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "missing logs"))?;
        serde_json::from_value(logs).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn integration_list(
        &mut self,
        socket_path: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<Vec<Value>, HerdrError> {
        let val = self.herdr_rpc("integration.list", json!({}), socket_path, timeout_ms)?;
        let list = val
            .get("integrations")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "missing integrations"))?;
        serde_json::from_value(list).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn workspace_create(
        &mut self,
        options: &WorkspaceCreateOptions,
        socket_path: Option<&str>,
    ) -> Result<WorkspaceCreateResult, HerdrError> {
        let mut params = Map::new();
        if let Some(cwd) = &options.cwd {
            params.insert("cwd".to_owned(), json!(cwd));
        }
        if let Some(label) = &options.label {
            params.insert("label".to_owned(), json!(label));
        }
        if let Some(env) = &options.env {
            params.insert("env".to_owned(), json!(env));
        }
        if let Some(mv) = &options.move_ {
            params.insert("move".to_owned(), json!(mv));
        }
        params.insert("focus".to_owned(), json!(false));
        let val = self.herdr_rpc("workspace.create", Value::Object(params), socket_path, None)?;
        serde_json::from_value(val).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn tab_create(
        &mut self,
        options: &TabCreateOptions,
        socket_path: Option<&str>,
    ) -> Result<TabCreateResult, HerdrError> {
        let mut params = Map::new();
        params.insert("workspace_id".to_owned(), json!(options.workspace_id));
        if let Some(cwd) = &options.cwd {
            params.insert("cwd".to_owned(), json!(cwd));
        }
        if let Some(label) = &options.label {
            params.insert("label".to_owned(), json!(label));
        }
        if let Some(env) = &options.env {
            params.insert("env".to_owned(), json!(env));
        }
        if let Some(mv) = &options.move_ {
            params.insert("move".to_owned(), json!(mv));
        }
        params.insert("focus".to_owned(), json!(false));
        let val = self.herdr_rpc("tab.create", Value::Object(params), socket_path, None)?;
        serde_json::from_value(val).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn tab_rename(
        &mut self,
        tab_id: &str,
        label: &str,
        socket_path: Option<&str>,
    ) -> Result<(), HerdrError> {
        self.herdr_rpc(
            "tab.rename",
            json!({ "tab_id": tab_id, "label": label }),
            socket_path,
            None,
        )?;
        Ok(())
    }

    pub fn tab_move(
        &mut self,
        tab_id: &str,
        insert_index: usize,
        socket_path: Option<&str>,
    ) -> Result<TabMoveResult, HerdrError> {
        let val = self.herdr_rpc(
            "tab.move",
            json!({ "tab_id": tab_id, "insert_index": insert_index }),
            socket_path,
            None,
        )?;
        serde_json::from_value(val).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn pane_move_to_new_tab(
        &mut self,
        pane_id: &str,
        workspace_id: &str,
        label: Option<&str>,
        socket_path: Option<&str>,
    ) -> Result<PaneMoveToNewTabResult, HerdrError> {
        let val = self.herdr_rpc(
            "pane.move",
            json!({
                "pane_id": pane_id,
                "destination": { "type": "new_tab", "workspace_id": workspace_id, "label": label },
                "focus": false
            }),
            socket_path,
            None,
        )?;
        let mr = val
            .get("move_result")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.move missing move_result"))?;
        serde_json::from_value(mr).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn tab_close(&mut self, tab_id: &str, socket_path: Option<&str>) -> Result<(), HerdrError> {
        let socket = self.resolve_focus_socket(socket_path)?;
        self.herdr_rpc(
            "tab.close",
            json!({ "tab_id": tab_id }),
            Some(&socket),
            None,
        )?;
        Ok(())
    }

    pub fn agent_start(
        &mut self,
        options: &AgentStartOptions,
        socket_path: Option<&str>,
    ) -> Result<Value, HerdrError> {
        let mut params = Map::new();
        params.insert("name".to_owned(), json!(options.name));
        params.insert("kind".to_owned(), json!(options.kind));
        params.insert("pane_id".to_owned(), json!(options.pane_id));
        if let Some(args) = &options.args {
            params.insert("args".to_owned(), json!(args));
        }
        if let Some(timeout_ms) = options.timeout_ms {
            params.insert("timeout_ms".to_owned(), json!(timeout_ms));
        }
        if let Some(program) = &options.program {
            params.insert("program".to_owned(), json!(program));
        }
        if let Some(agent_program) = &options.agent_program {
            params.insert("agent_program".to_owned(), json!(agent_program));
        }
        if let Some(door) = &options.tool_door {
            params.insert("ovis_agent_socket".to_owned(), json!(door.socket));
            params.insert("ovis_agent_token_file".to_owned(), json!(door.token_file));
        }
        if let Some(door) = &options.browser_door {
            params.insert("ovis_browser_url".to_owned(), json!(door.url));
            params.insert("ovis_browser_token_file".to_owned(), json!(door.token_file));
        }
        self.herdr_rpc(
            "agent.start",
            Value::Object(params),
            socket_path,
            options.timeout_ms,
        )
    }

    pub fn pane_rename(
        &mut self,
        pane_id: &str,
        label: Option<&str>,
        socket_path: Option<&str>,
    ) -> Result<(), HerdrError> {
        self.herdr_rpc(
            "pane.rename",
            json!({ "pane_id": pane_id, "label": label }),
            socket_path,
            None,
        )?;
        Ok(())
    }

    pub fn agent_rename(
        &mut self,
        pane_id: &str,
        name: Option<&str>,
        socket_path: Option<&str>,
    ) -> Result<AgentInfo, HerdrError> {
        let val = self.herdr_rpc(
            "agent.rename",
            json!({ "target": pane_id, "name": name }),
            socket_path,
            None,
        )?;
        let agent = val
            .get("agent")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "agent.rename missing agent"))?;
        serde_json::from_value(agent).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn workspace_rename(
        &mut self,
        workspace_id: &str,
        label: &str,
        socket_path: Option<&str>,
    ) -> Result<(), HerdrError> {
        self.herdr_rpc(
            "workspace.rename",
            json!({ "workspace_id": workspace_id, "label": label }),
            socket_path,
            None,
        )?;
        Ok(())
    }

    pub fn workspace_move(
        &mut self,
        workspace_id: &str,
        insert_index: usize,
        socket_path: Option<&str>,
    ) -> Result<(), HerdrError> {
        self.herdr_rpc(
            "workspace.move",
            json!({ "workspace_id": workspace_id, "insert_index": insert_index }),
            socket_path,
            None,
        )?;
        Ok(())
    }

    pub fn workspace_close(
        &mut self,
        workspace_id: &str,
        socket_path: Option<&str>,
        close_group: bool,
    ) -> Result<(), HerdrError> {
        let socket = self.resolve_focus_socket(socket_path)?;
        let mut params = Map::new();
        params.insert("workspace_id".to_owned(), json!(workspace_id));
        if close_group {
            params.insert("close_group".to_owned(), json!(true));
        }
        self.herdr_rpc(
            "workspace.close",
            Value::Object(params),
            Some(&socket),
            None,
        )?;
        Ok(())
    }

    pub fn worktree_remove(
        &mut self,
        workspace_id: &str,
        force: bool,
        socket_path: Option<&str>,
        expected: Option<&WorktreeRemoveExpected>,
    ) -> Result<WorktreeRemoveResult, HerdrError> {
        let socket = self.resolve_focus_socket(socket_path)?;
        let checked = expected.is_some_and(|e| e.expected_core.is_some());
        let method = if checked {
            "worktree.remove_checked"
        } else {
            "worktree.remove"
        };
        let mut params = Map::new();
        params.insert("workspace_id".to_owned(), json!(workspace_id));
        params.insert("force".to_owned(), json!(force));
        if let Some(exp) = expected {
            if let Some(v) = &exp.expected_checkout {
                params.insert("expected_checkout".to_owned(), json!(v));
            }
            if let Some(v) = &exp.expected_git_id {
                params.insert("expected_git_id".to_owned(), json!(v));
            }
            if let Some(v) = &exp.expected_core {
                params.insert("expected_core".to_owned(), json!(v));
            }
            if let Some(v) = &exp.expected_repo {
                params.insert("expected_repo".to_owned(), json!(v));
            }
        }
        let val = self.herdr_rpc(
            method,
            Value::Object(params),
            Some(&socket),
            Some(WORKTREE_GIT_TIMEOUT_MS),
        )?;
        serde_json::from_value(val).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn worktree_create(
        &mut self,
        options: &WorktreeCreateOptions,
        socket_path: Option<&str>,
    ) -> Result<WorktreeOpenResult, HerdrError> {
        let method = if options.expected.is_some() {
            "worktree.create_checked"
        } else {
            "worktree.create"
        };
        let mut params = Map::new();
        params.insert("workspace_id".to_owned(), json!(options.workspace_id));
        params.insert("branch".to_owned(), json!(options.branch));
        if let Some(base) = &options.base {
            params.insert("base".to_owned(), json!(base));
        }
        if let Some(label) = &options.label {
            params.insert("label".to_owned(), json!(label));
        }
        if let Some(path) = &options.path {
            params.insert("path".to_owned(), json!(path));
        }
        params.insert("focus".to_owned(), json!(false));
        if let Some(exp) = &options.expected {
            params.insert("expected_core".to_owned(), json!(exp.expected_core));
            params.insert("expected_repo".to_owned(), json!(exp.expected_repo));
        }
        let val = self.herdr_rpc(
            method,
            Value::Object(params),
            socket_path,
            Some(WORKTREE_GIT_TIMEOUT_MS),
        )?;
        serde_json::from_value(val).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn worktree_list(
        &mut self,
        workspace_id: &str,
        socket_path: Option<&str>,
    ) -> Result<WorktreeListResult, HerdrError> {
        let val = self.herdr_rpc(
            "worktree.list",
            json!({ "workspace_id": workspace_id }),
            socket_path,
            None,
        )?;
        serde_json::from_value(val).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn worktree_open(
        &mut self,
        options: &WorktreeOpenOptions,
        socket_path: Option<&str>,
    ) -> Result<WorktreeOpenResult, HerdrError> {
        let mut params = Map::new();
        params.insert("workspace_id".to_owned(), json!(options.workspace_id));
        if let Some(path) = &options.path {
            params.insert("path".to_owned(), json!(path));
        }
        if let Some(branch) = &options.branch {
            params.insert("branch".to_owned(), json!(branch));
        }
        if let Some(label) = &options.label {
            params.insert("label".to_owned(), json!(label));
        }
        params.insert("focus".to_owned(), json!(false));
        let val = self.herdr_rpc("worktree.open", Value::Object(params), socket_path, None)?;
        serde_json::from_value(val).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn pane_read(
        &mut self,
        options: &PaneReadOptions,
        socket_path: Option<&str>,
    ) -> Result<PaneReadResult, HerdrError> {
        let source = options.source.as_deref().unwrap_or("visible");
        let format = options.format.as_deref().unwrap_or("text");
        let strip = options.strip_ansi.unwrap_or(format != "ansi");
        let passive_text = format == "text" && (source == "recent" || source == "recent_unwrapped");

        let mut params = Map::new();
        params.insert("pane_id".to_owned(), json!(options.pane_id));
        params.insert("source".to_owned(), json!(source));
        params.insert(
            "format".to_owned(),
            json!(if passive_text { "ansi" } else { format }),
        );
        params.insert("strip_ansi".to_owned(), json!(strip));
        if let Some(lines) = options.lines {
            params.insert("lines".to_owned(), json!(lines));
        }

        let val = self.herdr_rpc(
            "pane.read",
            Value::Object(params),
            socket_path,
            options.timeout_ms,
        )?;
        let read_val = val
            .get("read")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.read missing read"))?;
        let mut read: PaneReadResult = serde_json::from_value(read_val)
            .map_err(|e| HerdrError::new("bad_frame", e.to_string()))?;
        if passive_text {
            read.format = format.to_owned();
            if strip {
                read.text = strip_vt_control_characters(&read.text);
            }
        }
        Ok(read)
    }

    pub fn pane_scroll_info(
        &mut self,
        pane_id: &str,
        socket_path: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<Option<PaneScrollInfo>, HerdrError> {
        let pane = self.pane_get(pane_id, socket_path, timeout_ms)?;
        Ok(pane.scroll)
    }

    pub fn pane_scroll(
        &mut self,
        pane_id: &str,
        offset_from_bottom: i64,
        socket_path: Option<&str>,
    ) -> Result<Option<PaneScrollInfo>, HerdrError> {
        let val = self.herdr_rpc(
            "pane.scroll",
            json!({ "pane_id": pane_id, "offset_from_bottom": offset_from_bottom }),
            socket_path,
            None,
        )?;
        let pane_val = val
            .get("pane")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.scroll missing pane"))?;
        let pane: PaneInfo = serde_json::from_value(pane_val)
            .map_err(|e| HerdrError::new("bad_frame", e.to_string()))?;
        Ok(pane.scroll)
    }

    pub fn pane_find(
        &mut self,
        request: &PaneFindRequest,
        socket_path: Option<&str>,
    ) -> Result<PaneFindResponse, HerdrError> {
        let scroll = self.pane_scroll_info(&request.pane_id, socket_path, None)?;
        let row = viewport_top(scroll.as_ref()).unwrap_or(0);

        let motion_val = self.herdr_rpc(
            "pane.copy_motion",
            json!({
                "pane_id": request.pane_id,
                "cursor": { "row": row, "col": 0 },
                "motion": "line_end"
            }),
            socket_path,
            None,
        )?;
        let motion_cursor: PaneTextPoint = serde_json::from_value(
            motion_val
                .get("cursor")
                .cloned()
                .ok_or_else(|| HerdrError::new("bad_frame", "copy_motion missing cursor"))?,
        )
        .map_err(|e| HerdrError::new("bad_frame", e.to_string()))?;
        let motion_rev = motion_val
            .get("content_revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| HerdrError::new("bad_frame", "copy_motion missing content_revision"))?;

        if request.previous.is_some() && request.content_revision != Some(motion_rev) {
            return Err(HerdrError::new(
                "stale_content",
                "Pane changed. Search again.",
            ));
        }

        let start_cursor = match &request.previous {
            Some(prev) => prev.start.clone(),
            None if request.direction == "backward" => motion_cursor,
            None => PaneTextPoint { row, col: 0 },
        };

        let mut search_params = Map::new();
        search_params.insert("pane_id".to_owned(), json!(request.pane_id));
        search_params.insert("query".to_owned(), json!(request.query));
        search_params.insert("direction".to_owned(), json!(request.direction));
        search_params.insert("cursor".to_owned(), json!(start_cursor));
        search_params.insert("content_revision".to_owned(), json!(motion_rev));
        if let Some(prev) = &request.previous {
            search_params.insert("previous".to_owned(), json!(prev));
        }

        let search_val = self.herdr_rpc(
            "pane.copy_search",
            Value::Object(search_params),
            socket_path,
            None,
        )?;
        #[derive(Deserialize)]
        struct CopySearchResult {
            matches: Vec<PaneFindMatch>,
            total: usize,
            #[serde(default)]
            current: Option<usize>,
            #[serde(default)]
            current_global: Option<usize>,
            content_revision: u64,
        }
        let result: CopySearchResult = serde_json::from_value(search_val)
            .map_err(|e| HerdrError::new("bad_frame", e.to_string()))?;

        let found_match = result
            .current
            .and_then(|idx| result.matches.get(idx).cloned());

        let final_scroll = if let Some(m) = &found_match
            && request.jump != Some(false)
        {
            let current_scroll = self.pane_scroll_info(&request.pane_id, socket_path, None)?;
            self.herdr_rpc(
                "pane.copy_motion",
                json!({
                    "pane_id": request.pane_id,
                    "cursor": m.start,
                    "motion": "line_end",
                    "content_revision": result.content_revision
                }),
                socket_path,
                None,
            )?;
            if let Some(cs) = current_scroll {
                let target_offset = (cs.max_offset_from_bottom - m.start.row).max(0);
                let scrolled = self.pane_scroll(&request.pane_id, target_offset, socket_path)?;
                self.herdr_rpc(
                    "pane.copy_motion",
                    json!({
                        "pane_id": request.pane_id,
                        "cursor": m.start,
                        "motion": "line_end",
                        "content_revision": result.content_revision
                    }),
                    socket_path,
                    None,
                )?;
                scrolled
            } else {
                None
            }
        } else {
            let after_scroll = self.pane_scroll_info(&request.pane_id, socket_path, None)?;
            if request.jump == Some(false) && scroll != after_scroll {
                return Err(HerdrError::new(
                    "stale_content",
                    "Pane changed. Search again.",
                ));
            }
            self.herdr_rpc(
                "pane.copy_motion",
                json!({
                    "pane_id": request.pane_id,
                    "cursor": { "row": row, "col": 0 },
                    "motion": "line_end",
                    "content_revision": result.content_revision
                }),
                socket_path,
                None,
            )?;
            after_scroll
        };

        Ok(PaneFindResponse {
            total: result.total,
            current: result.current_global.map(|g| g + 1),
            match_: found_match,
            content_revision: result.content_revision,
            matches: result.matches,
            scroll: final_scroll,
        })
    }

    pub fn pane_selection_read(
        &mut self,
        pane_id: &str,
        anchor: &PaneTextPoint,
        cursor: &PaneTextPoint,
        socket_path: Option<&str>,
    ) -> Result<String, HerdrError> {
        let val = self.herdr_rpc(
            "pane.selection.read",
            json!({ "pane_id": pane_id, "anchor": anchor, "cursor": cursor }),
            socket_path,
            None,
        )?;
        val.get("text")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.selection.read missing text"))
    }

    pub fn pane_process_info(
        &mut self,
        pane_id: &str,
        socket_path: Option<&str>,
    ) -> Result<Option<PaneProcessInfo>, HerdrError> {
        let asked_at = self.now_ms;
        let val = self.herdr_rpc(
            "pane.process_info",
            json!({ "pane_id": pane_id }),
            socket_path,
            None,
        )?;
        let Some(info_val) = val.get("process_info") else {
            return Ok(None);
        };
        if info_val.is_null() {
            return Ok(None);
        }
        let info: PaneProcessInfo = serde_json::from_value(info_val.clone())
            .map_err(|e| HerdrError::new("bad_frame", e.to_string()))?;
        self.process_info_asks
            .insert(info.pane_id.clone(), asked_at);
        Ok(Some(info))
    }

    #[must_use]
    pub fn process_info_asked_at(&self, pane_id: &str) -> Option<u64> {
        self.process_info_asks.get(pane_id).copied()
    }

    pub fn agent_get(
        &mut self,
        pane_id: &str,
        socket_path: Option<&str>,
    ) -> Result<AgentInfo, HerdrError> {
        let val = self.herdr_rpc("agent.get", json!({ "target": pane_id }), socket_path, None)?;
        let agent = val
            .get("agent")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "agent.get missing agent"))?;
        serde_json::from_value(agent).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        socket_path: Option<&str>,
        guard: Option<&mut dyn FnMut() -> bool>,
        confirm: Option<&mut dyn FnMut() -> bool>,
        automatic: bool,
    ) -> Result<(), HerdrError> {
        let params = if automatic {
            json!({ "pane_id": pane_id, "text": text, "automatic": true })
        } else {
            json!({ "pane_id": pane_id, "text": text })
        };
        self.herdr_rpc_guarded("pane.send_text", params, socket_path, None, guard, confirm)?;
        Ok(())
    }

    pub fn agent_prompt(
        &mut self,
        target: &str,
        text: &str,
        socket_path: Option<&str>,
        guard: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<(), HerdrError> {
        self.herdr_rpc_guarded(
            "agent.prompt",
            json!({ "target": target, "text": text }),
            socket_path,
            Some(PROMPT_TIMEOUT_MS),
            guard,
            None,
        )?;
        Ok(())
    }

    pub fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        socket_path: Option<&str>,
        guard: Option<&mut dyn FnMut() -> bool>,
        confirm: Option<&mut dyn FnMut() -> bool>,
        automatic: bool,
    ) -> Result<(), HerdrError> {
        let params = if automatic {
            json!({ "pane_id": pane_id, "keys": keys, "automatic": true })
        } else {
            json!({ "pane_id": pane_id, "keys": keys })
        };
        self.herdr_rpc_guarded("pane.send_keys", params, socket_path, None, guard, confirm)?;
        Ok(())
    }

    pub fn pane_close(
        &mut self,
        pane_id: &str,
        socket_path: Option<&str>,
    ) -> Result<(), HerdrError> {
        let socket = self.resolve_focus_socket(socket_path)?;
        self.herdr_rpc(
            "pane.close",
            json!({ "pane_id": pane_id }),
            Some(&socket),
            None,
        )?;
        Ok(())
    }

    pub fn pane_focus(
        &mut self,
        pane_id: &str,
        socket_path: Option<&str>,
    ) -> Result<(), HerdrError> {
        let socket = self.resolve_focus_socket(socket_path)?;
        self.herdr_rpc(
            "pane.focus",
            json!({ "pane_id": pane_id }),
            Some(&socket),
            None,
        )?;
        Ok(())
    }

    pub fn pane_split_for_move(
        &mut self,
        pane_id: &str,
        direction: &str,
        cwd: Option<&str>,
        move_token: &str,
        socket_path: &str,
    ) -> Result<PaneInfo, HerdrError> {
        let mut params = Map::new();
        params.insert("target_pane_id".to_owned(), json!(pane_id));
        params.insert("direction".to_owned(), json!(direction));
        params.insert("focus".to_owned(), json!(false));
        if let Some(c) = cwd {
            params.insert("cwd".to_owned(), json!(c));
        }
        params.insert("move".to_owned(), json!(move_token));
        let val = self.herdr_rpc("pane.split", Value::Object(params), Some(socket_path), None)?;
        let pane = val
            .get("pane")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.split missing pane"))?;
        serde_json::from_value(pane).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn pane_split(
        &mut self,
        pane_id: &str,
        direction: &str,
        focus: bool,
        socket_path: Option<&str>,
    ) -> Result<PaneInfo, HerdrError> {
        let socket = self.resolve_focus_socket(socket_path)?;
        let val = self.herdr_rpc(
            "pane.split",
            json!({ "target_pane_id": pane_id, "direction": direction, "focus": focus }),
            Some(&socket),
            None,
        )?;
        let pane = val
            .get("pane")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.split missing pane"))?;
        serde_json::from_value(pane).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn pane_zoom(
        &mut self,
        pane_id: &str,
        mode: &str,
        socket_path: Option<&str>,
    ) -> Result<PaneZoomResult, HerdrError> {
        let socket = self.resolve_focus_socket(socket_path)?;
        let val = self.herdr_rpc(
            "pane.zoom",
            json!({ "pane_id": pane_id, "mode": mode }),
            Some(&socket),
            None,
        )?;
        let zoom = val
            .get("zoom")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.zoom missing zoom"))?;
        serde_json::from_value(zoom).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn pane_swap(
        &mut self,
        pane_id: &str,
        direction: &str,
        socket_path: Option<&str>,
    ) -> Result<PaneSwapResult, HerdrError> {
        let socket = self.resolve_focus_socket(socket_path)?;
        let val = self.herdr_rpc(
            "pane.swap",
            json!({ "pane_id": pane_id, "direction": direction }),
            Some(&socket),
            None,
        )?;
        let swap = val
            .get("swap")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.swap missing swap"))?;
        serde_json::from_value(swap).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn pane_swap_with(
        &mut self,
        pane_id: &str,
        target_pane_id: &str,
        socket_path: Option<&str>,
    ) -> Result<PaneSwapResult, HerdrError> {
        let socket = self.resolve_focus_socket(socket_path)?;
        let focused_pane_id = self.session_snapshot(Some(&socket), None)?.focused_pane_id;
        let val = self.herdr_rpc(
            "pane.swap",
            json!({ "source_pane_id": pane_id, "target_pane_id": target_pane_id }),
            Some(&socket),
            None,
        )?;
        let swap_val = val
            .get("swap")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.swap missing swap"))?;
        let swap: PaneSwapResult = serde_json::from_value(swap_val)
            .map_err(|e| HerdrError::new("bad_frame", e.to_string()))?;

        if swap.changed
            && let Some(prev_focus) = focused_pane_id
            && !prev_focus.is_empty()
            && prev_focus != pane_id
            && let Ok(after) = self.session_snapshot(Some(&socket), None)
            && after.focused_pane_id.as_deref() == Some(pane_id)
        {
            let _ = self.herdr_rpc(
                "pane.focus",
                json!({ "pane_id": prev_focus }),
                Some(&socket),
                None,
            );
        }
        Ok(swap)
    }

    /// Checks whether a `pane_focused` event for `pane_id` is passing focus caused by
    /// an in-progress or recently-refocused `pane_move_beside`.
    pub fn focus_from_move(&mut self, pane_id: &str) -> bool {
        let now = self.now_ms;
        self.passing_focus
            .retain(|h| h.expires_at_ms.is_none_or(|exp| now < exp));
        let mut held = false;
        let mut i = 0;
        while i < self.passing_focus.len() {
            if self.passing_focus[i].siblings.contains(pane_id) {
                held = true;
                i += 1;
            } else if self.passing_focus[i].moved.contains(pane_id) {
                self.passing_focus.remove(i);
            } else {
                i += 1;
            }
        }
        held
    }

    /// Moves `pane_id` beside `target_pane_id` on `side` (`"left"`, `"right"`, `"up"`, `"down"`),
    /// handling same-tab temporary-tab fallback, error recovery, and focus restoration.
    #[allow(clippy::too_many_lines)]
    pub fn pane_move_beside(
        &mut self,
        pane_id: &str,
        target_pane_id: &str,
        side: &str,
        socket_path: Option<&str>,
    ) -> Result<PaneMoveBesideResult, HerdrError> {
        let socket = self.resolve_focus_socket(socket_path)?;
        let before = self.session_snapshot(Some(&socket), None)?;
        let pane = before.panes.iter().find(|p| p.pane_id == pane_id).cloned();
        let target = before
            .panes
            .iter()
            .find(|p| p.pane_id == target_pane_id)
            .cloned();
        let (Some(pane), Some(target)) = (pane, target) else {
            let missing = if before.panes.iter().any(|p| p.pane_id == pane_id) {
                target_pane_id
            } else {
                pane_id
            };
            return Err(HerdrError::new(
                "pane_not_found",
                format!("pane {missing} not found"),
            ));
        };
        if pane_id == target_pane_id {
            return Ok(PaneMoveBesideResult {
                changed: false,
                reason: Some("same_pane".to_owned()),
            });
        }

        let split = if side == "left" || side == "right" {
            "right"
        } else {
            "down"
        };
        let into = json!({
            "type": "tab",
            "tab_id": target.tab_id,
            "target_pane_id": target_pane_id,
            "split": split
        });

        let mut left: Option<String> = None;
        let mut hold_idx: Option<usize> = None;
        let mut refocused = false;

        let result = (|| -> Result<PaneMoveBesideResult, HerdrError> {
            let mut moved = self.call_pane_move(&socket, pane_id, &into)?;
            if moved.changed == Some(false) && moved.reason.as_deref() == Some("same_tab") {
                if before
                    .layouts
                    .iter()
                    .find(|l| l.tab_id == target.tab_id)
                    .is_some_and(|l| l.zoomed)
                {
                    return Ok(PaneMoveBesideResult {
                        changed: false,
                        reason: Some("zoomed_tab".to_owned()),
                    });
                }
                if before.focused_pane_id.as_deref() == Some(pane_id) {
                    let mut moved_set = BTreeSet::new();
                    moved_set.insert(pane_id.to_owned());
                    let siblings: BTreeSet<String> = before
                        .panes
                        .iter()
                        .filter(|c| c.tab_id == target.tab_id && c.pane_id != pane_id)
                        .map(|c| c.pane_id.clone())
                        .collect();
                    self.passing_focus.push(PassingFocusHold {
                        moved: moved_set,
                        siblings,
                        expires_at_ms: None,
                    });
                    hold_idx = Some(self.passing_focus.len() - 1);
                }

                let passing = match self.call_pane_move(
                    &socket,
                    pane_id,
                    &json!({ "type": "new_tab", "workspace_id": pane.workspace_id }),
                ) {
                    Ok(p) => p,
                    Err(err) => {
                        let now = self.session_snapshot(Some(&socket), None).ok();
                        let out = now.as_ref().and_then(|s| {
                            s.panes
                                .iter()
                                .find(|c| c.pane_id == pane_id && c.tab_id != target.tab_id)
                                .cloned()
                        });
                        let Some(out_pane) = out else {
                            return Err(err);
                        };
                        if let Some(snap) = &now
                            && before.focused_pane_id.as_deref() == Some(pane_id)
                            && let Some(at) = snap.panes.iter().find(|c| {
                                Some(c.pane_id.as_str()) == snap.focused_pane_id.as_deref()
                            })
                            && at.tab_id == target.tab_id
                        {
                            left = Some(at.pane_id.clone());
                        }
                        if let Some(idx) = hold_idx
                            && let Some(h) = self.passing_focus.get_mut(idx)
                        {
                            h.moved.insert(out_pane.pane_id.clone());
                        }
                        return Err(self.handle_strayed_pane(
                            &socket,
                            &out_pane.pane_id,
                            &target.tab_id,
                            target_pane_id,
                            left.as_deref(),
                            hold_idx,
                            &mut refocused,
                            err,
                        ));
                    }
                };

                if passing.changed == Some(false) {
                    return Ok(PaneMoveBesideResult {
                        changed: false,
                        reason: passing.reason,
                    });
                }
                let out = passing.pane.pane_id.clone();
                if let Some(idx) = hold_idx
                    && let Some(h) = self.passing_focus.get_mut(idx)
                {
                    h.moved.insert(out.clone());
                }
                if before.focused_pane_id.as_deref() == Some(pane_id) {
                    left = passing.source_layout.and_then(|sl| sl.focused_pane_id);
                }

                moved = match self.call_pane_move(&socket, &out, &into) {
                    Ok(m) => m,
                    Err(err) => {
                        return Err(self.handle_strayed_pane(
                            &socket,
                            &out,
                            &target.tab_id,
                            target_pane_id,
                            left.as_deref(),
                            hold_idx,
                            &mut refocused,
                            err,
                        ));
                    }
                };

                if moved.changed == Some(false) {
                    let why = HerdrError::with_flags(
                        "pane_not_moved",
                        format!(
                            "herdr answered {}",
                            moved.reason.as_deref().unwrap_or("unchanged")
                        ),
                        false,
                        true,
                        None,
                    );
                    return Err(self.handle_strayed_pane(
                        &socket,
                        &out,
                        &target.tab_id,
                        target_pane_id,
                        left.as_deref(),
                        hold_idx,
                        &mut refocused,
                        why,
                    ));
                }
            }

            if moved.changed == Some(false) {
                return Ok(PaneMoveBesideResult {
                    changed: false,
                    reason: moved.reason,
                });
            }

            let id = moved.pane.pane_id;
            if side == "left" || side == "up" {
                let focused = match self.session_snapshot(Some(&socket), None) {
                    Ok(now) => now.focused_pane_id,
                    Err(err) => {
                        if let Some(l) = left.as_deref() {
                            self.restore_focus_if(
                                &socket,
                                Some(&id),
                                |at| at == Some(l),
                                hold_idx,
                                &mut refocused,
                            );
                        }
                        return Ok(PaneMoveBesideResult {
                            changed: true,
                            reason: Some(err.code),
                        });
                    }
                };
                let kept = if left.is_some() && focused == left {
                    Some(id.clone())
                } else {
                    focused
                };

                let (swap_changed, swap_reason) = match self.herdr_rpc(
                    "pane.swap",
                    json!({ "source_pane_id": id, "target_pane_id": target_pane_id }),
                    Some(&socket),
                    None,
                ) {
                    Ok(ans) => {
                        let sw = ans.get("swap");
                        let ch = sw
                            .and_then(|s| s.get("changed"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let rs = sw
                            .and_then(|s| s.get("reason"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        (ch, rs)
                    }
                    Err(err) => {
                        let first = self
                            .session_snapshot(Some(&socket), None)
                            .ok()
                            .and_then(|now| {
                                now.layouts.into_iter().find(|c| c.tab_id == target.tab_id)
                            })
                            .is_some_and(|layout| {
                                let mine = layout
                                    .panes
                                    .iter()
                                    .find(|c| c.pane_id == id)
                                    .map(|c| &c.rect);
                                let theirs = layout
                                    .panes
                                    .iter()
                                    .find(|c| c.pane_id == target_pane_id)
                                    .map(|c| &c.rect);
                                match (mine, theirs) {
                                    (Some(m), Some(t)) => {
                                        if side == "left" {
                                            m.x < t.x
                                        } else {
                                            m.y < t.y
                                        }
                                    }
                                    _ => false,
                                }
                            });
                        if first {
                            (true, None)
                        } else {
                            (false, Some(err.code))
                        }
                    }
                };

                if swap_changed
                    && let Some(idx) = hold_idx
                    && let Some(h) = self.passing_focus.get_mut(idx)
                {
                    h.moved.insert(id.clone());
                    refocused = true;
                }
                self.restore_focus_if(
                    &socket,
                    kept.as_deref(),
                    |at| at == Some(id.as_str()) || (left.is_some() && at == left.as_deref()),
                    hold_idx,
                    &mut refocused,
                );
                if !swap_changed {
                    return Ok(PaneMoveBesideResult {
                        changed: true,
                        reason: Some(swap_reason.unwrap_or_else(|| "unchanged".to_owned())),
                    });
                }
            } else if let Some(l) = left.as_deref() {
                self.restore_focus_if(
                    &socket,
                    Some(&id),
                    |at| at == Some(l),
                    hold_idx,
                    &mut refocused,
                );
            }

            Ok(PaneMoveBesideResult {
                changed: true,
                reason: None,
            })
        })();

        // Finally: clean up or schedule expiry of passing focus hold.
        if let Some(idx) = hold_idx
            && idx < self.passing_focus.len()
        {
            if !refocused {
                self.passing_focus.remove(idx);
            } else {
                self.passing_focus[idx].expires_at_ms =
                    Some(self.now_ms.saturating_add(PASSING_FOCUS_MS));
            }
        }

        result
    }

    pub fn layout_set_split_ratio(
        &mut self,
        tab_id: &str,
        path: &[bool],
        ratio: f64,
        socket_path: Option<&str>,
    ) -> Result<(), HerdrError> {
        self.herdr_rpc(
            "layout.set_split_ratio",
            json!({ "tab_id": tab_id, "path": path, "ratio": ratio }),
            socket_path,
            None,
        )?;
        Ok(())
    }

    pub fn pane_resize(
        &mut self,
        pane_id: &str,
        direction: &str,
        amount: Option<f64>,
        socket_path: Option<&str>,
    ) -> Result<PaneLayoutOutcome, HerdrError> {
        let mut params = Map::new();
        params.insert("pane_id".to_owned(), json!(pane_id));
        params.insert("direction".to_owned(), json!(direction));
        if let Some(amt) = amount {
            params.insert("amount".to_owned(), json!(amt));
        }
        let val = self.herdr_rpc("pane.resize", Value::Object(params), socket_path, None)?;
        let resize = val
            .get("resize")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.resize missing resize"))?;
        serde_json::from_value(resize).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    pub fn pane_clear(
        &mut self,
        pane_id: &str,
        socket_path: Option<&str>,
    ) -> Result<(), HerdrError> {
        self.herdr_rpc(
            "pane.clear",
            json!({ "pane_id": pane_id }),
            socket_path,
            None,
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------------
    // Streaming Events Subscription
    // ------------------------------------------------------------------------

    /// Opens a long-lived `events.subscribe` connection.
    ///
    /// On connect failure, immediately invokes `handlers.on_error(connect_failed)` and
    /// `handlers.on_close()` and returns a closed [`EventSubscription`], matching `client.ts`.
    pub fn subscribe_events<H: SubscribeHandlers>(
        &mut self,
        subscriptions: &[HerdrSubscription],
        handlers: &mut H,
        socket_path: Option<&str>,
    ) -> EventSubscription {
        self.record_rpc_count("events.subscribe");
        let id = self.next_id();
        let sock_path = socket_path
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.default_socket_path());

        let addr = match self.socket_address(&sock_path) {
            Ok(a) => a,
            Err(err) => {
                handlers.on_error(HerdrError::new("connect_failed", err.message));
                handlers.on_close();
                return EventSubscription {
                    id,
                    socket: None,
                    reader: LineReader::new(LINE_BYTES),
                    started: false,
                    closed: true,
                };
            }
        };

        let mut sock = match self.transport.connect(&addr) {
            Ok(s) => s,
            Err(err) => {
                handlers.on_error(HerdrError::new("connect_failed", err.message));
                handlers.on_close();
                return EventSubscription {
                    id,
                    socket: None,
                    reader: LineReader::new(LINE_BYTES),
                    started: false,
                    closed: true,
                };
            }
        };

        let req = format!(
            "{}\n",
            json!({
                "id": id,
                "method": "events.subscribe",
                "params": { "subscriptions": subscriptions }
            })
        );
        let req_bytes = req.as_bytes();
        let mut written = 0usize;
        while written < req_bytes.len() {
            match sock.write(&req_bytes[written..]) {
                WriteOutcome::Written(0) => {
                    sock.close();
                    handlers.on_error(HerdrError::new(
                        "closed",
                        "herdr closed the connection while subscribing",
                    ));
                    handlers.on_close();
                    return EventSubscription {
                        id,
                        socket: None,
                        reader: LineReader::new(LINE_BYTES),
                        started: false,
                        closed: true,
                    };
                }
                WriteOutcome::Written(n) => {
                    written += n;
                }
                WriteOutcome::Closed => {
                    sock.close();
                    handlers.on_close();
                    return EventSubscription {
                        id,
                        socket: None,
                        reader: LineReader::new(LINE_BYTES),
                        started: false,
                        closed: true,
                    };
                }
                WriteOutcome::Error(msg) => {
                    sock.close();
                    handlers.on_error(HerdrError::new("socket_error", msg));
                    handlers.on_close();
                    return EventSubscription {
                        id,
                        socket: None,
                        reader: LineReader::new(LINE_BYTES),
                        started: false,
                        closed: true,
                    };
                }
            }
        }

        EventSubscription {
            id,
            socket: Some(sock),
            reader: LineReader::new(LINE_BYTES),
            started: false,
            closed: false,
        }
    }

    // ------------------------------------------------------------------------
    // Internal helpers for focus & pane_move_beside
    // ------------------------------------------------------------------------

    fn resolve_focus_socket(&self, socket_path: Option<&str>) -> Result<String, HerdrError> {
        let raw = socket_path
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.default_socket_path());
        self.socket_address(&raw)
    }

    fn call_pane_move(
        &mut self,
        socket: &str,
        id: &str,
        destination: &Value,
    ) -> Result<MovedPayload, HerdrError> {
        let val = self.herdr_rpc(
            "pane.move",
            json!({ "pane_id": id, "destination": destination, "focus": false }),
            Some(socket),
            None,
        )?;
        let mr = val
            .get("move_result")
            .cloned()
            .ok_or_else(|| HerdrError::new("bad_frame", "pane.move missing move_result"))?;
        serde_json::from_value(mr).map_err(|e| HerdrError::new("bad_frame", e.to_string()))
    }

    fn restore_focus_if<F>(
        &mut self,
        socket: &str,
        wanted: Option<&str>,
        took: F,
        hold_idx: Option<usize>,
        refocused: &mut bool,
    ) where
        F: Fn(Option<&str>) -> bool,
    {
        let Some(wanted) = wanted else {
            return;
        };
        if wanted.is_empty() {
            return;
        }
        if let Ok(snap) = self.session_snapshot(Some(socket), None) {
            let at = snap.focused_pane_id.as_deref();
            if at != Some(wanted)
                && took(at)
                && self
                    .herdr_rpc(
                        "pane.focus",
                        json!({ "pane_id": wanted }),
                        Some(socket),
                        None,
                    )
                    .is_ok()
                && let Some(idx) = hold_idx
                && let Some(h) = self.passing_focus.get(idx)
                && h.moved.contains(wanted)
            {
                *refocused = true;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_strayed_pane(
        &mut self,
        socket: &str,
        out: &str,
        target_tab_id: &str,
        target_pane_id: &str,
        left: Option<&str>,
        hold_idx: Option<usize>,
        refocused: &mut bool,
        why: HerdrError,
    ) -> HerdrError {
        let in_tab = |snap: Option<&SessionSnapshot>| {
            snap.is_some_and(|s| {
                s.panes
                    .iter()
                    .any(|c| c.pane_id == out && c.tab_id == target_tab_id)
            })
        };
        let now = self.session_snapshot(Some(socket), None).ok();
        let mut back = in_tab(now.as_ref());
        let panes: Vec<PaneInfo> = if back {
            Vec::new()
        } else {
            now.as_ref()
                .map(|s| {
                    s.panes
                        .iter()
                        .filter(|c| c.tab_id == target_tab_id && c.pane_id != out)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        };

        let mut ordered: Vec<&PaneInfo> = panes
            .iter()
            .filter(|c| c.pane_id == target_pane_id)
            .collect();
        ordered.extend(panes.iter().filter(|c| c.pane_id != target_pane_id));

        for beside in ordered {
            let dest = json!({
                "type": "tab",
                "tab_id": target_tab_id,
                "target_pane_id": beside.pane_id,
                "split": "right"
            });
            back = self
                .call_pane_move(socket, out, &dest)
                .is_ok_and(|home| home.changed != Some(false));
            if back {
                break;
            }
        }

        let mut read = now;
        if !back && !panes.is_empty() {
            read = self.session_snapshot(Some(socket), None).ok();
            back = in_tab(read.as_ref());
        }

        if !back {
            let verb = if read.is_none() { "may wait" } else { "waits" };
            let outcome = if read.is_none() {
                "The pane was not moved and may be in a tab of its own"
            } else {
                "The pane was not moved and is in a tab of its own"
            };
            return HerdrError::with_flags(
                why.code,
                format!("pane {out} {verb} in a tab of its own: {}", why.message),
                why.from_reply,
                why.failed_call,
                Some(outcome.to_owned()),
            );
        }

        if let Some(l) = left {
            self.restore_focus_if(socket, Some(out), |at| at == Some(l), hold_idx, refocused);
        }
        HerdrError::with_flags(
            why.code,
            format!("pane {out} went back into its tab: {}", why.message),
            why.from_reply,
            why.failed_call,
            Some("The pane was not moved and is back in its tab".to_owned()),
        )
    }
}

#[derive(Debug, Clone, Deserialize)]
struct MovedSourceLayout {
    #[serde(default)]
    focused_pane_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct MovedPayload {
    #[serde(default)]
    changed: Option<bool>,
    #[serde(default)]
    reason: Option<String>,
    pane: PaneInfo,
    #[serde(default)]
    source_layout: Option<MovedSourceLayout>,
}

fn encode_base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_owned();
    }
    let mut chars = Vec::new();
    while n > 0 {
        chars.push(DIGITS[(n % 36) as usize] as char);
        n /= 36;
    }
    chars.reverse();
    chars.into_iter().collect()
}

#[cfg(test)]
mod carbon_004_regression {
    use super::*;

    struct ErrorReadSocket;
    impl HerdrSocket for ErrorReadSocket {
        fn write(&mut self, data: &[u8]) -> WriteOutcome {
            WriteOutcome::Written(data.len())
        }
        fn read_chunk(&mut self, _timeout_ms: u64) -> ReadOutcome {
            ReadOutcome::Error("eio".to_string())
        }
        fn close(&mut self) {}
    }

    struct ZeroWriteSocket;
    impl HerdrSocket for ZeroWriteSocket {
        fn write(&mut self, _data: &[u8]) -> WriteOutcome {
            WriteOutcome::Written(0)
        }
        fn read_chunk(&mut self, _timeout_ms: u64) -> ReadOutcome {
            ReadOutcome::Closed
        }
        fn close(&mut self) {}
    }

    struct TestHandlers {
        errors: usize,
        closed: usize,
    }
    impl SubscribeHandlers for TestHandlers {
        fn on_event(&mut self, _frame: EventFrame) {}
        fn on_error(&mut self, _err: HerdrError) {
            self.errors += 1;
        }
        fn on_close(&mut self) {
            self.closed += 1;
        }
    }

    #[test]
    fn pump_once_closes_subscription_on_read_error() {
        // Carbon 004 #3: ReadOutcome::Error must close subscription so run_to_end terminates
        let mut sub = EventSubscription {
            id: "1".to_string(),
            socket: Some(Box::new(ErrorReadSocket)),
            reader: LineReader::new(LINE_BYTES),
            started: true,
            closed: false,
        };
        let mut h = TestHandlers { errors: 0, closed: 0 };
        let still_open = sub.pump_once(10, &mut h);
        assert!(!still_open);
        assert!(sub.is_closed());
        assert_eq!(h.errors, 1);
        assert_eq!(h.closed, 1);
    }

    #[test]
    fn subscribe_events_closes_on_write_zero() {
        // Carbon 004 #3: WriteOutcome::Written(0) must close subscription and report error
        struct ZeroTransport;
        impl HerdrTransport for ZeroTransport {
            fn connect(&self, _addr: &str) -> Result<Box<dyn HerdrSocket>, ConnectError> {
                Ok(Box::new(ZeroWriteSocket))
            }
        }
        let mut client = HerdrClient::new(ZeroTransport);
        let mut h = TestHandlers { errors: 0, closed: 0 };
        let sub = client.subscribe_events(&[], &mut h, Some("/tmp/nonexistent-herdr.sock"));
        assert!(sub.is_closed());
        assert_eq!(h.errors, 1);
        assert_eq!(h.closed, 1);
    }
}
