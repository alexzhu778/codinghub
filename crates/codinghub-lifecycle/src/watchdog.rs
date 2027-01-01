//! Watchdog v3.7 — faithful port of `scripts/watchdog.mjs` (2463 lines).
//!
//! JS → Rust mapping (exported surface):
//! - `IS_WATCHDOG_CLI` → [`IS_WATCHDOG_CLI`] (library import state,
//!   always `false`) + [`is_watchdog_cli`] exact-path predicate
//! - `S_MODE_MAIL_ALERT_CODES` → [`S_MODE_MAIL_ALERT_CODES`]
//! - `resolveEffectiveStateForWatchdog` →
//!   [`resolve_effective_state_for_watchdog`]
//! - `isIdleForRotateOverlimit` → [`is_idle_for_rotate_overlimit`]
//! - `runWatchdogOverlimitCheck` → [`run_watchdog_overlimit_check`]
//!   (state machine delegated to
//!   `codinghub_project::rotate_overlimit`, the C1427 port of
//!   `scripts/rotate-overlimit.mjs`)
//! - `tryBackfillNativeId` → [`try_backfill_native_id`]
//! - `parseHalfDeadResetUntilMs` → [`parse_half_dead_reset_until_ms`]
//! - `evaluateHalfDeadAlert` → [`evaluate_half_dead_alert`]
//! - `evaluateErrorStateAlert` → [`evaluate_error_state_alert`]
//! - `DEFAULT_WATCHDOG_CORE_STATE_TIMEOUT_MS` →
//!   [`DEFAULT_WATCHDOG_CORE_STATE_TIMEOUT_MS`]
//! - `watchdogCoreStateMode` → [`watchdog_core_state_mode`]
//! - `fetchCoreSeatStateMap` → [`fetch_core_seat_state_map`]
//!   (core RPC behind an injected fetcher closure)
//! - `classifyWatchdogSeatState` → [`classify_watchdog_seat_state`]
//! - `evaluatePreparingTakeover` → [`evaluate_preparing_takeover`]
//! - `evaluateCodexPolicyBlockLoop` →
//!   [`evaluate_codex_policy_block_loop`]
//! - `runDailySubcliGc` → [`run_daily_subcli_gc`] (gcProject behind
//!   the same `deps.gcProject` injection point the JS exposes)
//! - `isContractClosed` / `isContractAssignedToSupervisor` re-exports →
//!   `codinghub_project::roster::{is_contract_closed,
//!   is_contract_assigned_to_supervisor}` (also re-exported below)
//! - CLI tick main body → [`watchdog_tick`] (single-round inspection;
//!   the background loop driver lives in the service layer behind
//!   `LifecycleLoopSwitches::is_watchdog_ticker_enabled`)
//!
//! Terminal reads delegate to `TerminalIo` / injected observation
//! closures and sends to `MailSender` / the injected send closure —
//! never to a hardcoded real terminal. Member machine state is kept
//! as a `serde_json::Value` object exactly like the JS ledger machine
//! block, so persisted ledgers stay byte-compatible.

use crate::traits::{js_to_number, js_to_string, millis_to_iso, now_ms as wall_now_ms};
use codinghub_project::roster as roster_mod;
use codinghub_project::rotate_overlimit as overlimit;
use codinghub_rpc_types::{
    RotateOverlimitSeat, RotateSettings, WatchdogAlertItem, WatchdogAlertsResult,
    WatchdogMemberItem, WatchdogProjectItem,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use codinghub_project::roster::{is_contract_assigned_to_supervisor, is_contract_closed};

/// JS `IS_WATCHDOG_CLI` in library import state: importing this crate
/// never runs a tick. The CLI exact-path predicate is
/// [`is_watchdog_cli`].
pub const IS_WATCHDOG_CLI: bool = false;

/// JS `IS_WATCHDOG_CLI` predicate: true iff `argv[1]` exists and its
/// realpath equals the module file's realpath.
pub fn is_watchdog_cli(argv1: Option<&Path>, module_path: &Path) -> bool {
    let Some(argv1) = argv1 else {
        return false;
    };
    if !argv1.exists() {
        return false;
    }
    match (std::fs::canonicalize(argv1), std::fs::canonicalize(module_path)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// JS `S_MODE_MAIL_ALERT_CODES`: alert codes allowed out of the S-mode
/// ledger into the mailbox as system letters.
pub const S_MODE_MAIL_ALERT_CODES: &[&str] = &[
    "rotate_warn",
    "rotate_advise",
    "rotate_require",
    "rotate_retry",
    "seat_error",
];

/// JS `SESSION_SCOPED_ALERT_CODES` (internal).
const SESSION_SCOPED_ALERT_CODES: &[&str] = &[
    "rotate_warn",
    "rotate_advise",
    "rotate_require",
    "rotate_retry",
    "rotate_blocked",
    "false_idle",
];

const MIN_MS: i64 = 60_000;
const MAX_HEAL_FAILURES: i64 = 3;
const HEAL_WINDOW_MS: i64 = 30 * MIN_MS;
const MAX_HEAL_PER_WINDOW: usize = 3;
/// JS `DEFAULT_WATCHDOG_CORE_STATE_TIMEOUT_MS`.
pub const DEFAULT_WATCHDOG_CORE_STATE_TIMEOUT_MS: i64 = 800;
/// JS rotate.mjs `LIFECYCLE_LABEL`.
pub const LIFECYCLE_LABEL: &str = "codinghub.lifecycle";

// ---------------------------------------------------------------------------
// Small JS-value helpers over member-state objects
// ---------------------------------------------------------------------------

fn st_get<'a>(st: &'a Value, key: &str) -> Option<&'a Value> {
    st.as_object().and_then(|o| o.get(key))
}

fn st_set(st: &mut Value, key: &str, value: Value) {
    if let Some(obj) = st.as_object_mut() {
        obj.insert(key.to_string(), value);
    }
}

fn prune_heal_attempts(st: &Value, now_ms: i64) -> Vec<i64> {
    let cutoff = now_ms - HEAL_WINDOW_MS;
    st_get(st, "healAttemptTs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_i64)
                .filter(|&ts| ts > cutoff)
                .collect()
        })
        .unwrap_or_default()
}

fn record_heal_attempt(st: &mut Value, now_ms: i64) {
    let mut recent = prune_heal_attempts(st, now_ms);
    recent.push(now_ms);
    st_set(
        st,
        "healAttemptTs",
        Value::Array(recent.into_iter().map(Value::from).collect()),
    );
}

/// JS `value != null` (present and not null; missing is also false).
fn st_present(st: &Value, key: &str) -> bool {
    matches!(st_get(st, key), Some(v) if !v.is_null())
}

fn st_number(st: &Value, key: &str) -> Option<f64> {
    st_get(st, key).and_then(js_to_number)
}

fn st_bool(st: &Value, key: &str) -> bool {
    matches!(st_get(st, key), Some(Value::Bool(true)))
}

fn st_str(st: &Value, key: &str) -> Option<String> {
    st_get(st, key).and_then(|v| v.as_str().map(str::to_string))
}

/// JS substring by UTF-16 code units (`String#slice(0, n)`).
pub fn js_slice(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// JS `Number(value)` finiteness for the `seatErrorSince` guard:
/// missing -> NaN (not finite), null -> 0 (finite), string -> parsed.
fn js_number_finite(st: &Value, key: &str) -> bool {
    match st_get(st, key) {
        None => false,
        Some(v) => js_to_number(v).is_some_and(|n| n.is_finite()),
    }
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !prev_space {
                out.push(' ');
            }
            prev_space = true;
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Ledger (work/status/watchdog.md | work/runtime/watchdog.md)
// ---------------------------------------------------------------------------

/// JS `DEF` ledger params.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchdogParams {
    /// JS `suspiciousMin`.
    pub suspicious_min: i64,
    /// JS `inquiryWindowMin`.
    pub inquiry_window_min: i64,
    /// JS `workingTimeoutMin`.
    pub working_timeout_min: i64,
    /// JS `rssWarnMb`.
    pub rss_warn_mb: i64,
    /// JS `waitDefaultMin`.
    pub wait_default_min: i64,
}

impl Default for WatchdogParams {
    fn default() -> Self {
        Self {
            suspicious_min: 30,
            inquiry_window_min: 10,
            working_timeout_min: 120,
            rss_warn_mb: 2500,
            wait_default_min: 60,
        }
    }
}

/// JS `L` ledger object (`loadLedger` result).
#[derive(Debug, Clone)]
pub struct WatchdogLedger {
    /// Live params line values.
    pub params: WatchdogParams,
    /// `state:` line (`normal`/`paused`/`stopped`).
    pub state: String,
    /// Machine block JSON (object; `members`, `hcCoreDown`,
    /// `healthProbeOffset`, `subcliGcAt`).
    pub machine: Value,
    /// Event rows (newest first, capped at 49 on load).
    pub events: Vec<String>,
    /// JS `_startedStopped` (ledger was `stopped` at tick start).
    pub started_stopped: bool,
}

impl Default for WatchdogLedger {
    fn default() -> Self {
        Self {
            params: WatchdogParams::default(),
            state: "normal".to_string(),
            machine: Value::Object(Map::new()),
            events: Vec::new(),
            started_stopped: false,
        }
    }
}

/// Ledger path for a project: S mode lives under `work/runtime/`,
/// M mode under `work/status/` (JS CLI branch).
pub fn ledger_path_for(root: &Path, is_s_mode: bool) -> PathBuf {
    if is_s_mode {
        root.join("work").join("runtime").join("watchdog.md")
    } else {
        root.join("work").join("status").join("watchdog.md")
    }
}

fn digits_at(bytes: &[u8], start: usize, len: usize) -> Option<i64> {
    if start + len > bytes.len() {
        return None;
    }
    let slice = &bytes[start..start + len];
    if !slice.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(slice).ok()?.parse().ok()
}

fn days_in_month(year: i32, month: u32) -> u32 {
    use chrono::NaiveDate;
    let first = NaiveDate::from_ymd_opt(year, month, 1).unwrap_or_default();
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let next = NaiveDate::from_ymd_opt(ny, nm, 1).unwrap_or(first);
    (next - first).num_days().max(0) as u32
}

/// JS `loadLedger()`: params line, `state:` line, machine JSON block
/// and the newest 49 `| 2…` event rows. Missing/unreadable ledger
/// reads as fresh defaults.
pub fn load_ledger(ledger_path: &Path) -> WatchdogLedger {
    let text = std::fs::read_to_string(ledger_path).unwrap_or_default();
    let mut params = WatchdogParams::default();
    // suspiciousMin=(\d+)\s+inquiryWindowMin=(\d+)(?:\s+workingTimeoutMin=(\d+))?(?:\s+rssWarnMb=(\d+))?(?:\s+waitDefaultMin=(\d+))?
    if let Some((a, b, c, d, e)) = parse_params_line(&text) {
        params.suspicious_min = a;
        params.inquiry_window_min = b;
        if let Some(v) = c {
            params.working_timeout_min = v;
        }
        if let Some(v) = d {
            params.rss_warn_mb = v;
        }
        if let Some(v) = e {
            params.wait_default_min = v;
        }
    }
    if let Some(v) = find_uint_after_word(&text, "waitDefaultMin=") {
        params.wait_default_min = v;
    }
    let state = parse_state_line(&text).unwrap_or_else(|| "normal".to_string());
    let machine = parse_machine_block(&text).unwrap_or_else(|| Value::Object(Map::new()));
    let events: Vec<String> = text
        .lines()
        .filter(|l| l.starts_with("| 2"))
        .take(49)
        .map(str::to_string)
        .collect();
    WatchdogLedger {
        started_stopped: state == "stopped",
        state,
        params,
        machine,
        events,
    }
}

fn parse_params_line(text: &str) -> Option<ParamsLineTuple> {
    let idx = text.find("suspiciousMin=")?;
    let rest = &text[idx + "suspiciousMin=".len()..];
    let a_end = rest.find(|c: char| !c.is_ascii_digit())?;
    if a_end == 0 {
        return None;
    }
    let a: i64 = rest[..a_end].parse().ok()?;
    let rest2 = rest[a_end..].trim_start();
    let rest2 = rest2.strip_prefix("inquiryWindowMin=")?;
    let b_end = rest2.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest2.len());
    if b_end == 0 {
        return None;
    }
    let b: i64 = rest2[..b_end].parse().ok()?;
    let tail = &rest2[b_end..];
    Some((
        a,
        b,
        find_uint_after_word(tail, "workingTimeoutMin="),
        find_uint_after_word(tail, "rssWarnMb="),
        find_uint_after_word(tail, "waitDefaultMin="),
    ))
}

fn find_uint_after_word(text: &str, word: &str) -> Option<i64> {
    let idx = text.find(word)?;
    let rest = &text[idx + word.len()..];
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse().ok()
}

fn parse_state_line(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("state:") {
            let trimmed = rest.trim();
            if !trimmed.is_empty()
                && trimmed
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                && trimmed == rest.trim()
            {
                // /^state:\s*(\w+)\s*$/m — whole-line anchored.
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_machine_block(text: &str) -> Option<Value> {
    let start = text.find("<!-- machine\n")?;
    let rest = &text[start + "<!-- machine\n".len()..];
    let end = rest.find("\n-->")?;
    serde_json::from_str(&rest[..end]).ok()
}

/// JS `saveLedger(L)`: test-guard, stopped-race skip, exact body
/// layout (params line, state line, machine block with member rows
/// plus `hcCoreDown` / `healthProbeOffset` / `subcliGcAt` suffixes,
/// event rows), same-directory tmp + rename.
pub fn save_ledger(
    ledger: &WatchdogLedger,
    ledger_path: &Path,
    env: Option<&HashMap<String, String>>,
) -> Result<(), codinghub_rpc_types::CoreRpcError> {
    codinghub_project::test_guard::assert_writable_root(
        ledger_path,
        "watchdog.saveLedger",
        env,
    )?;
    if ledger.state != "stopped"
        && !ledger.started_stopped
        && ledger_path.exists()
        && let Ok(on_disk) = std::fs::read_to_string(ledger_path)
        && on_disk
            .lines()
            .any(|l| l.starts_with("state:") && l[6..].trim_start().starts_with("stopped"))
    {
        // C446 scheme B: a concurrent external stop wins; skip write.
        return Ok(());
    }
    let members_obj = ledger
        .machine
        .get("members")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let members = members_obj
        .iter()
        .map(|(k, v)| {
            format!(
                "    {}: {}",
                serde_json::to_string(k).unwrap_or_else(|_| format!("\"{k}\"")),
                serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    let hp_offset = ledger
        .machine
        .get("healthProbeOffset")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 0);
    let hp_suffix = match hp_offset {
        Some(v) => format!(", \"healthProbeOffset\": {v}"),
        None => String::new(),
    };
    let subcli_gc_at = ledger
        .machine
        .get("subcliGcAt")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v as i64);
    let gc_suffix = match subcli_gc_at {
        Some(v) => format!(", \"subcliGcAt\": {v}"),
        None => String::new(),
    };
    let p2_suffix = match ledger
        .machine
        .get("hcRecoveryPass2DueAtMs")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
    {
        Some(v) => format!(", \"hcRecoveryPass2DueAtMs\": {v}"),
        None => String::new(),
    };
    let machine_json = match ledger.machine.get("hcCoreDown") {
        Some(Value::Bool(b)) => {
            format!("{{\"hcCoreDown\": {b}, \"members\":{{\n{members}\n}}{hp_suffix}{gc_suffix}{p2_suffix}}}")
        }
        _ => format!("{{\"members\":{{\n{members}\n}}{hp_suffix}{gc_suffix}{p2_suffix}}}"),
    };
    let mut body = format!(
        "# watchdog 账本（程序独占写——agent 勿手编；human 可读）\n\n> v3.6（T020/T029/T034）：hc 状态机 + screenRules 兜底 + 假闲置交叉比对 + RSS 过载告警。参数（改本行即改本项目）：\n> params: suspiciousMin={} inquiryWindowMin={} workingTimeoutMin={} rssWarnMb={} waitDefaultMin={}\n\nstate: {}\n\n<!-- machine\n{}\n-->\n\n## 事件（新在上）\n| 时间 | 事件 | 明细 |\n|---|---|---|\n",
        ledger.params.suspicious_min,
        ledger.params.inquiry_window_min,
        ledger.params.working_timeout_min,
        ledger.params.rss_warn_mb,
        ledger.params.wait_default_min,
        ledger.state,
        machine_json,
    );
    for event in &ledger.events {
        body.push_str(event);
        body.push('\n');
    }
    body.push('\n');
    let parent = ledger_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| {
        crate::error::internal(format!(
            "failed to create ledger directory {}: {e}",
            parent.display()
        ))
    })?;
    let rand = crate::traits::random_hex(8);
    let tmp = parent.join(format!(
        ".watchdog.md.tmp-{}-{}-{rand}",
        std::process::id(),
        wall_now_ms()
    ));
    std::fs::write(&tmp, &body).map_err(|e| {
        crate::error::internal(format!("failed to write ledger tmp {}: {e}", tmp.display()))
    })?;
    if let Err(e) = std::fs::rename(&tmp, ledger_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(crate::error::internal(format!(
            "failed to rename ledger {} -> {}: {e}",
            tmp.display(),
            ledger_path.display()
        )));
    }
    Ok(())
}

/// JS `sanitizeCell`.
pub fn sanitize_cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_nl = false;
    for c in s.chars() {
        if c == '\r' || c == '\n' {
            if !prev_nl {
                out.push(' ');
            }
            prev_nl = true;
        } else if c == '|' {
            out.push('｜');
            prev_nl = false;
        } else {
            out.push(c);
            prev_nl = false;
        }
    }
    out.trim().to_string()
}

/// JS `ev(L, event, detail)`: unshift a sanitised ledger row stamped
/// with the tick clock (`sv-SE` local `YYYY-MM-DD HH:MM`).
pub fn record_ledger_event(ledger: &mut WatchdogLedger, event: &str, detail: &str, now_ms: i64) {
    use chrono::TimeZone;
    let stamp = chrono::Local
        .timestamp_millis_opt(now_ms)
        .single()
        .unwrap_or_else(chrono::Local::now)
        .format("%Y-%m-%d %H:%M")
        .to_string();
    ledger.events.insert(
        0,
        format!(
            "| {stamp} | {} | {} |",
            sanitize_cell(event),
            sanitize_cell(detail)
        ),
    );
}

/// Member machine state slot (JS `L.machine.members[role] ??= {st:
/// 'normal', inquiryAt: null, inquiryStatusMs: null}`).
pub fn member_state_mut<'a>(machine: &'a mut Value, role: &str) -> &'a mut Value {
    if !machine.is_object() {
        *machine = Value::Object(Map::new());
    }
    let members = machine
        .as_object_mut()
        .expect("object just ensured")
        .entry("members".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !members.is_object() {
        *members = Value::Object(Map::new());
    }
    let slot = members
        .as_object_mut()
        .expect("object just ensured")
        .entry(role.to_string())
        .or_insert_with(|| {
            Value::Object(Map::from_iter([
                ("st".to_string(), Value::from("normal")),
                ("inquiryAt".to_string(), Value::Null),
                ("inquiryStatusMs".to_string(), Value::Null),
            ]))
        });
    if !slot.is_object() {
        *slot = Value::Object(Map::from_iter([
            ("st".to_string(), Value::from("normal")),
            ("inquiryAt".to_string(), Value::Null),
            ("inquiryStatusMs".to_string(), Value::Null),
        ]));
    }
    slot
}

// ---------------------------------------------------------------------------
// Health probe log (084 D3)
// ---------------------------------------------------------------------------

/// External health-probe log path: `CODINGHUB_HEALTH_PROBE_LOG_FILE`
/// override, else `~/.local/state/codinghub/health-probe.log`.
pub fn health_probe_log_path(env: &HashMap<String, String>) -> PathBuf {
    if let Some(raw) = env.get("CODINGHUB_HEALTH_PROBE_LOG_FILE")
        && !raw.trim().is_empty()
    {
        return PathBuf::from(raw);
    }
    codinghub_project::test_guard::home_dir_path(Some(env))
        .join(".local")
        .join("state")
        .join("codinghub")
        .join("health-probe.log")
}

/// Probe port: URL port (or scheme default), else
/// `INITIALIZER_PORT` / `PORTAL_PORT`, else `7320` (JS IIFE).
pub fn health_probe_port(env: &HashMap<String, String>) -> String {
    if let Some(raw) = env.get("CODINGHUB_HEALTH_PROBE_URL")
        && !raw.trim().is_empty()
    {
        // Manual port extraction mirroring `new URL(..).port || scheme default`.
        if let Some(port) = url_port(raw) {
            return port;
        }
        return if raw.trim_start().to_lowercase().starts_with("https:") {
            "443".to_string()
        } else {
            "80".to_string()
        };
    }
    for key in ["INITIALIZER_PORT", "PORTAL_PORT"] {
        if let Some(v) = env.get(key)
            && !v.trim().is_empty()
        {
            return v.clone();
        }
    }
    "7320".to_string()
}

fn url_port(raw: &str) -> Option<String> {
    let after_scheme = raw.split("://").nth(1)?;
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let port = host_port.rsplit(':').next()?;
    if port.is_empty() || port == host_port || !port.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(port.to_string())
}

/// JS `describeHealthProbeLine(line)`: recovered / stuck translation,
/// `None` for unrelated lines.
pub fn describe_health_probe_line(line: &str, port: &str) -> Option<String> {
    if line.contains("恢复") || line.contains("recovered") {
        return Some(format!("外部探测恢复（:{port} 探测成功）"));
    }
    if !line.contains("stuck=true") {
        return None;
    }
    let fails = find_uint_after_word(line, "fails=");
    // JS regex /\brestart=(ok|fail|skipped|none)\b/ — first match wins.
    let restart = {
        let mut best: Option<(usize, &str)> = None;
        for cand in ["ok", "fail", "skipped", "none"] {
            if let Some(idx) = line.find(&format!("restart={cand}")) {
                // C1490 §IV.4: `restart=` is 8 chars (the old
                // idx+9+len sliced one past end-of-line when the
                // line ended right after the value) — slice
                // defensively either way.
                let after_start = idx + "restart=".len() + cand.len();
                let after = line.get(after_start..).unwrap_or("");
                let boundary_ok = after
                    .chars()
                    .next()
                    .map(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(true);
                if boundary_ok && best.is_none_or(|(b, _)| idx < b) {
                    best = Some((idx, cand));
                }
            }
        }
        best.map(|(_, c)| c).unwrap_or("none")
    };
    let mut detail = format!("外部探测判定 :{port} 卡死");
    if let Some(f) = fails {
        detail.push_str(&format!("（连续 {f} 次）"));
    }
    match restart {
        "ok" => detail.push_str(" → 已自动重启"),
        "fail" => detail.push_str(" → 重启失败"),
        "skipped" => detail.push_str("（autoRestart=false，仅记录）"),
        _ => {}
    }
    Some(detail)
}

/// JS `readHealthProbeEvents(L)`: consume only complete new lines past
/// the persisted offset (rotation-safe); missing/non-file log is a
/// zero-side-effect no-op.
pub fn read_health_probe_events(
    ledger: &mut WatchdogLedger,
    log_path: &Path,
    port: &str,
    now_ms: i64,
) {
    let Ok(meta) = std::fs::metadata(log_path) else {
        return;
    };
    if !meta.is_file() {
        return;
    }
    let mut offset = ledger
        .machine
        .get("healthProbeOffset")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 0)
        .unwrap_or(0);
    let size = meta.len() as i64;
    if size < offset {
        offset = 0;
    }
    if size <= offset {
        return;
    }
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(log_path) else {
        return;
    };
    if file.seek(SeekFrom::Start(offset as u64)).is_err() {
        return;
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return;
    }
    let Some(last_nl) = buf.iter().rposition(|b| *b == 0x0a) else {
        return;
    };
    let text = String::from_utf8_lossy(&buf[..=last_nl]).to_string();
    for line in text.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(detail) = describe_health_probe_line(line, port) {
            record_ledger_event(ledger, "外部健康探测", &detail, now_ms);
        }
    }
    if let Some(obj) = ledger.machine.as_object_mut() {
        obj.insert(
            "healthProbeOffset".to_string(),
            Value::from(offset + last_nl as i64 + 1),
        );
    }
}

// ---------------------------------------------------------------------------
// Screen helpers: stripAnsi + SHA-1 (probeMemberStatus hash parity)
// ---------------------------------------------------------------------------

fn ansi_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~]|\][^\x07\x1B]*(?:\x07|\x1B\\))")
            .expect("static ANSI pattern")
    })
}

/// JS `stripAnsi(s)`: remove ANSI escapes and carriage returns.
pub fn strip_ansi(s: &str) -> String {
    ansi_regex().replace_all(s, "").replace('\r', "")
}

/// Minimal SHA-1 (FIPS 180-1) hex digest — `probeMemberStatus` hashes
/// screen tails with JS `createHash('sha1')`; parity matters because
/// the persisted `screenHash` crosses tick processes.
pub fn sha1_hex(input: &[u8]) -> String {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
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
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    h.iter().map(|v| format!("{v:08x}")).collect()
}

// ---------------------------------------------------------------------------
// Mail queue helpers (mail.mjs subset used by watchdog)
// ---------------------------------------------------------------------------

// C1448 §2: watchdog mail-queue primitives delegate to the settled
// `codinghub-mail` bottom layer (`codinghub_mail::mail`); no
// hand-rolled queue read / transition / kick logic lives here.

/// JS `normalizeNativeId(raw)`.
pub fn normalize_native_id(raw: Option<&str>) -> Option<String> {
    let s = raw.unwrap_or_default().trim();
    if s.is_empty() || s == "—" {
        None
    } else {
        Some(s.to_string())
    }
}

/// JS `listQueue(root, role)`: FIFO filename order, `.json` only,
/// dotfiles and corrupt letters skipped; missing office reads empty.
pub fn list_queue(root: &Path, role: &str) -> Vec<Value> {
    codinghub_mail::mail::list_queue(root, role)
}

/// Checked queue read (C1464 §7): a queue-directory read failure
/// (other than a not-yet-created mailbox) is an `Err`, never an
/// empty mailbox — callers skip the seat instead of clearing
/// dedup markers (unread-alert keys) on a false-empty read.
pub fn list_queue_checked(root: &Path, role: &str) -> Result<Vec<Value>, String> {
    let office = codinghub_mail::mail::mail_paths(root, role);
    match std::fs::read_dir(&office.queue) {
        Ok(_) => Ok(codinghub_mail::mail::list_queue(root, role)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!(
            "list_queue {} failed: {e}",
            office.queue.display()
        )),
    }
}

/// Outcome of [`release_all_rotate_overlimit_holds`] (JS
/// `{released, cleared}` counts).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseAllOverlimitOutcome {
    /// Released queued letters across all projects.
    pub released: i64,
    /// Seats whose overlimit hold was cleared.
    pub cleared: i64,
}

/// JS `releaseAllRotateOverlimitHolds` (server.mjs): release every
/// overlimit-held letter in every registered project. Per-project
/// and per-seat failures are isolated, never propagated. Callers
/// gate this (startup hooks: watchdog ticker switch + env kill
/// switch; `rotate.settingsSave` warn-off: immediate, C1467 §1).
pub fn release_all_rotate_overlimit_holds(
    registry_path: &Path,
) -> ReleaseAllOverlimitOutcome {
    let mut out = ReleaseAllOverlimitOutcome::default();
    let entries =
        crate::watchdog_daemon::read_registry_at(registry_path, crate::traits::now_ms()).projects;
    for entry in &entries {
        let dir = PathBuf::from(&entry.dir);
        if !dir.exists() {
            continue;
        }
        let mut roles: Vec<String> = Vec::new();
        let mut push_role = |role: &str| {
            if !role.is_empty() && role != "human" && !roles.iter().any(|r| r == role) {
                roles.push(role.to_string());
            }
        };
        let state = crate::rotate_overlimit::read_rotate_overlimit_state(&dir);
        for role in state.seats.keys() {
            push_role(role);
        }
        if let Ok(proj) = roster_mod::parse_roster(&dir) {
            for m in &proj.members {
                push_role(&m.role);
            }
        }
        for role in roles {
            let dir_c = dir.clone();
            let role_c = role.clone();
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::rotate::lock::release_rotate_overlimit_hold(&dir_c, &role_c)
            }));
            if let Ok(rel) = res {
                out.released += rel.released;
                if rel.cleared {
                    out.cleared += 1;
                }
            }
        }
    }
    out
}

/// Standalone-pane overlimit tracker entry (JS
/// `standaloneOverlimitSinceByPane`).
#[derive(Debug, Clone)]
struct StandaloneOverlimitEntry {
    native_id: Option<String>,
    fg_pid: Option<i64>,
    since_ms: i64,
    last_ratio: f64,
}

static STANDALONE_OVERLIMIT_TRACKER: std::sync::OnceLock<
    Mutex<HashMap<String, StandaloneOverlimitEntry>>,
> = std::sync::OnceLock::new();

fn standalone_overlimit_tracker() -> &'static Mutex<HashMap<String, StandaloneOverlimitEntry>> {
    STANDALONE_OVERLIMIT_TRACKER.get_or_init(|| Mutex::new(HashMap::new()))
}

/// JS `collectOverThresholds` (server.mjs): over-threshold badges
/// for (1) registered project seats with a delivered `require`
/// letter older than the badge delay, and (2) standalone local
/// panes measuring ≥110% sustained for the badge delay. Read-only
/// apart from the in-memory standalone tracker.
pub fn collect_over_thresholds(
    registry_path: &Path,
    env: &HashMap<String, String>,
    now_ms: i64,
    rotate_settings_path: &Path,
    terminal_io: &Arc<dyn crate::traits::TerminalIo>,
    mail_sender: &Arc<dyn crate::traits::MailSender>,
) -> Vec<codinghub_rpc_types::RotateOverThresholdItem> {
    use codinghub_rpc_types::RotateOverThresholdItem;
    if !crate::rotate_overlimit::is_rotate_overlimit_v2_enabled_with_env(env) {
        standalone_overlimit_tracker()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        return Vec::new();
    }
    let badge_delay =
        crate::rotate_overlimit::get_over_threshold_badge_delay_ms_with_env(env);
    let entries =
        crate::watchdog_daemon::read_registry_at(registry_path, now_ms).projects;
    let mut claimed: HashSet<String> = HashSet::new();
    let mut out: Vec<RotateOverThresholdItem> = Vec::new();
    // 1) Registered project seats (fresh state read every call).
    for entry in &entries {
        let dir = PathBuf::from(&entry.dir);
        if !dir.exists() {
            continue;
        }
        let Ok(proj) = roster_mod::parse_roster(&dir) else {
            continue;
        };
        let state = crate::rotate_overlimit::read_rotate_overlimit_state(&dir);
        let project_name = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        for member in &proj.members {
            let hc_term = member
                .hc_term
                .clone()
                .filter(|s| !s.trim().is_empty() && s != "—");
            if let Some(term) = &hc_term {
                claimed.insert(term.clone());
            }
            if !roster_mod::is_local_seat(member) {
                continue;
            }
            let Some(hc_term) = hc_term else { continue };
            let Some(seat) = state.seats.get(&member.role) else {
                continue;
            };
            let ratio: Option<f64> = if seat.last_ratio > 0.0 {
                Some(seat.last_ratio)
            } else if seat.threshold_bytes > 0 && seat.last_measured_bytes > 0 {
                Some(seat.last_measured_bytes as f64 / seat.threshold_bytes as f64)
            } else {
                None
            };
            // T855 (I-561): unconditionally emit any seat with last_ratio >= 1.0
            // (whether advise or require, whether busy or idle, regardless
            // of require_sent_at_ms / badge_delay).
            if !ratio.is_some_and(|r| r >= 1.0) {
                continue;
            }
            let since_ms = seat
                .require_sent_at_ms
                .flatten()
                .filter(|v| *v != 0)
                .or_else(|| seat.require_delivered_at_ms.flatten().filter(|v| *v != 0))
                .or_else(|| seat.observed_busy_at_ms.flatten().filter(|v| *v != 0))
                .or_else(|| seat.advise_sent_at_ms.flatten().filter(|v| *v != 0))
                .unwrap_or(now_ms);
            let bound = seat
                .bound_native_id
                .clone()
                .flatten()
                .filter(|s| !s.trim().is_empty());
            let cur = member
                .native_id
                .clone()
                .filter(|s| !s.trim().is_empty() && s != "—");
            if let (Some(bound), Some(cur)) = (&bound, &cur)
                && bound != cur
            {
                continue;
            }
            let resolved_address = terminal_io
                .get_terminal(&hc_term)
                .ok()
                .flatten()
                .and_then(|snap| snap.address.clone().filter(|s| !s.trim().is_empty()));
            if let Some(addr) = &resolved_address {
                claimed.insert(addr.clone());
            }
            out.push(RotateOverThresholdItem {
                scope: Some(Some("project".to_string())),
                project: Some(Some(project_name.clone())),
                dir: Some(Some(dir.to_string_lossy().to_string())),
                role: Some(Some(member.role.clone())),
                hc_term: Some(Some(hc_term)),
                address: Some(resolved_address),
                engine: member
                    .engine
                    .clone()
                    .filter(|s| !s.is_empty() && s != "—")
                    .map(Some),
                ratio: ratio.map(Some),
                since_ms,
                extra: Default::default(),
            });
        }
    }
    // 2) Standalone local panes (TerminalIo list, sustained ratio).
    let settings = crate::rotate_config::read_rotate_settings(rotate_settings_path);
    let ol_settings = overlimit_settings(&settings);
    let mut seen_panes: HashSet<String> = HashSet::new();
    let mut list_ok = false;
    let mut snapshots: Vec<crate::traits::TerminalSnapshot> = Vec::new();
    let list_roots: Vec<PathBuf> = if entries.is_empty() {
        vec![PathBuf::new()]
    } else {
        entries.iter().map(|e| PathBuf::from(&e.dir)).collect()
    };
    for list_root in &list_roots {
        if let Ok(mut rows) = terminal_io.list_terminals(list_root) {
            list_ok = true;
            snapshots.append(&mut rows);
        }
    }
    for snap in &snapshots {
        let term_key = snap
            .address
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| snap.name.clone())
            .unwrap_or_else(|| snap.hc_term.clone());
        if term_key.is_empty() {
            continue;
        }
        seen_panes.insert(term_key.clone());
        if claimed.contains(&term_key)
            || snap
                .name
                .as_ref()
                .is_some_and(|n| claimed.contains(n))
            || claimed.contains(&snap.hc_term)
        {
            continue;
        }
        if !snap.live && snap.state.as_deref() != Some("live") {
            continue;
        }
        if snap.labels.get("codinghub.seat_kind").map(String::as_str) == Some("external")
            || snap.labels.get("codinghub.external").map(String::as_str) == Some("1")
        {
            continue;
        }
        let engine = if !snap.engine.trim().is_empty() {
            snap.engine.clone()
        } else {
            snap.status_app.clone().unwrap_or_default()
        };
        if engine.is_empty() {
            continue;
        }
        let native_id = snap
            .labels
            .get("codinghub.native_id")
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| snap.labels.get("agent_panel.session_id").cloned())
            .or_else(|| {
                crate::rotate::surgery::extract_id_from_argv_default(
                    &engine,
                    &snap.fg_argv.join(" "),
                )
            })
            .filter(|s| !s.trim().is_empty());
        let obs = observation_from_snapshot(Some(snap));
        let member = roster_mod::RosterMember {
            role: snap.role.clone(),
            engine: Some(engine.clone()),
            native_id: native_id.clone(),
            hc_term: Some(snap.hc_term.clone()),
            ..Default::default()
        };
        let measured = measure_storage_default(
            &member,
            &obs,
            Path::new("/proc"),
            terminal_io,
            mail_sender,
        );
        let ratio = measured
            .as_ref()
            .and_then(|m| crate::rotate_overlimit::measure_storage_ratio(Some(m), &ol_settings))
            .map(|metric| metric.ratio);
        let Some(ratio) = ratio else { continue };
        let fg_pid = snap.fg_pid.or(snap.pid);
        let mut tracker = standalone_overlimit_tracker()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if ratio >= crate::rotate_overlimit::ROTATE_REQUIRE_RATIO {
            let identity_changed = tracker.get(&term_key).is_some_and(|prev| {
                prev.native_id != native_id
                    || (prev.fg_pid.is_some() && fg_pid.is_some() && prev.fg_pid != fg_pid)
            });
            let entry = tracker.entry(term_key.clone()).or_insert_with(|| {
                StandaloneOverlimitEntry {
                    native_id: native_id.clone(),
                    fg_pid,
                    since_ms: now_ms,
                    last_ratio: ratio,
                }
            });
            if identity_changed {
                *entry = StandaloneOverlimitEntry {
                    native_id: native_id.clone(),
                    fg_pid,
                    since_ms: now_ms,
                    last_ratio: ratio,
                };
            } else {
                entry.last_ratio = ratio;
                if entry.fg_pid.is_none() {
                    entry.fg_pid = fg_pid;
                }
            }
            if now_ms - entry.since_ms >= badge_delay {
                out.push(RotateOverThresholdItem {
                    scope: Some(Some("standalone".to_string())),
                    project: Some(None),
                    dir: Some(None),
                    role: Some(None),
                    hc_term: Some(Some(
                        snap.name.clone().unwrap_or_else(|| term_key.clone()),
                    )),
                    address: Some(Some(term_key.clone())),
                    engine: Some(Some(engine.clone())),
                    ratio: Some(Some(ratio)),
                    since_ms: entry.since_ms,
                    extra: Default::default(),
                });
            }
        } else if ratio < 1.0 {
            tracker.remove(&term_key);
        }
    }
    if list_ok {
        let mut tracker = standalone_overlimit_tracker()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        tracker.retain(|key, _| seen_panes.contains(key));
    }
    out
}

/// JS `readMail(root, role, id)`: queue → delivered → dead lookup.
pub fn read_mail_file(root: &Path, role: &str, id: &str) -> Option<Value> {
    codinghub_mail::mail::read_mail(root, role, id)
}

/// Checked form of [`transition_mail`]: a patch write failure is
/// `Err(..)`, never flattened into `None` (C1475 §3.3).
pub fn transition_mail_checked(
    root: &Path,
    role: &str,
    id: &str,
    patch: &Value,
) -> Result<Option<Value>, String> {
    let patch_map = patch.as_object().cloned().unwrap_or_default();
    codinghub_mail::mail::transition_mail(root, role, id, patch_map, None)
        .map_err(|e| e.message)
}

/// JS `transitionMail(root, role, id, patch)` same-directory form,
/// delegated to `codinghub_mail::mail::transition_mail`. Returns the
/// merged record, `None` when no box holds the id or the
/// terminal-state guard refuses the patch.
///
/// Compatibility wrapper with its original signature; success-`
/// critical paths use [`transition_mail_checked`].
pub fn transition_mail(
    root: &Path,
    role: &str,
    id: &str,
    patch: &Value,
) -> Option<Value> {
    transition_mail_checked(root, role, id, patch).unwrap_or_default()
}

/// JS `kickMail(root, role)` file effect via
/// `codinghub_mail::mail::kick_mail` (the `.kick` stamp uses the
/// mail crate clock; `now_ms` is retained for signature parity).
pub fn kick_mail_file(root: &Path, role: &str, _now_ms: i64) {
    let _ = codinghub_mail::mail::kick_mail(root, role);
}

/// JS `releaseHeldRotateLetters(projectRoot, role, {kick})`. A
/// letter counts as released only when its hold-clearing transition
/// actually lands: on any transition failure the letter is skipped
/// untouched (its hold/notified markers stay on disk) and never
/// counted, and the kick fires only for genuinely released mail.
pub fn release_held_rotate_letters(
    root: &Path,
    role: &str,
    kick_fn: Option<&KickFnInner>,
) -> usize {
    let mut released = 0usize;
    for letter in list_queue(root, role) {
        if letter.get("holdReason").and_then(Value::as_str) != Some("awaiting_rotate") {
            continue;
        }
        let Some(id) = letter
            .get("id")
            .and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(js_to_string(&Value::Number(n.clone()))),
                _ => None,
            })
        else {
            continue;
        };
        let patch = Value::Object(Map::from_iter([
            ("holdReason".to_string(), Value::Null),
            ("holdSince".to_string(), Value::Null),
            ("lastNotifyAttemptAt".to_string(), Value::Null),
        ]));
        if matches!(transition_mail_checked(root, role, &id, &patch), Ok(Some(_))) {
            released += 1;
        }
        // Failed transition: skip this letter — not counted as
        // released, markers untouched on disk.
    }
    if released > 0 && let Some(kick) = kick_fn {
        kick(root, role);
    }
    released
}

// ---------------------------------------------------------------------------
// Rotate lock subset (rotate.mjs readRotateLock / writeRotateLock /
// isRoleRotating / flushInboxQueue-shaped outcomes)
// ---------------------------------------------------------------------------

/// JS `readRotateLock(root, role)`: JSON object with integer `pid`
/// and string `phase`, else `None`.
///
/// C1475 §2.4: the watchdog no longer keeps its own lock-file
/// reader/writer — both delegate to the unified
/// `crate::rotate::lock` implementation (single path, single
/// atomic-write discipline). These wrappers keep their original
/// signatures for compatibility; success-critical watchdog paths
/// call `crate::rotate::lock::write_rotate_lock` directly so a
/// write failure surfaces as an error instead of a swallowed merge.
pub fn read_rotate_lock(root: &Path, role: &str) -> Option<Value> {
    crate::rotate::lock::read_rotate_lock(root, role)
}

/// JS `writeRotateLock(root, role, patch)`: patch-merge over the
/// existing lock (or patch as the whole lock), pretty-write.
///
/// Compatibility wrapper over `crate::rotate::lock::write_rotate_lock`:
/// on write failure it returns the merged value it attempted (the
/// historical shape), while checked callers use the Result form.
pub fn write_rotate_lock(root: &Path, role: &str, patch: &Value) -> Value {
    match crate::rotate::lock::write_rotate_lock(root, role, patch) {
        Ok(v) => v,
        Err(_) => {
            let mut next =
                read_rotate_lock(root, role).unwrap_or_else(|| Value::Object(Map::new()));
            if let (Some(dst), Some(src)) = (next.as_object_mut(), patch.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            next
        }
    }
}

fn proc_pid_alive(pid: i64, proc_root: &Path) -> bool {
    if pid <= 0 {
        return false;
    }
    if proc_root.join(pid.to_string()).is_dir() {
        return true;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, 0) == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// JS `isRoleRotating(root, role, termLabels, opts)` (sync core with
/// the watchdog's clock/proc-root): lifecycle label first, then lock
/// `blocked`, then the switching/awaiting_new deadlock window with a
/// dead lock-holder pid.
pub fn is_role_rotating(
    root: &Path,
    role: &str,
    term_labels: &BTreeMap<String, String>,
    settings: &RotateSettings,
    now_ms: i64,
    proc_root: &Path,
) -> Option<&'static str> {
    let life = term_labels.get(LIFECYCLE_LABEL).map(String::as_str);
    if life == Some("rotating_blocked") {
        return Some("rotating_blocked");
    }
    if life != Some("rotating") {
        return None;
    }
    let lock = read_rotate_lock(root, role);
    if lock
        .as_ref()
        .and_then(|l| l.get("blocked"))
        .is_some_and(|v| v.as_bool() == Some(true))
    {
        return Some("rotating_blocked");
    }
    // Legacy portal state (C1475 §4.2): phase `rotate_failed`
    // maps to `rotating_blocked`, never a healthy rotating.
    if lock
        .as_ref()
        .and_then(|l| l.get("phase"))
        .and_then(Value::as_str)
        == Some("rotate_failed")
    {
        return Some("rotating_blocked");
    }
    if let Some(lock) = &lock
        && lock.get("phase").and_then(Value::as_str).is_some_and(crate::rotate::lock::is_switch_deadlock_phase)
    {
        let pid = lock.get("pid").and_then(Value::as_i64).unwrap_or(0);
        // C1475 §2.4: recorded startTime mismatch proves PID reuse —
        // the holder is not alive even if the pid currently exists.
        let alive = proc_pid_alive(pid, proc_root)
            && crate::rotate::lock::lock_pid_start_matches(lock, proc_root);
        let started = lock
            .get("phaseStartedAt")
            .or_else(|| lock.get("startedAt"))
            .and_then(js_to_number)
            .unwrap_or(0.0) as i64;
        if now_ms - started >= settings.switch_deadlock_min * MIN_MS && !alive {
            return Some("rotating_blocked");
        }
    }
    Some("rotating")
}

// ---------------------------------------------------------------------------
// Routing + protocol message + sendTyped (MailSender-backed)
// ---------------------------------------------------------------------------

/// JS `nativeIdForRole(toRole, rosterArg)`.
pub fn native_id_for_role(to_role: &str, roster: Option<&roster_mod::Roster>) -> Option<String> {
    let member = roster?.members.iter().find(|m| m.role == to_role || m.name == to_role);
    normalize_native_id(member.and_then(|m| m.native_id.as_deref()))
}

/// Structured routing flags (JS `mailRoutingFlags`).
#[derive(Debug, Clone, PartialEq)]
pub struct MailRoutingFlags {
    /// Urgent delivery.
    pub urgent: bool,
    /// Bound to the recipient's current native session.
    pub session_scoped: bool,
    /// Bound native session id, when session-scoped and known.
    pub bound_native_id: Option<String>,
}

/// JS `mailRoutingFlags(type, code, toRole, rosterArg)`.
pub fn mail_routing_flags(
    mail_type: Option<&str>,
    code: Option<&str>,
    to_role: &str,
    roster: Option<&roster_mod::Roster>,
) -> MailRoutingFlags {
    let urgent = matches!(mail_type, Some("watchdog_inquiry") | Some("watchdog_alert"));
    let session_scoped = mail_type == Some("watchdog_inquiry")
        || (mail_type == Some("watchdog_alert")
            && SESSION_SCOPED_ALERT_CODES.contains(&code.unwrap_or_default()));
    let bound_native_id = if session_scoped {
        native_id_for_role(to_role, roster)
    } else {
        None
    };
    MailRoutingFlags {
        urgent,
        session_scoped,
        bound_native_id,
    }
}

/// JS `mailRoutingArgs(type, code, toRole, rosterArg)`.
pub fn mail_routing_args(
    mail_type: Option<&str>,
    code: Option<&str>,
    to_role: &str,
    roster: Option<&roster_mod::Roster>,
) -> Vec<String> {
    let flags = mail_routing_flags(mail_type, code, to_role, roster);
    let code_str = code.map(str::trim).unwrap_or_default();
    let mut args = Vec::new();
    if !code_str.is_empty() {
        args.push("--system-code".to_string());
        args.push(code_str.to_string());
    }
    if flags.urgent {
        args.push("--urgent".to_string());
    }
    if flags.session_scoped {
        args.push("--session-scoped".to_string());
    }
    if let Some(bound) = &flags.bound_native_id {
        args.push("--bound-native-id".to_string());
        args.push(bound.clone());
    }
    args
}

fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
}

fn redact_metric_secrets(text: &str) -> String {
    static RES: std::sync::OnceLock<Vec<(regex::Regex, &'static str)>> = std::sync::OnceLock::new();
    let res = RES.get_or_init(|| {
        vec![
            (regex::Regex::new(r#"(?i)(^|[^A-Za-z0-9_-])[A-Za-z0-9_-]*(?:access[_-]?token|refresh[_-]?token|id[_-]?token|auth[_-]?token|client[_-]?secret|api[_-]?key|password|passwd|secret|token)\b\s*[=:]\s*[^\s,;'"<>]+"#).unwrap(), "${1}[REDACTED]"),
            (regex::Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").unwrap(), "[REDACTED]"),
            (regex::Regex::new(r"(?i)\b(?:sk|pk|pat)[-_][A-Za-z0-9_-]{4,}").unwrap(), "[REDACTED]"),
            (regex::Regex::new(r"(?i)\buser_[A-Za-z0-9_-]{6,}").unwrap(), "[REDACTED]"),
        ]
    });
    let mut out = text.to_string();
    for (re, rep) in res {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

/// JS protocol.mjs `sanitizeMetric`.
pub fn sanitize_metric(raw: Option<&str>) -> String {
    let Some(raw) = raw.filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let collapsed: String = raw
        .chars()
        .map(|c| if matches!(c, '\r' | '\n' | '\t') { ' ' } else { c })
        .collect();
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let redacted = redact_metric_secrets(trimmed);
    if redacted.encode_utf16().count() > 64 {
        format!("{}...", js_slice(&redacted, 61))
    } else {
        redacted
    }
}

/// The watchdog branch of protocol.mjs `buildProtocolMessage`:
/// builds the signed body for `watchdog_inquiry` / `watchdog_revived`
/// / `watchdog_alert` sends from `--type/--code/--role/--metric`
/// args, rendering through the shared system-prompt catalog.
/// Returns the JS `{ok:false, error}` text as `Err`.
pub fn build_watchdog_protocol_message(
    to_role: &str,
    type_args: &[String],
) -> Result<String, String> {
    let mail_type = arg_value(type_args, "--type");
    let code = arg_value(type_args, "--code");
    let role_val = arg_value(type_args, "--role");
    let metric = arg_value(type_args, "--metric");
    let target_name = role_val.filter(|s| !s.is_empty()).unwrap_or(to_role);
    let render = |prompt_code: &str, vars: Vec<(String, String)>| -> Result<String, String> {
        let vars: std::collections::BTreeMap<String, String> = vars.into_iter().collect();
        codinghub_project::system_prompts::render_system_prompt(
            prompt_code,
            &vars,
            &codinghub_project::system_prompts::RenderOptions::default(),
        )
        .map_err(|e| e.message.clone())
    };
    let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
    match mail_type {
        Some("watchdog_inquiry") => {
            let body = render("watchdog_inquiry", vec![pair("seat", target_name)])?;
            Ok(format!("[from: watchdog] {body}"))
        }
        Some("watchdog_revived") => {
            let body = render("watchdog_revived", vec![pair("seat", target_name)])?;
            Ok(format!("[from: watchdog] {body}"))
        }
        Some("watchdog_alert") => {
            let m = sanitize_metric(metric);
            let metric_note_colon = if m.is_empty() {
                String::new()
            } else {
                format!("：{m}")
            };
            let metric_note_paren = if m.is_empty() {
                String::new()
            } else {
                format!("（{m}）")
            };
            let code_str = code.unwrap_or_default();
            let (prompt_code, vars): (&str, Vec<(String, String)>) = match code_str {
                "broken" => ("watchdog_broken", vec![pair("seat", target_name)]),
                "survivor" => ("watchdog_survivor", vec![pair("seat", target_name)]),
                "down" => ("watchdog_down", vec![pair("seat", target_name)]),
                "revived" => ("watchdog_alert_revived", vec![pair("seat", target_name)]),
                "reconcile" => (
                    "watchdog_reconcile",
                    vec![pair("seat", target_name), pair("metric", &m)],
                ),
                "all_paused" => ("watchdog_all_paused", vec![]),
                "blocked" => (
                    "watchdog_blocked",
                    vec![
                        pair("seat", target_name),
                        pair("metric", &m),
                        pair("metric_note", &metric_note_colon),
                    ],
                ),
                "stuck" => ("watchdog_stuck", vec![pair("seat", target_name)]),
                "false_idle" => (
                    "watchdog_false_idle",
                    vec![
                        pair("seat", target_name),
                        pair("metric", &m),
                        pair("metric_note", &metric_note_paren),
                    ],
                ),
                "rss_high" => (
                    "watchdog_rss_high",
                    vec![pair("seat", target_name), pair("metric", &m)],
                ),
                "rotate_warn" => (
                    "rotate_warn",
                    vec![pair("seat", target_name), pair("metric", &m)],
                ),
                "rotate_advise" => (
                    "rotate_advise",
                    vec![pair("seat", target_name), pair("metric", &m)],
                ),
                "rotate_require" => (
                    "rotate_require",
                    vec![pair("seat", target_name), pair("metric", &m)],
                ),
                "rotate_required_leader" => (
                    "rotate_required_leader",
                    vec![pair("seat", target_name), pair("metric", &m)],
                ),
                "rotate_blocked" => (
                    "rotate_blocked",
                    vec![
                        pair("seat", target_name),
                        pair("metric", &m),
                        pair("metric_note", &metric_note_paren),
                    ],
                ),
                "rotate_retry" => (
                    "rotate_retry",
                    vec![pair("seat", target_name), pair("metric", &m)],
                ),
                "seat_error" => (
                    "seat_error",
                    vec![
                        pair("seat", target_name),
                        pair("metric", &m),
                        pair("metric_note", &metric_note_colon),
                    ],
                ),
                "rotate_escalate" => (
                    "rotate_escalate",
                    vec![
                        pair("seat", target_name),
                        pair("metric", &m),
                        pair("metric_note", &metric_note_colon),
                    ],
                ),
                other => {
                    return Err(format!("未知 watchdog_alert --code \"{other}\""));
                }
            };
            let body = render(prompt_code, vars)?;
            if code_str == "all_paused" {
                Ok(body)
            } else {
                Ok(format!("[from: watchdog] {body}"))
            }
        }
        Some(other) => Err(format!("watchdog 不支持的 --type \"{other}\"")),
        None => Err(
            "watchdog 调用须使用 --type watchdog_inquiry | watchdog_alert | watchdog_revived"
                .to_string(),
        ),
    }
}

/// Context for [`deliver_agent_mail`] (JS `deliverAgentMail` ctx).
pub struct DeliverAgentMailCtx<'a> {
    /// Project root.
    pub root: PathBuf,
    /// Roster for routing flags.
    pub roster: Option<&'a roster_mod::Roster>,
    /// Mail gateway (final assembly mails through this trait).
    pub mail_sender: &'a (dyn crate::traits::MailSender + 'a),
}

/// JS `deliverAgentMail(toRole, typeArgs, ctx)`: S-mode system-letter
/// delivery — protocol-signed body via the `MailSender`, then kick.
/// Returns the letter id, `None` on build/send failure.
pub fn deliver_agent_mail(
    to_role: &str,
    type_args: &[String],
    ctx: &DeliverAgentMailCtx<'_>,
) -> Option<String> {
    let code = arg_value(type_args, "--code").map(str::to_string);
    let signed = match build_watchdog_protocol_message(to_role, type_args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("S 模式 system 信构建失败（{to_role}）：{e}");
            return None;
        }
    };
    let sender = ctx.mail_sender;
    let flags = mail_routing_flags(Some("watchdog_alert"), code.as_deref(), to_role, ctx.roster);
    let system_code = code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let request = crate::traits::OutboundMailRequest {
        project_root: ctx.root.clone(),
        from: "watchdog".to_string(),
        to: to_role.to_string(),
        body: signed,
        mail_type: Some("watchdog_alert".to_string()),
        idempotency_key: None,
        urgent: flags.urgent,
        session_scoped: flags.session_scoped,
        bound_native_id: flags.bound_native_id,
        system_code,
        bypass_rotate_queue: false,
        system: true,
    };
    match sender.send_mail(&request) {
        Ok(sent) => {
            let _ = sender.kick_mail(&ctx.root, to_role);
            Some(sent.mail_id)
        }
        Err(e) => {
            eprintln!(
                "S 模式 system 信入局失败（{to_role}）：{}",
                js_slice(e.message(), 120)
            );
            None
        }
    }
}

/// Context for [`send_typed_with_context`] (JS `sendTypedWithContext`).
pub struct SendTypedContext<'a> {
    /// Project root (JS ctx root / CLI global).
    pub root: PathBuf,
    /// S-mode flag.
    pub is_s_mode: bool,
    /// Roster for routing flags.
    pub roster: Option<&'a roster_mod::Roster>,
    /// Mail gateway for M-mode sends.
    pub mail_sender: &'a (dyn crate::traits::MailSender + 'a),
    /// JS `process.env.WATCHDOG_NO_SEND` truthiness.
    pub no_send: bool,
}

/// JS `sendTypedWithContext(toRole, typeArgs, ctx)`: NO_SEND echoes
/// and drops; S mode / human targets log to the ledger path (S-mode
/// agent codes additionally enter the mailbox as system letters);
/// M-mode agent sends go through the `MailSender` with the
/// protocol-signed body. Returns the letter id when one was minted.
pub fn send_typed_with_context(
    to_role: &str,
    type_args: &[String],
    ctx: &SendTypedContext<'_>,
) -> Option<String> {
    if ctx.no_send {
        println!("[NO_SEND] → {to_role}: {}", type_args.join(" "));
        return None;
    }
    let joined = type_args.join(" ");
    if ctx.is_s_mode || to_role == "human" {
        println!("[报 human→账本] {joined}");
        if ctx.is_s_mode && to_role != "human" {
            let code = arg_value(type_args, "--code").unwrap_or_default();
            if S_MODE_MAIL_ALERT_CODES.contains(&code) {
                let root = ctx.root.clone();
                return deliver_agent_mail(
                    to_role,
                    type_args,
                    &DeliverAgentMailCtx {
                        root,
                        roster: ctx.roster,
                        mail_sender: ctx.mail_sender,
                    },
                );
            }
        }
        return None;
    }
    let sender = ctx.mail_sender;
    let root = &ctx.root;
    let signed = match build_watchdog_protocol_message(to_role, type_args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("告警投递失败（{to_role}）：{e}");
            return None;
        }
    };
    let mail_type = arg_value(type_args, "--type").map(str::to_string);
    let code = arg_value(type_args, "--code").map(str::to_string);
    let flags = mail_routing_flags(mail_type.as_deref(), code.as_deref(), to_role, ctx.roster);
    let system_code = code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let request = crate::traits::OutboundMailRequest {
        project_root: root.clone(),
        from: "watchdog".to_string(),
        to: to_role.to_string(),
        body: signed,
        mail_type,
        idempotency_key: None,
        urgent: flags.urgent,
        session_scoped: flags.session_scoped,
        bound_native_id: flags.bound_native_id,
        system_code,
        // JS M-mode sendTyped spawns send.mjs with
        // --bypass-rotate-queue, which also marks the letter system.
        bypass_rotate_queue: true,
        system: true,
    };
    match sender.send_mail(&request) {
        Ok(sent) => {
            let _ = sender.kick_mail(root, to_role);
            Some(sent.mail_id)
        }
        Err(e) => {
            eprintln!("告警投递失败（{to_role}）：{}", e.message());
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Pure decision functions (1:1)
// ---------------------------------------------------------------------------

fn parse_reset_iso_candidate(raw: &str, now_ms: i64) -> Option<i64> {
    // JS Date.parse(iso.replace(' ', 'T')) for the regex-captured shape
    // YYYY-MM-DD[T ]H:MM[:SS][Z|±HH:MM|±HHMM]. Naive forms are local.
    let normalized = raw.replacen(' ', "T", 1);
    let bytes = normalized.as_bytes();
    if bytes.len() < 14 {
        return None;
    }
    let year = digits_at(bytes, 0, 4)? as i32;
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    let month = digits_at(bytes, 5, 2)? as u32;
    let day = digits_at(bytes, 8, 2)? as u32;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    if bytes.get(10) != Some(&b'T') && bytes.get(10) != Some(&b't') {
        return None;
    }
    let rest = &normalized[11..];
    // Split trailing zone suffix.
    let (time_part, tz_offset_minutes) = split_tz_suffix(rest)?;
    let tbytes = time_part.as_bytes();
    // H:MM[:SS] with 1-2 digit hour.
    let colon = tbytes.iter().position(|b| *b == b':')?;
    let hour_str = &time_part[..colon];
    if hour_str.len() > 2 || hour_str.is_empty() || !hour_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: i64 = hour_str.parse().ok()?;
    let after = &time_part[colon + 1..];
    if after.len() < 2 || !after[..2].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let minute: i64 = after[..2].parse().ok()?;
    let mut second: i64 = 0;
    if after.len() > 2 {
        if after.as_bytes().get(2) != Some(&b':')
            || after.len() < 5
            || !after[3..5].bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        second = after[3..5].parse().ok()?;
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    use chrono::{NaiveDate, TimeZone};
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let naive = date.and_hms_opt(hour as u32, minute as u32, second as u32)?;
    let ts = match tz_offset_minutes {
        Some(offset) => naive.and_utc().timestamp_millis() - offset * 60_000,
        None => {
            let local = chrono::Local.from_local_datetime(&naive);
            match local {
                chrono::LocalResult::Single(dt) => dt.timestamp_millis(),
                chrono::LocalResult::Ambiguous(dt, _) => dt.timestamp_millis(),
                chrono::LocalResult::None => return None,
            }
        }
    };
    if ts > now_ms && ts <= now_ms + 24 * 3_600_000 {
        Some(ts)
    } else {
        None
    }
}

fn split_tz_suffix(rest: &str) -> Option<(&str, Option<i64>)> {
    if let Some(stripped) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        return Some((stripped, Some(0)));
    }
    let bytes = rest.as_bytes();
    if bytes.len() >= 6 {
        let tail = &rest[rest.len() - 6..];
        let tb = tail.as_bytes();
        if (tb[0] == b'+' || tb[0] == b'-') && tb.get(3) == Some(&b':') {
            let oh = digits_at(tb, 1, 2)?;
            let om = digits_at(tb, 4, 2)?;
            if oh > 23 || om > 59 {
                return None;
            }
            let sign = if tb[0] == b'-' { -1 } else { 1 };
            return Some((&rest[..rest.len() - 6], Some(sign * (oh * 60 + om))));
        }
    }
    if bytes.len() >= 5 {
        let tail = &rest[rest.len() - 5..];
        let tb = tail.as_bytes();
        if (tb[0] == b'+' || tb[0] == b'-')
            && let (Some(oh), Some(om)) = (digits_at(tb, 1, 2), digits_at(tb, 3, 2))
        {
                if oh > 23 || om > 59 {
                    return None;
                }
                let sign = if tb[0] == b'-' { -1 } else { 1 };
                return Some((&rest[..rest.len() - 5], Some(sign * (oh * 60 + om))));
        }
    }
    Some((rest, None))
}

/// JS false-idle age: `NOW - (sf.mtimeMs || NOW)` — a missing
/// status file (mtime reads `0`) ages as `0` minutes, never as the
/// whole epoch span.
pub fn status_file_age_min(now_ms: i64, mtime_ms: i64) -> i64 {
    let base = if mtime_ms == 0 { now_ms } else { mtime_ms };
    ((now_ms - base) as f64 / MIN_MS as f64).round() as i64
}

/// JS `parseHalfDeadResetUntilMs(text, nowMs)`: ISO absolute reset,
/// relative `in Xh Ym`, then today-at-HH:MM (rolling +24h) forms; only
/// future instants within 24h qualify.
pub fn parse_half_dead_reset_until_ms(text: &str, now_ms: i64) -> Option<i64> {
    let raw = text;
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_lowercase();
    // 1) absolute ISO after a reset keyword.
    if let Some(ts) = find_iso_reset(&lower, raw, now_ms) {
        return Some(ts);
    }
    // 2) relative "resets in 2h 15m".
    if let Some(ts) = find_relative_reset(&lower, now_ms) {
        return Some(ts);
    }
    // 3) HH:MM[:SS] today (local), rolling to tomorrow when past.
    find_hm_reset(&lower, now_ms)
}

/// All keyword ends in left-to-right position order (JS regex
/// scanning semantics: the engine advances past a keyword whose
/// capture fails and tries the next position).
fn reset_keyword_ends(lower: &str) -> Vec<usize> {
    const KWS: [&str; 6] = ["resets", "reset", "try again", "available", "after", "until"];
    let mut found: Vec<(usize, usize, usize)> = Vec::new();
    for (order, kw) in KWS.iter().enumerate() {
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(kw) {
            let start = from + rel;
            let after_kw = start + kw.len();
            let rest = &lower[after_kw..];
            let trimmed = rest.trim_start();
            let skipped = rest.len() - trimmed.len();
            if skipped > 0 {
                let mut end = after_kw + skipped;
                if let Some(at_rest) = lower[end..].strip_prefix("at") {
                    let at_trimmed = at_rest.trim_start();
                    if at_rest.len() > at_trimmed.len() {
                        end += 2 + (at_rest.len() - at_trimmed.len());
                    }
                }
                found.push((start, order, end));
            }
            from = after_kw;
        }
    }
    found.sort();
    let mut ends: Vec<usize> = Vec::new();
    for (_, _, end) in found {
        if !ends.contains(&end) {
            ends.push(end);
        }
    }
    ends
}

fn find_iso_reset(lower: &str, _raw: &str, now_ms: i64) -> Option<i64> {
    for start in reset_keyword_ends(lower) {
    let candidate = &lower[start..];
    // \d{4}-\d{2}-\d{2}[T\s]\d{1,2}:\d{2}(?::\d{2})?(?:[Zz]|[+-]\d{2}:?\d{2})?
    let bytes = candidate.as_bytes();
    if bytes.len() < 15 {
        continue;
    }
    // The JS regex capture is anchored right after the keyword
    // (and optional "at"), so the candidate must start with the date.
    let sb = bytes;
    if sb.len() >= 10
        && digits_at(sb, 0, 4).is_some()
        && sb.get(4) == Some(&b'-')
        && digits_at(sb, 5, 2).is_some()
        && sb.get(7) == Some(&b'-')
        && digits_at(sb, 8, 2).is_some()
        && matches!(sb.get(10), Some(b'T') | Some(b't') | Some(b' '))
    {
        let token = grab_iso_token(candidate);
        return parse_reset_iso_candidate(token, now_ms);
    }
    }
    None
}

fn grab_iso_token(slice: &str) -> &str {
    // YYYY-MM-DD<sep>H:MM[:SS][tz]
    let bytes = slice.as_bytes();
    let mut idx = 11usize; // after date + separator
    // hour 1-2 digits
    let hour_start = idx;
    while idx < bytes.len() && bytes[idx].is_ascii_digit() && idx - hour_start < 2 {
        idx += 1;
    }
    if bytes.get(idx) == Some(&b':') {
        idx += 1;
        let min_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() && idx - min_start < 2 {
            idx += 1;
        }
        if bytes.get(idx) == Some(&b':') {
            idx += 1;
            let sec_start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() && idx - sec_start < 2 {
                idx += 1;
            }
        }
    }
    if matches!(bytes.get(idx), Some(b'Z') | Some(b'z')) {
        idx += 1;
    } else if matches!(bytes.get(idx), Some(b'+') | Some(b'-')) {
        idx += 1;
        let tz_start = idx;
        // HH[:]MM — up to 5 more chars (2 digits, optional colon, 2 digits)
        let mut seen_colon = false;
        while idx < bytes.len() && idx - tz_start < 5 {
            let c = bytes[idx];
            if c == b':' && !seen_colon {
                seen_colon = true;
                idx += 1;
            } else if c.is_ascii_digit() {
                idx += 1;
            } else {
                break;
            }
        }
    }
    &slice[..idx]
}

fn find_relative_reset(lower: &str, now_ms: i64) -> Option<i64> {
    // /(?:resets?|try again|available)\s+in\s+(?:(\d+)\s*(?:h|hr|hrs|hour|hours))?\s*(?:(\d+)\s*(?:m|min|mins|minute|minutes))?/i
    // JS regex scanning is left-to-right over the whole text: when
    // several duration claims appear, the earliest match in the text
    // wins (not the earliest keyword in a fixed keyword order), and
    // a keyword not followed by `in <amount>` is skipped over.
    let mut starts: Vec<(usize, usize)> = Vec::new();
    for kw in ["resets", "reset", "try again", "available"] {
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(kw) {
            let start = from + rel;
            starts.push((start, start + kw.len()));
            from = start + kw.len();
        }
    }
    starts.sort();
    starts.dedup();
    for (kw_start, kw_end) in starts {
        let _ = kw_start;
        let rest = &lower[kw_end..];
        let trimmed = rest.trim_start();
        if trimmed.len() == rest.len() {
            continue;
        }
        let Some(in_rest) = trimmed.strip_prefix("in") else {
            continue;
        };
        if !in_rest.starts_with(|c: char| c.is_whitespace()) {
            continue;
        }
        let body = in_rest.trim_start();
        let (hrs, after_h) = take_unit_amount(body, &["hours", "hour", "hrs", "hr", "h"]);
        let (mins, _) = take_unit_amount(
            after_h.trim_start(),
            &["minutes", "minute", "mins", "min", "m"],
        );
        if hrs.is_none() && mins.is_none() {
            continue;
        }
        let delta = (hrs.unwrap_or(0) * 60 + mins.unwrap_or(0)) * MIN_MS;
        if delta > 0 && delta <= 24 * 3_600_000 {
            return Some(now_ms + delta);
        }
        return None;
    }
    None
}

fn take_unit_amount<'a>(text: &'a str, units: &[&str]) -> (Option<i64>, &'a str) {
    let digits_end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    if digits_end == 0 {
        return (None, text);
    }
    let amount: i64 = match text[..digits_end].parse() {
        Ok(v) => v,
        Err(_) => return (None, text),
    };
    let rest = text[digits_end..].trim_start();
    for unit in units {
        if let Some(after) = rest.strip_prefix(unit) {
            // No word-boundary requirement: JS allows the composite
            // `2h30m` / `2hours30minutes` forms where the minutes
            // amount follows the hour unit immediately.
            return (Some(amount), after);
        }
    }
    (None, text)
}

fn find_hm_reset(lower: &str, now_ms: i64) -> Option<i64> {
    for start in reset_keyword_ends(lower) {
    let candidate = &lower[start..];
    let bytes = candidate.as_bytes();
    // (\d{1,2}):(\d{2})(?:\s*(AM|PM))? — anchored at the candidate
    // start, exactly like the JS regex after the keyword.
    let mut idx = 0usize;
    while idx < bytes.len() && bytes[idx].is_ascii_digit() && idx < 2 {
        idx += 1;
    }
    if idx == 0 || bytes.get(idx) != Some(&b':') {
        continue;
    }
    let hour: i64 = candidate[..idx].parse().ok()?;
    let mm_start = idx + 1;
    if mm_start + 2 > bytes.len()
        || !bytes[mm_start].is_ascii_digit()
        || !bytes[mm_start + 1].is_ascii_digit()
    {
        continue;
    }
    let minute: i64 = candidate[mm_start..mm_start + 2].parse().ok()?;
    let tail = candidate[mm_start + 2..].trim_start();
    let mut hh = hour;
    if tail.starts_with("pm") && hh < 12 {
        hh += 12;
    } else if tail.starts_with("am") && hh == 12 {
        hh = 0;
    }
    if !(0..=23).contains(&hh) || !(0..=59).contains(&minute) {
        return None;
    }
    use chrono::TimeZone;
    let base = chrono::Local
        .timestamp_millis_opt(now_ms)
        .single()
        .unwrap_or_else(chrono::Local::now);
    let naive = base.date_naive().and_hms_opt(hh as u32, minute as u32, 0)?;
    let mut t = match chrono::Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => dt.timestamp_millis(),
        chrono::LocalResult::Ambiguous(dt, _) => dt.timestamp_millis(),
        chrono::LocalResult::None => return None,
    };
    if t <= now_ms {
        t += 86_400_000;
    }
    if t > now_ms && t <= now_ms + 24 * 3_600_000 {
        return Some(t);
    }
    }
    None
}

/// Half-dead screen hit (JS `hit` from `matchHalfDeadScreen`).
#[derive(Debug, Clone, PartialEq)]
pub struct HalfDeadHit {
    /// Rule pattern text.
    pub pattern: String,
    /// Matched screen line (may be empty → pattern is the summary).
    pub line: String,
    /// Whether the screen matched.
    pub matched: bool,
}

/// Options for [`evaluate_half_dead_alert`] (JS `opts`).
#[derive(Debug, Clone, Default)]
pub struct HalfDeadOpts {
    /// Tick clock override (JS `opts.nowMs`, default tick NOW).
    pub now_ms: Option<i64>,
    /// Blocked cooldown minutes (JS `opts.blockedCooldownMin ?? 60`).
    pub blocked_cooldown_min: Option<f64>,
    /// Full screen text for reset-time parsing (JS `opts.screenText`).
    pub screen_text: Option<String>,
}

/// Outcome of [`evaluate_half_dead_alert`].
#[derive(Debug, Clone, PartialEq)]
pub struct HalfDeadOutcome {
    /// `alert` / `suppress` / `cleared` / `none`.
    pub action: &'static str,
    /// Dedup key (`role|pattern`), when matched.
    pub key: Option<String>,
    /// Trimmed summary line, when matched.
    pub summary: Option<String>,
}

/// JS `evaluateHalfDeadAlert(role, hit, st, opts)`: per-(role,pattern)
/// dedup inside the cooldown/reset window; a non-hit clears a prior
/// key exactly once.
pub fn evaluate_half_dead_alert(
    role: &str,
    hit: Option<&HalfDeadHit>,
    st: &mut Value,
    opts: &HalfDeadOpts,
    default_now_ms: i64,
) -> HalfDeadOutcome {
    let now_ms = opts.now_ms.unwrap_or(default_now_ms);
    let cooldown_min = opts.blocked_cooldown_min.unwrap_or(60.0);
    let cooldown_ms = (60.0_f64 * MIN_MS as f64).max(
        (if cooldown_min.is_finite() && cooldown_min > 0.0 {
            cooldown_min
        } else {
            60.0
        }) * MIN_MS as f64,
    ) as i64;
    if hit.is_some_and(|h| h.matched) {
        let hit = hit.expect("checked");
        let key = format!("{role}|{}", hit.pattern);
        let summary_base = if !hit.line.is_empty() {
            hit.line.as_str()
        } else {
            hit.pattern.as_str()
        };
        let summary = summary_base.trim().to_string();
        let parsed_reset = parse_half_dead_reset_until_ms(
            match &opts.screen_text {
                Some(screen) => format!("{summary}\n{screen}"),
                None => summary.clone(),
            }
            .as_str(),
            now_ms,
        );
        if st_str(st, "halfDeadKey").as_deref() == Some(key.as_str()) {
            let in_cooldown = st_number(st, "halfDeadAlertAt")
                .is_some_and(|at| at.is_finite() && (now_ms as f64 - at) < cooldown_ms as f64);
            let in_reset_window = st_number(st, "halfDeadResetUntilMs")
                .is_some_and(|until| until.is_finite() && (now_ms as f64) < until);
            if in_cooldown || in_reset_window {
                st_set(st, "halfDeadSummary", Value::from(summary.clone()));
                let existing = st_number(st, "halfDeadResetUntilMs");
                if parsed_reset.is_some_and(|p| existing.is_none_or(|e| (p as f64) > e)) {
                    st_set(
                        st,
                        "halfDeadResetUntilMs",
                        parsed_reset.map(Value::from).unwrap_or(Value::Null),
                    );
                }
                return HalfDeadOutcome {
                    action: "suppress",
                    key: Some(key),
                    summary: Some(summary),
                };
            }
        }
        st_set(st, "halfDeadKey", Value::from(key.clone()));
        st_set(st, "halfDeadAlertAt", Value::from(now_ms));
        st_set(st, "halfDeadSummary", Value::from(summary.clone()));
        st_set(
            st,
            "halfDeadResetUntilMs",
            parsed_reset.map(Value::from).unwrap_or(Value::Null),
        );
        return HalfDeadOutcome {
            action: "alert",
            key: Some(key),
            summary: Some(summary),
        };
    }
    if st_present(st, "halfDeadKey") {
        st_set(st, "halfDeadKey", Value::Null);
        st_set(st, "halfDeadSummary", Value::Null);
        st_set(st, "halfDeadAlertAt", Value::Null);
        st_set(st, "halfDeadResetUntilMs", Value::Null);
        return HalfDeadOutcome {
            action: "cleared",
            key: None,
            summary: None,
        };
    }
    HalfDeadOutcome {
        action: "none",
        key: None,
        summary: None,
    }
}

/// Options for [`evaluate_error_state_alert`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ErrorStateOpts {
    /// Sustained-error threshold in ms (JS default 30000; negative or
    /// non-finite falls back to 30000, 0 is honoured).
    pub sustained_ms: Option<i64>,
}

/// Outcome of [`evaluate_error_state_alert`].
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorStateOutcome {
    /// `counting` / `alert` / `suppress` / `cleared` / `none`.
    pub action: &'static str,
    /// Dedup key, when in an error state.
    pub key: Option<String>,
    /// Collapsed 80-char summary, when in an error state.
    pub summary: Option<String>,
    /// Recovery state string for `cleared`.
    pub state: Option<String>,
}

/// JS `evaluateErrorStateAlert(role, state, msg, st, nowMs, opts)`:
/// first sighting only starts the sustained clock; the alert fires
/// once per summary after `sustainedMs`; `state == null` never
/// clears; any other state clears prior error bookkeeping once.
pub fn evaluate_error_state_alert(
    role: &str,
    state: Option<&str>,
    msg: &str,
    st: &mut Value,
    now_ms: i64,
    opts: &ErrorStateOpts,
) -> ErrorStateOutcome {
    if !st.is_object() {
        *st = Value::Object(Map::new());
    }
    let now = now_ms;
    let sustained_ms: i64 = match opts.sustained_ms {
        Some(v) if v >= 0 => v,
        _ => 30_000,
    };
    if state == Some("error") {
        let raw = if msg.trim().is_empty() {
            "unknown_error"
        } else {
            msg
        };
        let summary = js_slice(&redact_metric_secrets(&collapse_whitespace(raw.trim())), 80);
        let key = format!("{role}|{}", js_slice(&summary, 48));
        if !st_bool(st, "seatErrorActive") || !js_number_finite(st, "seatErrorSince") {
            st_set(st, "seatErrorActive", Value::Bool(true));
            st_set(st, "seatErrorSince", Value::from(now));
            return ErrorStateOutcome {
                action: "counting",
                key: Some(key),
                summary: Some(summary),
                state: None,
            };
        }
        let since = st_number(st, "seatErrorSince").unwrap_or(0.0) as i64;
        if now - since < sustained_ms {
            return ErrorStateOutcome {
                action: "none",
                key: Some(key),
                summary: Some(summary),
                state: None,
            };
        }
        if st_str(st, "errorAlertKey").as_deref() != Some(key.as_str()) {
            st_set(st, "errorAlertKey", Value::from(key.clone()));
            st_set(st, "seatErrorKey", Value::from(key.clone()));
            st_set(st, "errorAlertAt", Value::from(now));
            st_set(st, "errorSummary", Value::from(summary.clone()));
            st_set(st, "seatErrorSummary", Value::from(summary.clone()));
            return ErrorStateOutcome {
                action: "alert",
                key: Some(key),
                summary: Some(summary),
                state: None,
            };
        }
        st_set(st, "seatErrorKey", Value::from(key.clone()));
        st_set(st, "seatErrorSummary", Value::from(summary.clone()));
        return ErrorStateOutcome {
            action: "suppress",
            key: Some(key),
            summary: Some(summary),
            state: None,
        };
    }
    let Some(state_str) = state else {
        return ErrorStateOutcome {
            action: "none",
            key: None,
            summary: None,
            state: None,
        };
    };
    if st_bool(st, "seatErrorActive")
        || st_present(st, "seatErrorSince")
        || st_present(st, "errorAlertKey")
        || st_present(st, "seatErrorKey")
    {
        st_set(st, "seatErrorActive", Value::Bool(false));
        st_set(st, "seatErrorSince", Value::Null);
        st_set(st, "seatErrorKey", Value::Null);
        st_set(st, "seatErrorSummary", Value::Null);
        st_set(st, "errorAlertKey", Value::Null);
        st_set(st, "errorAlertAt", Value::Null);
        st_set(st, "errorSummary", Value::Null);
        return ErrorStateOutcome {
            action: "cleared",
            key: None,
            summary: None,
            state: Some(state_str.to_string()),
        };
    }
    ErrorStateOutcome {
        action: "none",
        key: None,
        summary: None,
        state: None,
    }
}

/// JS `watchdogCoreStateMode(env)`: `legacy` only for an explicit
/// (trimmed, case-insensitive) `CODINGHUB_STATE_FOR_WATCHDOG=legacy`;
/// everything else is `core`.
pub fn watchdog_core_state_mode(env: Option<&HashMap<String, String>>) -> &'static str {
    let raw = match env {
        Some(map) => map.get("CODINGHUB_STATE_FOR_WATCHDOG").cloned().unwrap_or_default(),
        None => std::env::var("CODINGHUB_STATE_FOR_WATCHDOG").unwrap_or_default(),
    };
    if raw.trim().eq_ignore_ascii_case("legacy") {
        "legacy"
    } else {
        "core"
    }
}

/// Core seat-state map (JS `fetchCoreSeatStateMap` result).
#[derive(Debug, Clone, Default)]
pub struct CoreSeatStateMap {
    /// Records keyed by seat name.
    pub by_seat: HashMap<String, Value>,
    /// Records keyed by terminal address/name.
    pub by_terminal: HashMap<String, Value>,
    /// Raw seat list.
    pub seats: Vec<Value>,
}

impl CoreSeatStateMap {
    /// JS lookup order: byTerminal(hcTerm) ?? bySeat(role).
    pub fn lookup(&self, role: &str, hc_term: &str) -> Option<&Value> {
        self.by_terminal
            .get(hc_term)
            .or_else(|| self.by_seat.get(role))
    }
}

fn js_truthy_scalar(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JS `fetchCoreSeatStateMap({...})` (sync form): legacy mode returns
/// `None` without any IPC; the core query runs through the injected
/// fetcher `(projectRoot, timeoutMs) -> Option<seats>` where `None`
/// models unreachable/timeout/error. Timeout maths mirror JS
/// (`max(50, Number(timeoutMs) || 800)`).
#[allow(clippy::type_complexity)]
pub fn fetch_core_seat_state_map(
    project_root: Option<&Path>,
    env: Option<&HashMap<String, String>>,
    timeout_ms: Option<i64>,
    fetcher: Option<&dyn Fn(&Path, i64) -> Option<Vec<Value>>>,
) -> Option<CoreSeatStateMap> {
    if watchdog_core_state_mode(env) == "legacy" {
        return None;
    }
    let requested = timeout_ms.unwrap_or(0);
    let ms = if requested == 0 { 800 } else { requested }.max(50);
    let root = project_root.unwrap_or_else(|| Path::new(""));
    let list = fetcher?(root, ms)?;
    let mut by_seat = HashMap::new();
    let mut by_terminal = HashMap::new();
    for rec in &list {
        let Some(obj) = rec.as_object() else {
            continue;
        };
        if let Some(seat) = obj.get("seat").filter(|v| js_truthy_scalar(v)) {
            by_seat.insert(js_to_string(seat), rec.clone());
        }
        if let Some(term) = obj.get("terminal").filter(|v| js_truthy_scalar(v)) {
            by_terminal.insert(js_to_string(term), rec.clone());
        }
        // C1490 §IV.3: also register under the roster terminal
        // *name* (`terminalName`) so name-based lookups hit the
        // same record the address-keyed entry holds.
        if let Some(term_name) = obj.get("terminalName").filter(|v| js_truthy_scalar(v)) {
            by_terminal.insert(js_to_string(term_name), rec.clone());
        }
    }
    Some(CoreSeatStateMap {
        by_seat,
        by_terminal,
        seats: list,
    })
}

/// Legacy (herdr/screen) seat status input for classification.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LegacySeatStatus {
    /// Legacy state label (`idle`/`working`/`done`/`blocked`/…).
    pub state: Option<String>,
    /// Legacy status message.
    pub msg: String,
    /// Status-since timestamp (epoch ms).
    pub status_ms: Option<i64>,
}

/// JS `classifyWatchdogSeatState` verdict.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassifiedSeatState {
    /// Verdict source (`legacy`/`core`/`core_degraded`/`core_unknown`/
    /// `core_unavailable`/`core_fallback`).
    pub source: String,
    /// Effective state after classification.
    pub state: Option<String>,
    /// Effective message.
    pub msg: String,
    /// Core `stateSinceMs` (only the core-working branch carries it).
    pub status_ms: Option<i64>,
    /// Whether a false-idle knock may fire.
    pub allow_false_idle_knock: bool,
    /// Whether the working-timeout inquiry is suppressed.
    pub suppress_working_timeout: bool,
    /// Whether the core signal is degraded/unknown/unavailable.
    pub degraded_or_unknown: bool,
}

fn core_field_str(rec: &Value, key: &str) -> Option<String> {
    rec.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

/// JS `classifyWatchdogSeatState(coreSeatState, legacyStatus, {mode})`
/// (pure): legacy passthrough; core unavailable/degraded/unknown keep
/// the legacy state with knocks suppressed; authoritative core states
/// pass through with their timeout/knock flags.
pub fn classify_watchdog_seat_state(
    core_seat_state: Option<&Value>,
    legacy_status: &LegacySeatStatus,
    mode: &str,
) -> ClassifiedSeatState {
    let leg_state = legacy_status.state.clone();
    let leg_msg = legacy_status.msg.clone();
    if mode == "legacy" {
        return ClassifiedSeatState {
            source: "legacy".to_string(),
            state: leg_state,
            msg: leg_msg,
            status_ms: None,
            allow_false_idle_knock: true,
            suppress_working_timeout: false,
            degraded_or_unknown: false,
        };
    }
    let Some(core) = core_seat_state.filter(|v| v.is_object()) else {
        return ClassifiedSeatState {
            source: "core_unavailable".to_string(),
            state: leg_state,
            msg: leg_msg,
            status_ms: None,
            allow_false_idle_knock: false,
            suppress_working_timeout: false,
            degraded_or_unknown: true,
        };
    };
    let probe_tier = core_field_str(core, "probeTier");
    let core_state_raw = core_field_str(core, "state");
    if probe_tier.as_deref() == Some("degraded") || core_state_raw.as_deref() == Some("unknown") {
        return ClassifiedSeatState {
            source: if probe_tier.as_deref() == Some("degraded") {
                "core_degraded".to_string()
            } else {
                "core_unknown".to_string()
            },
            state: leg_state,
            msg: leg_msg,
            status_ms: None,
            allow_false_idle_knock: false,
            suppress_working_timeout: false,
            degraded_or_unknown: true,
        };
    }
    let st = core_state_raw.unwrap_or_default();
    let base = |source: &str,
                state: &str,
                msg: String,
                status_ms: Option<i64>,
                allow_knock: bool,
                suppress: bool,
                degraded: bool|
     -> ClassifiedSeatState {
        ClassifiedSeatState {
            source: source.to_string(),
            state: Some(state.to_string()),
            msg,
            status_ms,
            allow_false_idle_knock: allow_knock,
            suppress_working_timeout: suppress,
            degraded_or_unknown: degraded,
        }
    };
    match st.as_str() {
        "working" => {
            let since = core.get("stateSinceMs").and_then(Value::as_f64).filter(|v| v.is_finite());
            base("core", "working", leg_msg, since.map(|v| v as i64), false, false, false)
        }
        "idle" => base("core", "idle", leg_msg, None, true, true, false),
        "done" => base("core", "done", leg_msg, None, true, true, false),
        "error" => {
            let msg = core_field_str(core, "errorDetail")
                .filter(|s| !s.is_empty())
                .or_else(|| core_field_str(core, "errorMsg"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if leg_msg.is_empty() {
                        "seat_error".to_string()
                    } else {
                        leg_msg.clone()
                    }
                });
            base("core", "error", msg, None, false, true, false)
        }
        "blocked" => {
            let msg = core_field_str(core, "blockedReason")
                .or_else(|| core_field_str(core, "blockedMsg"))
                .unwrap_or_else(|| leg_msg.clone());
            base("core", "blocked", msg, None, false, true, false)
        }
        "offline" => base("core", "offline", leg_msg, None, false, true, false),
        _ => ClassifiedSeatState {
            source: "core_fallback".to_string(),
            state: leg_state,
            msg: leg_msg,
            status_ms: None,
            allow_false_idle_knock: false,
            suppress_working_timeout: false,
            degraded_or_unknown: true,
        },
    }
}

/// JS `isIdleForRotateOverlimit(coreSeatRec, coreEval, rawS, {mode})`.
pub fn is_idle_for_rotate_overlimit(
    core_seat_rec: Option<&Value>,
    core_eval: &ClassifiedSeatState,
    raw_state: Option<&str>,
    mode: &str,
) -> bool {
    let raw_idle = matches!(raw_state, Some("idle") | Some("done"));
    if mode == "legacy" {
        return raw_idle;
    }
    let Some(rec) = core_seat_rec.filter(|v| v.is_object()) else {
        return false;
    };
    match rec.get("state").and_then(Value::as_str) {
        Some("working") => false,
        Some("idle") => {
            if core_eval.source == "core" {
                core_eval.state.as_deref() == Some("idle")
            } else {
                raw_idle
            }
        }
        Some("unknown")
            if rec.get("unknownReason").and_then(Value::as_str)
                == Some("engine_probe_degraded") =>
        {
            raw_idle
        }
        _ => false,
    }
}

/// Settings carrier for [`evaluate_preparing_takeover`] (JS
/// `settings` object; `Number()` fallbacks preserved).
#[derive(Debug, Clone, Copy, Default)]
pub struct PreparingSettings {
    /// JS `prepareTimeoutMin` (finite >0 else 3).
    pub prepare_timeout_min: Option<f64>,
    /// JS `maxPrepareRetries` (finite else 2).
    pub max_prepare_retries: Option<f64>,
}

impl PreparingSettings {
    /// From the typed rotate settings.
    pub fn from_rotate_settings(settings: &RotateSettings) -> Self {
        Self {
            prepare_timeout_min: Some(settings.prepare_timeout_min as f64),
            max_prepare_retries: Some(settings.max_prepare_retries as f64),
        }
    }
}

/// JS `evaluatePreparingTakeover({lock, seatErrorSustained, nowMs,
/// settings})` → `none|hard_fallback|wait|force_hard_fallback|retry|
/// blocked`.
pub fn evaluate_preparing_takeover(
    lock: Option<&Value>,
    seat_error_sustained: bool,
    now_ms: i64,
    settings: &PreparingSettings,
) -> &'static str {
    let Some(lock) = lock else {
        return "none";
    };
    if lock.get("phase").and_then(Value::as_str) != Some("preparing") {
        return "none";
    }
    if seat_error_sustained {
        return "hard_fallback";
    }
    let timeout_min = match settings.prepare_timeout_min {
        Some(v) if v.is_finite() && v > 0.0 => v,
        _ => 3.0,
    };
    let max_retries = match settings.max_prepare_retries {
        Some(v) if v.is_finite() => v,
        _ => 2.0,
    };
    let started = lock
        .get("phaseStartedAt")
        .or_else(|| lock.get("startedAt"))
        .and_then(js_to_number)
        .unwrap_or(0.0) as i64;
    if ((now_ms - started) as f64) < timeout_min * MIN_MS as f64 {
        return "wait";
    }
    if lock.get("mode").and_then(Value::as_str) == Some("force") {
        return "force_hard_fallback";
    }
    let retry_count = lock
        .get("retryCount")
        .and_then(js_to_number)
        .unwrap_or(0.0) as i64;
    if (retry_count as f64) < max_retries {
        "retry"
    } else {
        "blocked"
    }
}

/// Outcome of [`evaluate_codex_policy_block_loop`].
#[derive(Debug, Clone, PartialEq)]
pub struct CodexPolicyOutcome {
    /// `alert` / `counting` / `cleared` / `reset` / `none`.
    pub action: &'static str,
    /// Consecutive hit count at decision time.
    pub hits: i64,
    /// Matched line (80-char slice), when matched.
    pub line: Option<String>,
}

/// JS `evaluateCodexPolicyBlockLoop(engine, role, screenText, st,
/// nowMs)`: codex-only policy-block loop detector over the last 40
/// non-empty screen lines; alerts once at >= 2 consecutive hits.
pub fn evaluate_codex_policy_block_loop(
    engine: &str,
    _role: &str,
    screen_text: &str,
    st: &mut Value,
    now_ms: i64,
) -> CodexPolicyOutcome {
    if !engine.eq_ignore_ascii_case("codex") {
        return CodexPolicyOutcome {
            action: "none",
            hits: 0,
            line: None,
        };
    }
    let clean = strip_ansi(screen_text);
    let lines: Vec<&str> = clean
        .split('\n')
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    let tail = &lines[lines.len().saturating_sub(40)..];
    let matched = tail.iter().find(|line| {
        let lower = line.to_lowercase();
        lower.contains("this content can't be shown")
            || lower.contains("this content can’t be shown")
            || lower.contains("apply for daybreak")
    });
    if let Some(line) = matched {
        let hits = (st_number(st, "policyBlockHits").unwrap_or(0.0) as i64) + 1;
        st_set(st, "policyBlockHits", Value::from(hits));
        let line80 = js_slice(line, 80);
        if hits >= 2 && !st_bool(st, "policyBlockAlerted") {
            st_set(st, "policyBlockAlerted", Value::Bool(true));
            st_set(st, "policyBlockAlertAt", Value::from(now_ms));
            return CodexPolicyOutcome {
                action: "alert",
                hits,
                line: Some(line80),
            };
        }
        return CodexPolicyOutcome {
            action: "counting",
            hits,
            line: Some(line80),
        };
    }
    let prior_hits = st_number(st, "policyBlockHits").unwrap_or(0.0) as i64;
    if prior_hits > 0 || st_bool(st, "policyBlockAlerted") {
        let was_alerted = st_bool(st, "policyBlockAlerted");
        st_set(st, "policyBlockHits", Value::from(0));
        st_set(st, "policyBlockAlerted", Value::Bool(false));
        st_set(st, "policyBlockAlertAt", Value::Null);
        return CodexPolicyOutcome {
            action: if was_alerted { "cleared" } else { "reset" },
            hits: 0,
            line: None,
        };
    }
    CodexPolicyOutcome {
        action: "none",
        hits: 0,
        line: None,
    }
}

/// Result of [`resolve_effective_state_for_watchdog`].
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveState {
    /// Effective busy/idle state (falls back to the hc state).
    pub state: Option<String>,
    /// Whether the core reports the seat armed/watched.
    pub watch_armed: bool,
}

/// Parameters for [`resolve_effective_state_for_watchdog`] (JS
/// `opts` injection points become the terminal list + seat-state fn).
pub struct ResolveEffectiveParams<'a> {
    /// Project root for the core queries.
    pub root: Option<PathBuf>,
    /// Member hc terminal (wanted identity).
    pub member_hc_term: Option<String>,
    /// Terminal object address (wanted identity).
    pub terminal_address: Option<String>,
    /// Terminal object name (wanted identity).
    pub terminal_name: Option<String>,
    /// Fallback hc state.
    pub hc_state: Option<String>,
    /// `hc.list` terminal records (injected by the caller).
    pub terminals: Vec<Value>,
    /// `seat.state.get` fallback fetcher `(terminal, root) -> record`.
    pub seat_state_fn: Option<&'a SeatStateRpcFnInner>,
}

fn state_of_record(rec: &Value) -> Option<String> {
    for key_path in [
        &["effectiveState"][..],
        &["state"][..],
        &["status", "state"][..],
        &["seat", "effectiveState"][..],
        &["seat", "state"][..],
    ] {
        let mut cur = rec;
        let mut ok = true;
        for k in key_path {
            match cur.get(k) {
                Some(v) => cur = v,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && let Some(s) = cur.as_str().filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
    }
    None
}

fn watch_armed_of_record(rec: &Value) -> Option<bool> {
    if let Some(b) = rec.get("watchArmed").and_then(Value::as_bool) {
        return Some(b);
    }
    rec.get("seat")
        .and_then(|s| s.get("watchArmed"))
        .and_then(Value::as_bool)
}

/// JS `resolveEffectiveStateForWatchdog(root, member, hcState,
/// terminalObj, opts)`: match the seat's terminal in the injected
/// `hc.list` records by address/name, read `effectiveState` +
/// `watchArmed` (with a `seat.state.get` top-up), and fall back to
/// the raw hc state with `watchArmed: false` on any miss.
pub fn resolve_effective_state_for_watchdog(
    params: &ResolveEffectiveParams<'_>,
) -> EffectiveState {
    let fallback = EffectiveState {
        state: params.hc_state.clone(),
        watch_armed: false,
    };
    if params.terminals.is_empty() {
        return fallback;
    }
    let mut wanted: HashSet<String> = HashSet::new();
    for candidate in [
        params.terminal_address.as_deref(),
        params.terminal_name.as_deref(),
        params.member_hc_term.as_deref(),
    ] {
        let text = candidate.unwrap_or_default().trim();
        if !text.is_empty() && text != "—" {
            wanted.insert(text.to_string());
        }
    }
    if wanted.is_empty() {
        return fallback;
    }
    let hit = params.terminals.iter().find(|t| {
        let addr = t.get("address").map(js_to_string).unwrap_or_default();
        let name = t.get("name").map(js_to_string).unwrap_or_default();
        wanted.contains(&addr) || wanted.contains(&name)
    });
    let Some(hit) = hit else {
        return fallback;
    };
    let mut state = state_of_record(hit);
    let mut watch_armed = watch_armed_of_record(hit);
    if (state.is_none() || watch_armed.is_none())
        && let Some(seat_fn) = params.seat_state_fn
    {
            let wanted_term = hit
                .get("address")
                .map(js_to_string)
                .unwrap_or_else(|| hit.get("name").map(js_to_string).unwrap_or_default())
                .trim()
                .to_string();
            if !wanted_term.is_empty()
                && let Some(seat_res) = seat_fn(&wanted_term, params.root.as_deref())
            {
                let rec = seat_res
                    .get("seat")
                    .filter(|v| !v.is_null())
                    .or_else(|| seat_res.get("record").filter(|v| !v.is_null()));
                if let Some(rec) = rec {
                    if state.is_none() {
                        state = state_of_record(rec);
                    }
                    if watch_armed.is_none() {
                        watch_armed = watch_armed_of_record(rec);
                    }
                }
            }
    }
    match state {
        None => fallback,
        Some(state) => EffectiveState {
            state: Some(state),
            watch_armed: watch_armed.unwrap_or(false),
        },
    }
}

// ---------------------------------------------------------------------------
// Rotate-overlimit execution (runWatchdogOverlimitCheck)
// ---------------------------------------------------------------------------

/// JS `storageOverThreshold(engine, s, settings)`: dbBytes → agyDbMb
/// (plus sibling jsonlBytes → agyJsonlMb), else jsonlBytes → jsonlMb,
/// else rssMb → zcodeRssMb. Returns the display label when over.
pub fn storage_over_threshold(
    storage: Option<&overlimit::StorageMeasurement>,
    settings: &RotateSettings,
) -> Option<String> {
    let s = storage?;
    let mb = 1024.0 * 1024.0;
    let label = s.display_label.clone().filter(|l| !l.is_empty());
    if let Some(db) = s.db_bytes {
        if db >= settings.agy_db_mb as f64 * mb {
            return label;
        }
        if let Some(jsonl) = s.jsonl_bytes
            && jsonl >= settings.agy_jsonl_mb as f64 * mb
        {
            return label;
        }
        return None;
    }
    if let Some(jsonl) = s.jsonl_bytes {
        return if jsonl >= settings.jsonl_mb as f64 * mb {
            label
        } else {
            None
        };
    }
    if let Some(rss) = s.rss_mb {
        return if rss >= settings.zcode_rss_mb as f64 {
            label
        } else {
            None
        };
    }
    None
}

fn seat_bound_str(seat: &RotateOverlimitSeat) -> Option<&str> {
    seat.bound_native_id
        .as_ref()
        .and_then(|inner| inner.as_deref())
        .filter(|s| !s.is_empty())
}

fn seat_ts(seat: &RotateOverlimitSeat, which: u8) -> i64 {
    let field = match which {
        0 => &seat.require_sent_at_ms,
        1 => &seat.require_delivered_at_ms,
        _ => &seat.leader_notified_at_ms,
    };
    match field {
        Some(Some(n)) => *n,
        _ => 0,
    }
}

fn seat_letter_str(seat: &RotateOverlimitSeat) -> Option<&str> {
    seat.require_letter_id
        .as_ref()
        .and_then(|inner| inner.as_deref())
        .filter(|s| !s.is_empty())
}

/// JS `mergeConcurrentOverlimitEntry(current, next, prevSnapshot)`:
/// keep a concurrent session swap wholesale; otherwise fold the
/// require/delivered/leader markers a racing writer already landed.
pub fn merge_concurrent_overlimit_entry(
    current: Option<&RotateOverlimitSeat>,
    next: RotateOverlimitSeat,
    prev_snapshot: Option<&RotateOverlimitSeat>,
) -> RotateOverlimitSeat {
    let Some(current) = current else {
        return next;
    };
    if let (Some(cur_bound), Some(prev)) =
        (seat_bound_str(current), prev_snapshot.and_then(seat_bound_str))
        && cur_bound != prev
    {
        return current.clone();
    }
    let mut merged = next;
    if seat_letter_str(current).is_some() && seat_letter_str(&merged).is_none() {
        merged.require_letter_id = current.require_letter_id.clone();
    }
    if seat_ts(current, 0) > 0 && seat_ts(&merged, 0) <= 0 {
        merged.require_sent_at_ms = current.require_sent_at_ms;
    }
    if seat_ts(current, 1) > 0 {
        merged.require_delivered_at_ms = current.require_delivered_at_ms;
        if current.hold_active && !merged.exempt_hold {
            merged.hold_active = true;
        }
    }
    if seat_ts(current, 2) > 0 && seat_ts(&merged, 2) <= 0 {
        merged.leader_notified_at_ms = current.leader_notified_at_ms;
    }
    merged
}

fn valid_sent_letter_id(val: Option<String>) -> Option<String> {
    val.filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
}

fn overlimit_settings(settings: &RotateSettings) -> overlimit::RotateOverlimitSettings {
    overlimit::RotateOverlimitSettings {
        agy_db_mb: Some(settings.agy_db_mb as f64),
        agy_jsonl_mb: Some(settings.agy_jsonl_mb as f64),
        jsonl_mb: Some(settings.jsonl_mb as f64),
        zcode_rss_mb: Some(settings.zcode_rss_mb as f64),
        warn_cooldown_min: Some(settings.warn_cooldown_min as f64),
    }
}

/// Parameters for [`run_watchdog_overlimit_check`].
pub struct OverlimitCheckParams<'a> {
    /// Project root.
    pub root: PathBuf,
    /// Roster member (role/engine drive the check).
    pub member: &'a roster_mod::RosterMember,
    /// Seat position (`leader`/`supervisor`/…).
    pub position: Option<String>,
    /// S-mode flag.
    pub is_s_mode: bool,
    /// Current native session id.
    pub native_id: Option<String>,
    /// Rotate settings (`warnEnabled` gates everything).
    pub settings: RotateSettings,
    /// Preliminary idle verdict.
    pub seat_idle: bool,
    /// Fresh idle re-verification before sending (JS `checkIdleFn`).
    pub check_idle_fn: Option<&'a CheckIdleFnInner>,
    /// Storage measurement (JS `measureStorage`).
    pub measure_storage: Option<&'a MeasureOnceFnInner>,
    /// Mail reader for require-letter delivery backfill (JS
    /// `readMailFn`; `None` reads the mailbox files).
    pub read_mail_fn: Option<&'a ReadMailFnInner>,
    /// Typed sender returning the minted letter id (JS `sendTypedFn`).
    pub send_typed_fn: Option<&'a SendTypedFnInner>,
    /// Ledger event sink (JS `onEvent`).
    pub on_event: Option<&'a OnEventFnInner>,
    /// Member machine state (legacy `rotateWarnAt` anchor lives here).
    pub st: &'a mut Value,
    /// Tick clock.
    pub now_ms: i64,
    /// Env map for the V2 switch (JS `env`).
    pub env: Option<&'a HashMap<String, String>>,
    /// Mail kick for released held letters (JS `kickFn`).
    pub kick_fn: Option<&'a KickFnInner>,
}

/// Outcome of [`run_watchdog_overlimit_check`] (JS return object).
#[derive(Debug, Clone)]
pub struct OverlimitCheckOutcome {
    /// `disabled` / `legacy` / `v2`.
    pub mode: String,
    /// `clear` / `none` / `send_warn` / `send_advise`
    /// / `send_require` / `send_failed` / `notify_leader_retry`.
    pub action: String,
    /// Clear reason for `clear` actions.
    pub clear_reason: Option<String>,
    /// Whether a prior seat entry was cleared (disabled/legacy paths).
    pub had_seat: bool,
    /// Held letters released.
    pub released: usize,
    /// Legacy storage-over label.
    pub over: Option<String>,
    /// Tier for `send_failed`.
    pub tier: Option<String>,
    /// Minted require/advise letter id.
    pub letter_id: Option<String>,
    /// Minted leader-notification letter id.
    pub leader_letter_id: Option<String>,
    /// Resulting / snapshot seat entry.
    pub entry: Option<RotateOverlimitSeat>,
    /// Whether leader notification applies.
    pub notify_leader: Option<bool>,
}

impl OverlimitCheckOutcome {
    fn new(mode: &str, action: &str) -> Self {
        Self {
            mode: mode.to_string(),
            action: action.to_string(),
            clear_reason: None,
            had_seat: false,
            released: 0,
            over: None,
            tier: None,
            letter_id: None,
            leader_letter_id: None,
            entry: None,
            notify_leader: None,
        }
    }
}

/// JS `runWatchdogOverlimitCheck({...})`: two-tier rebirth reminders
/// regardless of seat busy/idle, with fresh re-measure and <100%
/// hysteresis clearing. Never spawns rotate itself — only reminder
/// letters and the shared overlimit state.
pub fn run_watchdog_overlimit_check(
    params: OverlimitCheckParams<'_>,
) -> OverlimitCheckOutcome {
    let OverlimitCheckParams {
        root,
        member,
        position,
        is_s_mode,
        native_id,
        settings,
        seat_idle,
        check_idle_fn: _,
        measure_storage,
        read_mail_fn,
        send_typed_fn,
        on_event,
        st,
        now_ms,
        env,
        kick_fn,
    } = params;
    let role = member.role.clone();
    let emit = |event: &str, detail: &str| {
        if let Some(f) = on_event {
            f(event, detail);
        }
    };
    let kick: &dyn Fn(&Path, &str) = match kick_fn {
        Some(f) => f,
        None => &|r: &Path, role: &str| kick_mail_file(r, role, wall_now_ms()),
    };
    let send = |to: &str, args: &[&str]| -> Option<String> {
        let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        send_typed_fn.and_then(|f| f(to, &owned))
    };

    if !settings.warn_enabled {
        let had_seat = if role.is_empty() {
            false
        } else {
            overlimit::clear_rotate_overlimit_seat(&root, &role)
        };
        let released = if role.is_empty() {
            0
        } else {
            release_held_rotate_letters(&root, &role, Some(kick))
        };
        let mut out = OverlimitCheckOutcome::new(
            "disabled",
            if had_seat || released > 0 { "clear" } else { "none" },
        );
        out.had_seat = had_seat;
        out.released = released;
        return out;
    }
    if role.is_empty() {
        return OverlimitCheckOutcome::new("v2", "none");
    }

    if !overlimit::is_rotate_overlimit_v2_enabled(env) {
        let had_seat = overlimit::clear_rotate_overlimit_seat(&root, &role);
        let released = release_held_rotate_letters(&root, &role, Some(kick));
        let storage = measure_storage.and_then(|f| f());
        let over = storage_over_threshold(storage.as_ref(), &settings);
        let cooldown_min = if settings.warn_cooldown_min != 0 {
            settings.warn_cooldown_min as f64
        } else {
            60.0
        };
        let last_warn = st_number(st, "rotateWarnAt").unwrap_or(0.0) as i64;
        if let Some(over_label) = &over
            && (last_warn == 0 || now_ms - last_warn >= (cooldown_min * MIN_MS as f64) as i64)
        {
            st_set(st, "rotateWarnAt", Value::from(now_ms));
            emit(
                &format!("{role} 会话体积超阈值"),
                &format!(
                    "{over_label}（建议本轮告一段落后会话新生；冷却 {}min）",
                    settings.warn_cooldown_min
                ),
            );
            let metric = js_slice(over_label, 64);
            let _ = send(
                &role,
                &[
                    "--type",
                    "watchdog_alert",
                    "--code",
                    "rotate_warn",
                    "--role",
                    &role,
                    "--metric",
                    &metric,
                ],
            );
            let mut out = OverlimitCheckOutcome::new("legacy", "send_warn");
            out.over = over;
            out.had_seat = had_seat;
            out.released = released;
            return out;
        }
        let mut out = OverlimitCheckOutcome::new("legacy", "none");
        out.over = over;
        out.had_seat = had_seat;
        out.released = released;
        return out;
    }

    let mut state = overlimit::read_rotate_overlimit_state(&root);
    let mut prev_entry = state.seats.get(&role).cloned();
    if let Some(prev) = &prev_entry
        && seat_letter_str(prev).is_some()
        && seat_ts(prev, 1) <= 0
    {
        let letter_id = seat_letter_str(prev).expect("checked").to_string();
        let rec = match read_mail_fn {
            Some(f) => f(&root, &role, &letter_id),
            None => read_mail_file(&root, &role, &letter_id),
        };
        if rec
            .as_ref()
            .and_then(|r| r.get("state"))
            .and_then(Value::as_str)
            == Some("delivered")
        {
            let read_at = rec
                .as_ref()
                .and_then(|r| r.get("readAt"))
                .and_then(js_to_number)
                .unwrap_or(0.0) as i64;
            overlimit::mark_rotate_require_delivered(
                &root,
                &role,
                &letter_id,
                Some(if read_at != 0 { read_at } else { now_ms }),
            );
            state = overlimit::read_rotate_overlimit_state(&root);
            prev_entry = state.seats.get(&role).cloned();
        }
    }

    let ol_settings = overlimit_settings(&settings);
    let make_params = |storage: Option<overlimit::StorageMeasurement>,
                           idle: bool|
     -> overlimit::EvaluateRotateOverlimitParams {
        overlimit::EvaluateRotateOverlimitParams {
            role: role.clone(),
            position: position.clone(),
            is_s_mode,
            native_id: native_id.clone(),
            storage,
            settings: ol_settings.clone(),
            seat_idle: idle,
            prev_entry: prev_entry.clone(),
            now_ms,
        }
    };
    let storage1 = measure_storage.and_then(|f| f());
    let mut step = overlimit::evaluate_rotate_overlimit_step(&make_params(storage1.clone(), seat_idle));
    if step.action == "send_advise" || step.action == "send_require" {
        let storage2 = match measure_storage {
            Some(f) => f(),
            None => storage1.clone(),
        };
        step = overlimit::evaluate_rotate_overlimit_step(&make_params(storage2, seat_idle));
    }

    let persist = |next: &[RotateOverlimitSeat]| {
        // Single-seat upsert via the shared locked writer.
        let next_owned: Vec<RotateOverlimitSeat> = next.to_vec();
        let prev_ref = prev_entry.clone();
        let role_ref = role.clone();
        overlimit::update_rotate_overlimit_state(&root, |s| {
            if let Some(entry) = next_owned.first() {
                let merged = merge_concurrent_overlimit_entry(
                    s.seats.get(&role_ref),
                    entry.clone(),
                    prev_ref.as_ref(),
                );
                s.seats.insert(role_ref.clone(), merged);
            }
        });
    };

    if step.action == "clear" {
        overlimit::clear_rotate_overlimit_seat(&root, &role);
        let released = release_held_rotate_letters(&root, &role, Some(kick));
        let reason = step.clear_reason.clone().unwrap_or_default();
        emit(
            &format!("{role} 会话超阈值状态解除"),
            &format!(
                "原因={reason}{}",
                if released > 0 {
                    format!("，已恢复投递 {released} 封留存信")
                } else {
                    String::new()
                }
            ),
        );
        let mut out = OverlimitCheckOutcome::new("v2", "clear");
        out.clear_reason = step.clear_reason.clone();
        out.released = released;
        return out;
    }

    if step.action == "send_advise" {
        let metric_text = js_slice(
            step.metric
                .as_ref()
                .map(|m| m.metric_label.as_str())
                .unwrap_or("阈值"),
            64,
        );
        let letter_id = valid_sent_letter_id(send(
            &role,
            &[
                "--type",
                "watchdog_alert",
                "--code",
                "rotate_advise",
                "--role",
                &role,
                "--metric",
                &metric_text,
            ],
        ));
        if letter_id.is_none() {
            emit(
                &format!("{role} 会话体积建议重生发送失败"),
                &format!("{metric_text}（未拿到信件编号，留待下一轮重试）"),
            );
            let mut out = OverlimitCheckOutcome::new("v2", "send_failed");
            out.tier = Some("advise".to_string());
            out.entry = prev_entry.clone();
            return out;
        }
        let letter_id = letter_id.expect("checked");
        if let Some(next_entry) = &step.next_entry {
            persist(std::slice::from_ref(next_entry));
        }
        emit(
            &format!("{role} 会话体积建议重生"),
            &format!(
                "{metric_text}（已发出建议信 {letter_id}，冷却 {}min）",
                settings.warn_cooldown_min
            ),
        );
        let mut out = OverlimitCheckOutcome::new("v2", "send_advise");
        out.letter_id = Some(letter_id);
        out.entry = step.next_entry.clone();
        return out;
    }

    if step.action == "send_require" {
        let metric_text = js_slice(
            step.metric
                .as_ref()
                .map(|m| m.metric_label.as_str())
                .unwrap_or("超阈值 10%"),
            64,
        );
        let letter_id = valid_sent_letter_id(send(
            &role,
            &[
                "--type",
                "watchdog_alert",
                "--code",
                "rotate_require",
                "--role",
                &role,
                "--metric",
                &metric_text,
            ],
        ));
        if letter_id.is_none() {
            emit(
                &format!("{role} 会话体积要求重生发送失败"),
                &format!("{metric_text}（未拿到信件编号，不记已发、不报备 leader，留待下一轮重试）"),
            );
            let mut out = OverlimitCheckOutcome::new("v2", "send_failed");
            out.tier = Some("require".to_string());
            out.entry = prev_entry.clone();
            return out;
        }
        let letter_id = letter_id.expect("checked");
        let notify_leader = step.notify_leader == Some(true);
        let mut leader_letter_id: Option<String> = None;
        if notify_leader {
            leader_letter_id = valid_sent_letter_id(send(
                "leader",
                &[
                    "--type",
                    "watchdog_alert",
                    "--code",
                    "rotate_required_leader",
                    "--role",
                    &role,
                    "--metric",
                    &metric_text,
                ],
            ));
        }
        let mut saved_entry = step.next_entry.clone().unwrap_or_else(|| {
            prev_entry.clone().unwrap_or_default()
        });
        saved_entry.require_letter_id = Some(Some(letter_id.clone()));
        saved_entry.leader_notified_at_ms = if notify_leader {
            if leader_letter_id.is_some() {
                Some(Some(now_ms))
            } else {
                Some(None)
            }
        } else {
            Some(None)
        };
        persist(std::slice::from_ref(&saved_entry));
        if notify_leader {
            let suffix = match &leader_letter_id {
                Some(id) => format!(" 并报备 leader ({id})"),
                None => "（leader 报备发送失败，下轮补发）".to_string(),
            };
            emit(
                &format!("{role} 会话体积要求重生"),
                &format!("{metric_text}（超阈值 10%，已发要求信 {letter_id}{suffix}）"),
            );
        } else {
            emit(
                &format!("{role} 会话体积要求重生"),
                &format!("{metric_text}（超阈值 10%，已发要求信 {letter_id}；leader/S 模式永不停投）"),
            );
        }
        let mut out = OverlimitCheckOutcome::new("v2", "send_require");
        out.entry = Some(saved_entry);
        out.notify_leader = step.notify_leader;
        out.leader_letter_id = leader_letter_id;
        out.letter_id = Some(letter_id);
        return out;
    }

    // Leader-notification retry for an already-sent require letter.
    if let Some(prev) = &prev_entry
        && seat_ts(prev, 0) > 0
        && seat_ts(prev, 2) <= 0
    {
        let is_exempt = position.as_deref() == Some("leader") || role == "leader" || is_s_mode;
        if !is_exempt {
            let metric_raw: String = step
                .metric
                .as_ref()
                .map(|m| m.metric_label.as_str())
                .unwrap_or(prev.metric_label.as_str())
                .if_empty_then("超阈值 10%");
            let metric_text = js_slice(&metric_raw, 64);
            let leader_letter_id = valid_sent_letter_id(send(
                "leader",
                &[
                    "--type",
                    "watchdog_alert",
                    "--code",
                    "rotate_required_leader",
                    "--role",
                    &role,
                    "--metric",
                    &metric_text,
                ],
            ));
            if let Some(leader_letter_id) = leader_letter_id {
                let mut next_entry = step.next_entry.clone().unwrap_or_else(|| prev.clone());
                next_entry.leader_notified_at_ms = Some(Some(now_ms));
                persist(std::slice::from_ref(&next_entry));
                let mut out = OverlimitCheckOutcome::new("v2", "notify_leader_retry");
                out.entry = Some(next_entry);
                out.leader_letter_id = Some(leader_letter_id);
                return out;
            }
        }
    }

    if step.next_entry.is_some() && prev_entry.is_some()
        && let Some(next_entry) = &step.next_entry
    {
        persist(std::slice::from_ref(next_entry));
    }
    let mut out = OverlimitCheckOutcome::new("v2", "none");
    out.entry = step.next_entry.clone();
    out
}

trait IfEmptyThen {
    fn if_empty_then(self, fallback: &str) -> String;
}

impl IfEmptyThen for &str {
    fn if_empty_then(self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.to_string()
        } else {
            self.to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// Native-id backfill (tryBackfillNativeId)
// ---------------------------------------------------------------------------

/// Terminal observation for one seat (JS `g` from `hcGet`) plus the
/// pre-read screen text used by the half-dead/draft probes.
///
/// C1464 §4: this shape is the watchdog-side view of
/// [`TerminalSnapshot`](crate::traits::TerminalSnapshot); the
/// conversion between the two is **lossless** for `argv`, `fg_argv`,
/// `pid`/`fg_pid`, `address`, `name`, `cwd`, `labels` and
/// `status_app` (see `observation_from_snapshot` and
/// [`TerminalObservation::to_terminal_snapshot`]) — no field is
/// dropped on the way through.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TerminalObservation {
    /// Communication error flag (`g.error`).
    pub error: bool,
    /// Terminal-not-found flag (`g.notFound`).
    pub not_found: bool,
    /// Terminal liveness label (`g.state`; `"live"` when alive).
    pub state: Option<String>,
    /// Whether a structured `g.status` object exists.
    pub status_present: bool,
    /// `g.status.state`.
    pub status_state: Option<String>,
    /// `g.status.msg`.
    pub status_msg: String,
    /// `g.status.app` (C1448 §4.3): engine app identity reported by
    /// the backend (e.g. `claude-code`), when present.
    pub status_app: Option<String>,
    /// `g.statusMs`.
    pub status_ms: Option<i64>,
    /// Terminal labels (`g.labels`).
    pub labels: BTreeMap<String, String>,
    /// Foreground pid (`g.fgPid`).
    pub fg_pid: Option<i64>,
    /// Terminal pid (`g.pid`).
    pub pid: Option<i64>,
    /// Terminal cwd (`g.cwd`).
    pub cwd: Option<String>,
    /// Terminal main-process argv (snapshot `argv`).
    pub argv: Vec<String>,
    /// Foreground argv (`g.fgArgv`).
    pub fg_argv: Vec<String>,
    /// Resolved pane address (snapshot `address`).
    pub address: Option<String>,
    /// Terminal display name (snapshot `name`).
    pub name: Option<String>,
    /// Pre-read screen text (`hc read` output), when the provider
    /// already read the pane.
    pub screen: Option<String>,
}

impl TerminalObservation {
    /// Lossless conversion back to a
    /// [`TerminalSnapshot`](crate::traits::TerminalSnapshot)
    /// (C1464 §4): `argv`, `fg_argv`, `pid`/`fg_pid`, `address`,
    /// `name`, `cwd`, `labels` and `status_app` all carry through.
    pub fn to_terminal_snapshot(
        &self,
        role: &str,
        hc_term: &str,
        engine: &str,
    ) -> crate::traits::TerminalSnapshot {
        crate::traits::TerminalSnapshot {
            role: role.to_string(),
            name: self.name.clone(),
            hc_term: hc_term.to_string(),
            address: self.address.clone(),
            engine: engine.to_string(),
            native_id: self.labels.get("agent_panel.session_id").cloned(),
            live: self.state.as_deref() == Some("live"),
            state: self.status_state.clone().or_else(|| self.state.clone()),
            status_app: self.status_app.clone(),
            fg_pid: self.fg_pid,
            pid: self.pid,
            argv: self.argv.clone(),
            fg_argv: self.fg_argv.clone(),
            cwd: self.cwd.clone().map(PathBuf::from),
            labels: self.labels.clone(),
            env: BTreeMap::new(),
        }
    }
}

/// Lookup result for native-id backfill (JS `lookupNativeIdByEngine`).
#[derive(Debug, Clone, Default)]
pub struct LookupNativeIdOutcome {
    /// Found native session id.
    pub native_id: Option<String>,
    /// How it was found (JS `how`).
    pub how: Option<String>,
}

/// Request handed to the injected native-id lookup.
#[derive(Debug, Clone)]
pub struct LookupNativeIdRequest {
    /// Member engine.
    pub engine: Option<String>,
    /// Agent pid.
    pub pid: i64,
    /// Foreground pid.
    pub fg_pid: Option<i64>,
    /// Terminal pid.
    pub term_pid: Option<i64>,
    /// Foreground argv.
    pub fg_argv: Vec<String>,
    /// Proc root.
    pub proc_root: PathBuf,
}

/// Parameters for [`try_backfill_native_id`].
pub struct BackfillParams<'a> {
    /// Project root.
    pub root: PathBuf,
    /// Roster member to backfill (mutated in memory on success).
    pub member: &'a mut roster_mod::RosterMember,
    /// Live terminal observation.
    pub live: &'a TerminalObservation,
    /// Seat-env rows to sync (JS `rosterSeatEnvs`); `None` falls back
    /// to `roster.seat_envs` / a fresh parse.
    pub roster_seat_envs: Option<&'a mut [roster_mod::SeatEnv]>,
    /// Whole roster (JS `rosterArg`) for the seat-env fallback and the
    /// in-memory member sync.
    pub roster: Option<&'a mut roster_mod::Roster>,
    /// Proc root (`WATCHDOG_PROC_ROOT`).
    pub proc_root: PathBuf,
    /// Log sink (JS `onLog`).
    pub on_log: Option<&'a LogSyncFnInner>,
    /// Ledger for the backfill event (JS `ledger` / `L`).
    pub ledger: Option<&'a mut WatchdogLedger>,
    /// Tick clock for the ledger event stamp.
    pub now_ms: i64,
    /// Injected dependencies (needs-heal / lookup / roster writers).
    pub deps: &'a WatchdogDeps,
    /// Tick environment (global rotate-settings resolution, C1464 §11).
    pub env: Option<&'a HashMap<String, String>>,
    /// Rotate settings snapshot already read by the caller (tick);
    /// `None` reads the global config file, never a hardcoded default.
    pub rotate_settings: Option<RotateSettings>,
}

/// Outcome of [`try_backfill_native_id`].
#[derive(Debug, Clone, PartialEq)]
pub struct BackfillOutcome {
    /// Whether the native id was written back.
    pub updated: bool,
    /// JS reason string (`no_member`, `not_question_mark`, …).
    pub reason: String,
    /// Backfilled native id on success.
    pub native_id: Option<String>,
    /// Lookup provenance (`how`).
    pub how: Option<String>,
    /// Whether the seat-env row was synced.
    pub seat_synced: bool,
}

impl BackfillOutcome {
    fn reject(reason: &str) -> Self {
        Self {
            updated: false,
            reason: reason.to_string(),
            native_id: None,
            how: None,
            seat_synced: false,
        }
    }
}

fn backfill_reject(reason: &str, how: Option<String>) -> BackfillOutcome {
    let mut out = BackfillOutcome::reject(reason);
    out.how = how;
    out
}

/// JS `tryBackfillNativeId({...})`: backfill a `?` native session id
/// only for a live, agent-running, non-rotating seat via a strict
/// unique proc lookup, writing both roster tables plus the in-memory
/// member. Dependency closures default to the shared-roster writers.
pub fn try_backfill_native_id(mut params: BackfillParams<'_>) -> BackfillOutcome {
    let project_root = params.root.clone();
    let role_name = if !params.member.role.is_empty() {
        params.member.role.clone()
    } else {
        params.member.name.clone()
    };
    if params
        .member
        .native_id
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        != "?"
    {
        return BackfillOutcome::reject("not_question_mark");
    }
    let live = params.live;
    if live.error {
        return BackfillOutcome::reject("not_live");
    }
    let pid_num = live.fg_pid.or(live.pid).unwrap_or(0);
    if pid_num <= 0 {
        return BackfillOutcome::reject("no_pid");
    }
    let life = live.labels.get(LIFECYCLE_LABEL).cloned();
    if life.as_deref() == Some("rotating") || life.as_deref() == Some("rotating_blocked") {
        return BackfillOutcome::reject("rotating");
    }
    if !project_root.as_os_str().is_empty() && !role_name.is_empty() {
        // JS treats any isRoleRotating exception as rotating (skip).
        let rot = params
            .deps
            .is_role_rotating
            .as_ref()
            .map(|f| f(&project_root, &role_name, &live.labels));
        let rotating = match rot {
            Some(Some(state)) => state == "rotating" || state == "rotating_blocked",
            Some(None) => false,
            None => {
                // C1464 §11: read the global rotate settings, never
                // a hardcoded default snapshot.
                let settings = match &params.rotate_settings {
                    Some(settings) => settings.clone(),
                    None => crate::rotate_config::read_rotate_settings(
                        &crate::rotate_config::get_rotate_settings_path_with_env(
                            params.env,
                        ),
                    ),
                };
                matches!(
                    is_role_rotating(
                        &project_root,
                        &role_name,
                        &live.labels,
                        &settings,
                        params.now_ms,
                        &params.proc_root,
                    ),
                    Some("rotating") | Some("rotating_blocked")
                )
            }
        };
        if rotating {
            return BackfillOutcome::reject("rotating");
        }
    }
    let needs_heal = match params.deps.needs_heal.as_ref() {
        Some(f) => f(params.member, live, &project_root),
        None => default_needs_heal_with(
            params.member,
            live,
            &project_root,
            &params.proc_root,
        ),
    };
    if needs_heal {
        return BackfillOutcome::reject("needs_heal");
    }
    let lookup_request = LookupNativeIdRequest {
        engine: params.member.engine.clone(),
        pid: pid_num,
        fg_pid: live.fg_pid,
        term_pid: live.pid,
        fg_argv: live.fg_argv.clone(),
        proc_root: params.proc_root.clone(),
    };
    let res = match params.deps.lookup_native_id.as_ref() {
        Some(lookup) => match lookup(&lookup_request) {
            Ok(r) => r,
            Err(e) => return backfill_reject("lookup_error", Some(e)),
        },
        None => match lookup_native_id_default(&lookup_request) {
            Ok(r) => r,
            Err(e) => return backfill_reject("lookup_error", Some(e)),
        },
    };
    let found = res
        .native_id
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if found.is_empty() || found == "?" || found == "—" {
        return backfill_reject("lookup_miss", res.how.clone());
    }
    let log_fn: &LogSyncFnInner = match params.on_log {
        Some(f) => f,
        None => &|_: &str, _: &str| {},
    };
    let upd_ok: Result<roster_mod::UpdateRosterMemberResult, String> =
        match params.deps.update_member.as_ref() {
            Some(f) => f(&project_root, &role_name, &found, log_fn),
            None => roster_mod::update_roster_member(
                &project_root,
                &role_name,
                &roster_mod::RosterMemberPatch {
                    native_id: Some(found.clone()),
                    ..Default::default()
                },
                |n: &str, d: &str| log_fn(n, d),
            )
            .map_err(|e| e.to_string()),
        };
    let upd = match upd_ok {
        Ok(u) => u,
        Err(e) => return backfill_reject("update_failed", Some(e)),
    };
    if !upd.ok {
        return backfill_reject("update_failed", upd.error.clone());
    }

    // Seat-env sync (only when the existing row carries real paths).
    let seat_path_filled = |v: &Option<String>| -> bool {
        v.as_ref()
            .is_some_and(|s| {
                let t = s.trim();
                !t.is_empty() && t != "—" && t != "-"
            })
    };
    let mut seat_synced = false;
    let mut seat_sync_failed = false;
    let sync_entry = |existing: &roster_mod::SeatEnv,
                      deps: &WatchdogDeps,
                      found: &str|
     -> bool {
        if !(seat_path_filled(&existing.account_home)
            || seat_path_filled(&existing.instance_dir))
        {
            return false;
        }
        let mut row = existing.clone();
        row.native_id = found.to_string();
        let result: Result<roster_mod::UpsertSeatEnvResult, String> =
            match deps.upsert_seat_env.as_ref() {
                Some(f) => f(&project_root, std::slice::from_ref(&row)),
                None => roster_mod::upsert_roster_seat_env(
                    &project_root,
                    std::slice::from_ref(&row),
                    &roster_mod::UpsertSeatEnvOptions::default(),
                )
                .map_err(|e| e.to_string()),
            };
        match result {
            Ok(up) => up.ok,
            Err(_) => false,
        }
    };
    if let Some(seat_envs) = params.roster_seat_envs.as_deref_mut() {
        if let Some(existing) = seat_envs
            .iter_mut()
            .find(|s| s.name == role_name || s.name == params.member.name)
        {
            seat_synced = sync_entry(existing, params.deps, &found);
            seat_sync_failed = !seat_synced
                && (seat_path_filled(&existing.account_home)
                    || seat_path_filled(&existing.instance_dir));
            if seat_synced || seat_path_filled(&existing.account_home) || seat_path_filled(&existing.instance_dir) {
                existing.native_id = found.clone();
            }
        }
    } else if let Some(roster) = params.roster.as_deref_mut() {
        if let Some(existing) = roster
            .seat_envs
            .iter_mut()
            .find(|s| s.name == role_name || s.name == params.member.name)
        {
            seat_synced = sync_entry(existing, params.deps, &found);
            seat_sync_failed = !seat_synced
                && (seat_path_filled(&existing.account_home)
                    || seat_path_filled(&existing.instance_dir));
            if seat_synced || seat_path_filled(&existing.account_home) || seat_path_filled(&existing.instance_dir) {
                existing.native_id = found.clone();
            }
        }
    } else if !project_root.as_os_str().is_empty()
        && let Ok(parsed) = roster_mod::parse_roster(&project_root)
    {
            let mut owned = parsed;
            if let Some(existing) = owned
                .seat_envs
                .iter_mut()
                .find(|s| s.name == role_name || s.name == params.member.name)
            {
                seat_synced = sync_entry(existing, params.deps, &found);
                seat_sync_failed = !seat_synced
                    && (seat_path_filled(&existing.account_home)
                        || seat_path_filled(&existing.instance_dir));
            }
    }

    params.member.native_id = Some(found.clone());
    if let Some(roster) = params.roster.as_deref_mut()
        && let Some(rm) = roster
            .members
            .iter_mut()
            .find(|m| m.role == role_name || m.name == role_name || m.name == params.member.name)
    {
        rm.native_id = Some(found.clone());
    }
    let mut detail = format!("? → {found}（{}）", res.how.clone().unwrap_or_default());
    if seat_sync_failed {
        detail.push_str("；seat-env 回写失败（未同步，不记完全恢复）");
    }
    if let Some(ledger) = params.ledger.as_deref_mut() {
        record_ledger_event(ledger, &format!("{role_name} 会话编号回填"), &detail, params.now_ms);
    } else {
        log_fn(&format!("{role_name} 会话编号回填"), &detail);
    }
    BackfillOutcome {
        updated: true,
        reason: "updated".to_string(),
        native_id: Some(found),
        how: res.how,
        seat_synced,
    }
}

// ---------------------------------------------------------------------------
// Daily subcli GC (runDailySubcliGc)
// ---------------------------------------------------------------------------

/// Raw gcProject outcome (JS `gcProject` result subset).
#[derive(Debug, Clone, Default)]
pub struct GcRawOutcome {
    /// JS `res.ok === false` gate.
    pub ok: bool,
    /// Failure detail (`res.detail || res.reason`).
    pub detail: Option<String>,
    /// Deleted job entries (counted for the ledger line).
    pub deleted_jobs: Vec<Value>,
    /// Protected job entries (counted for the ledger line).
    pub protected_jobs: Vec<Value>,
    /// Whether the gc hit its time budget.
    pub timed_out: bool,
    /// Per-item errors (counted for the ledger line).
    pub errors: Vec<Value>,
}

/// Outcome of [`run_daily_subcli_gc`].
#[derive(Debug, Clone, Default)]
pub struct DailyGcOutcome {
    /// Whether the run was skipped.
    pub skipped: bool,
    /// Skip reason (`no_jobs_dir` / `throttled`).
    pub reason: Option<String>,
    /// Last gc anchor when throttled.
    pub last_at: Option<i64>,
    /// Elapsed ms since the last gc when throttled.
    pub elapsed_ms: Option<i64>,
    /// Whether gc ran (success or failure).
    pub ran: bool,
    /// Whether gc failed.
    pub error: bool,
    /// Failure detail text.
    pub detail: Option<String>,
    /// Effective gc window in days.
    pub days: Option<i64>,
    /// Deleted job count.
    pub deleted: usize,
    /// Protected job count.
    pub protected: usize,
}

fn is_dir_path(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

const SUBCLI_GC_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;

/// JS `runDailySubcliGc(projectRoot, L2, rosterArg, nowMs, deps)`:
/// once per throttle window when the jobs dir exists; success AND
/// failure both advance the persisted `subcliGcAt` anchor; failures
/// only write a ledger event, never throw.
pub fn run_daily_subcli_gc(
    root: &Path,
    ledger: &mut WatchdogLedger,
    roster: &roster_mod::Roster,
    now_ms: i64,
    env: &HashMap<String, String>,
    deps: &WatchdogDeps,
) -> DailyGcOutcome {
    let interval_ms = match deps.gc_interval_ms {
        Some(v) if v > 0 => v,
        _ => {
            let raw = env
                .get("WATCHDOG_SUBCLI_GC_INTERVAL_MS")
                .and_then(|s| crate::traits::js_parse_number_string(s))
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|v| v as i64);
            raw.unwrap_or(SUBCLI_GC_INTERVAL_MS)
        }
    };
    let anchor = |ledger: &mut WatchdogLedger| {
        if let Some(obj) = ledger.machine.as_object_mut() {
            obj.insert("subcliGcAt".to_string(), Value::from(now_ms));
        }
    };
    if !is_dir_path(&root.join("work").join("subcli").join("jobs")) {
        return DailyGcOutcome {
            skipped: true,
            reason: Some("no_jobs_dir".to_string()),
            ..Default::default()
        };
    }
    let last_at_num = ledger
        .machine
        .get("subcliGcAt")
        .and_then(js_to_number)
        .unwrap_or(f64::NAN) as i64;
    let has_last = ledger
        .machine
        .get("subcliGcAt")
        .and_then(js_to_number)
        .is_some_and(|v| v.is_finite() && v > 0.0);
    let elapsed = now_ms - last_at_num;
    if has_last && elapsed >= 0 && elapsed < interval_ms {
        return DailyGcOutcome {
            skipped: true,
            reason: Some("throttled".to_string()),
            last_at: Some(last_at_num),
            elapsed_ms: Some(elapsed),
            ..Default::default()
        };
    }
    let cfg_days = roster.subcli_config.gc_days as i64;
    let gc_days = if cfg_days > 0 { cfg_days } else { 3 };
    let injected_error = env
        .get("WATCHDOG_SUBCLI_GC_INJECT_ERROR")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let env_btree: BTreeMap<String, String> =
        env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let run_gc = |deps: &WatchdogDeps| -> Result<GcRawOutcome, String> {
        if let Some(gc) = &deps.gc {
            gc(root, gc_days, false, now_ms, 15_000, &env_btree)
        } else if !injected_error.is_empty() {
            Err(injected_error.clone())
        } else {
            // Real default through codinghub_subcli — never a fake
            // empty success (erratum 24 honesty rule).
            gc_subcli_default(root, gc_days, false, now_ms, 15_000, &env_btree)
        }
    };
    match run_gc(deps) {
        Ok(res) if res.ok || res.detail.is_none() => {
            if !res.ok {
                // res.ok === false without detail still throws in JS.
                let detail = "gcProject 失败".to_string();
                record_ledger_event(ledger, "subcli 每日清理异常", &detail, now_ms);
                anchor(ledger);
                return DailyGcOutcome {
                    ran: true,
                    error: true,
                    detail: Some(detail),
                    days: Some(gc_days),
                    ..Default::default()
                };
            }
            let deleted = res.deleted_jobs.len();
            let kept = res.protected_jobs.len();
            let mut detail = format!("删 {deleted} 个、保护 {kept} 个（窗口 {gc_days} 天）");
            if res.timed_out {
                detail.push_str("；已达时间上限提前结束");
            }
            if !res.errors.is_empty() {
                detail.push_str(&format!("；错误 {} 项", res.errors.len()));
            }
            record_ledger_event(ledger, "subcli 每日清理", &detail, now_ms);
            anchor(ledger);
            DailyGcOutcome {
                ran: true,
                days: Some(gc_days),
                deleted,
                protected: kept,
                ..Default::default()
            }
        }
        Ok(res) => {
            let detail = res.detail.clone().unwrap_or_else(|| "gcProject 失败".to_string());
            record_ledger_event(ledger, "subcli 每日清理异常", &js_slice(&detail, 200), now_ms);
            anchor(ledger);
            DailyGcOutcome {
                ran: true,
                error: true,
                detail: Some(detail),
                days: Some(gc_days),
                ..Default::default()
            }
        }
        Err(e) => {
            let detail = js_slice(&e, 200);
            record_ledger_event(ledger, "subcli 每日清理异常", &detail, now_ms);
            anchor(ledger);
            DailyGcOutcome {
                ran: true,
                error: true,
                detail: Some(e),
                days: Some(gc_days),
                ..Default::default()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Library-internal defaults (contract erratum 24): every capability the
// library can perform itself is wired to its real implementation here;
// only `TerminalIo` / `MailSender` stay external. Hooks in
// [`WatchdogDeps::new`] are filled from these functions, and the tick
// call sites fall back to them when a caller explicitly clears a hook.
// ---------------------------------------------------------------------------

/// JS `probeMemberStatus` screen-rules branch over the bundled engine
/// catalog (`engines.json screenRules`): blocked patterns scan the
/// last 14 of the last `tailLines` non-empty lines, working the last
/// 10, idle the last 6 (idle is case-sensitive, the others are not).
pub fn screen_status_default(engine: &str, screen: &str) -> Option<(String, String)> {
    let spec = crate::seat_env::get_engine_spec(engine)?;
    if !spec.has_screen_rules {
        return None;
    }
    let clean = strip_ansi(screen);
    let trimmed = clean.trim_end();
    let mut lines: Vec<&str> = trimmed
        .split('\n')
        .map(|l| l.trim_end())
        .filter(|l| !l.is_empty())
        .collect();
    let tail_n = spec.screen_tail_lines.max(1) as usize;
    if lines.len() > tail_n {
        lines = lines[lines.len() - tail_n..].to_vec();
    }
    let last = |n: usize| -> Vec<&str> {
        if lines.len() > n {
            lines[lines.len() - n..].to_vec()
        } else {
            lines.clone()
        }
    };
    let find_line = |patterns: &[String], hay_lines: &[&str], ci: bool| -> Option<String> {
        let hay = hay_lines.join("\n");
        for pat in patterns {
            let pat_src = if ci { format!("(?i){pat}") } else { pat.clone() };
            let Ok(re) = regex::Regex::new(&pat_src) else {
                continue;
            };
            if re.is_match(&hay) {
                let line = hay_lines
                    .iter()
                    .find(|l| re.is_match(l))
                    .copied()
                    .unwrap_or(hay.as_str())
                    .trim()
                    .to_string();
                return Some(js_slice(&line, 80));
            }
        }
        None
    };
    if let Some(msg) = find_line(&spec.screen_blocked_patterns, &last(14), true) {
        return Some(("blocked".to_string(), msg));
    }
    if find_line(&spec.screen_working_patterns, &last(10), true).is_some() {
        return Some(("working".to_string(), String::new()));
    }
    if find_line(&spec.screen_idle_patterns, &last(6), false).is_some() {
        return Some(("idle".to_string(), String::new()));
    }
    None
}

/// Whether the engine carries any half-dead screen rule.
pub fn has_half_dead_rules(engine: &str) -> bool {
    crate::seat_env::get_engine_spec(engine)
        .is_some_and(|s| !s.half_dead_patterns.is_empty())
}

/// JS `matchHalfDeadScreen(engine, rawScreenText)` over the bundled
/// catalog: strip ANSI, take the last `tailLines` non-empty lines,
/// first case-insensitive pattern hit wins. `None` = no hit (the tick
/// treats it exactly like the JS `{matched:false}` object).
pub fn match_half_dead_screen_default(engine: &str, raw: &str) -> Option<HalfDeadHit> {
    let spec = crate::seat_env::get_engine_spec(engine)?;
    if spec.half_dead_patterns.is_empty() {
        return None;
    }
    let clean = strip_ansi(raw);
    let trimmed = clean.trim_end();
    let mut lines: Vec<&str> = trimmed
        .split('\n')
        .map(|l| l.trim_end())
        .filter(|l| !l.is_empty())
        .collect();
    let tail_n = spec.half_dead_tail_lines.max(1) as usize;
    if lines.len() > tail_n {
        lines = lines[lines.len() - tail_n..].to_vec();
    }
    let tail_text = lines.join("\n");
    for pat in &spec.half_dead_patterns {
        let Ok(re) = regex::Regex::new(&format!("(?i){pat}")) else {
            continue;
        };
        if let Some(m) = re.find(&tail_text) {
            let line = lines
                .iter()
                .find(|l| re.is_match(l))
                .map(|l| l.trim().to_string())
                .unwrap_or_else(|| m.as_str().trim().to_string());
            return Some(HalfDeadHit {
                pattern: pat.clone(),
                line: js_slice(&line, 120),
                matched: true,
            });
        }
    }
    None
}

fn dedupe_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for p in paths {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn resolve_home_candidates(pid: i64, proc_root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: Option<String>| {
        if let Some(s) = p {
            let t = s.trim().to_string();
            if t.starts_with('/') && !out.iter().any(|x| x.to_string_lossy() == t) {
                out.push(PathBuf::from(t));
            }
        }
    };
    if pid > 0 {
        push(read_proc_env_var(pid, "HOME", proc_root));
    }
    push(Some(
        crate::test_guard::home_dir_path(None)
            .to_string_lossy()
            .to_string(),
    ));
    out
}

fn expand_tilde_candidates(raw: &str, homes: &[PathBuf]) -> Vec<PathBuf> {
    let mut expansions: Vec<PathBuf> = Vec::new();
    if raw == "~" {
        expansions.extend(homes.iter().cloned());
    } else if let Some(rest) = raw.strip_prefix("~/") {
        expansions.extend(homes.iter().map(|h| h.join(rest)));
    } else if !raw.is_empty() {
        expansions.push(PathBuf::from(raw));
    }
    let mut with_real = expansions.clone();
    for x in &expansions {
        if let Ok(real) = std::fs::canonicalize(x) {
            with_real.push(real);
        }
    }
    dedupe_paths(with_real)
}

fn collect_fd_matches(
    pid: i64,
    proc_root: &Path,
    matcher: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    if pid <= 0 || !proc_pid_alive(pid, proc_root) {
        return Vec::new();
    }
    let mut hits = Vec::new();
    if let Ok(entries) = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")) {
        for entry in entries.flatten() {
            if let Ok(target) = std::fs::read_link(entry.path())
                && let Some(hit) = matcher(&target.to_string_lossy())
            {
                hits.push(hit);
            }
        }
    }
    hits
}

fn strict_pid_list(req: &LookupNativeIdRequest, pid: i64) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    for raw in [req.pid, req.fg_pid.unwrap_or(0), req.term_pid.unwrap_or(0)] {
        if raw > 0 && !out.contains(&raw) {
            out.push(raw);
        }
    }
    if !out.contains(&pid) {
        out.insert(0, pid);
    }
    out
}

fn strict_unique(
    set: &std::collections::HashSet<String>,
    how_unique: &str,
    how_zero: &str,
    how_multi: &str,
) -> LookupNativeIdOutcome {
    if set.len() == 1 {
        LookupNativeIdOutcome {
            native_id: set.iter().next().cloned(),
            how: Some(how_unique.to_string()),
        }
    } else if set.len() > 1 {
        LookupNativeIdOutcome {
            native_id: Some("?".to_string()),
            how: Some(how_multi.to_string()),
        }
    } else {
        LookupNativeIdOutcome {
            native_id: Some("?".to_string()),
            how: Some(how_zero.to_string()),
        }
    }
}

fn read_claude_session_json_by_pid(dir: &Path, pid: i64) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let text = std::fs::read_to_string(dir.join(format!("{pid}.json"))).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Collect codex session pids for fd lookup: the strict pid list plus
/// term-pid descendants (proc-tree BFS over `stat` ppids), alive only.
fn collect_codex_session_pids(req: &LookupNativeIdRequest) -> Vec<i64> {
    let proc_root = &req.proc_root;
    let mut out: Vec<i64> = Vec::new();
    let push = |p: i64, out: &mut Vec<i64>| {
        if p > 1 && !out.contains(&p) && proc_pid_alive(p, proc_root) {
            out.push(p);
        }
    };
    push(req.pid, &mut out);
    if let Some(f) = req.fg_pid {
        push(f, &mut out);
    }
    if let Some(t) = req.term_pid {
        push(t, &mut out);
        // BFS descendants of the terminal pid.
        let mut children: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(proc_root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let Ok(child) = name.parse::<i64>() else {
                    continue;
                };
                if let Ok(stat) = std::fs::read_to_string(entry.path().join("stat"))
                    && let Some(close) = stat.rfind(')')
                {
                    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
                    if let Some(ppid) = rest.get(1).and_then(|s| s.parse::<i64>().ok()) {
                        children.entry(ppid).or_default().push(child);
                    }
                }
            }
        }
        let mut queue = vec![t];
        let mut visited: HashSet<i64> = HashSet::from([t]);
        while let Some(cur) = queue.first().copied() {
            queue.remove(0);
            for kid in children.get(&cur).cloned().unwrap_or_default() {
                if kid <= 1 || visited.contains(&kid) {
                    continue;
                }
                visited.insert(kid);
                push(kid, &mut out);
                queue.push(kid);
            }
        }
    }
    out
}

fn sqlite_safe_ident(name: &str) -> Option<String> {
    if !name.is_empty()
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        Some(format!("\"{name}\""))
    } else {
        None
    }
}

/// JS `lookupNativeIdByEngine` strict-proc-unique branch
/// (`strictProcUnique`, used by watchdog backfill): only ids the
/// process provably owns (pid registry, open fds, lock files, sqlite
/// presence rows) — exactly one distinct id wins, ambiguity or a miss
/// reports `?` with the JS `how` label. Never guesses from cwd/mtime.
/// Strict native-id lookup (C1490 §V.1): only routes that prove
/// the session belongs to *this* pid (pid registry / proc fd /
/// exact sqlite presence rows). The same-directory-most-recent
/// sqlite route is deliberately NOT taken here — watchdog
/// roster backfill must never guess a stranger's session into
/// the roster. Capture paths use
/// [`lookup_native_id_for_capture`].
/// Expand `roots` downward by up to `max_depth` generations under `proc_root`.
/// Reads `/proc/<p>/task/*/children` first, falling back to `/proc/[0-9]*/stat` ppid.
fn collect_descendant_pids(roots: &[i64], proc_root: &Path, max_depth: usize) -> Vec<i64> {
    let mut out: Vec<i64> = roots.iter().copied().filter(|p| *p > 0).collect();
    let mut visited: HashSet<i64> = out.iter().copied().collect();
    let mut frontier = out.clone();
    let mut stat_children: Option<BTreeMap<i64, Vec<i64>>> = None;
    for _ in 0..max_depth {
        let mut next: Vec<i64> = Vec::new();
        for cur in frontier {
            let mut kids: Vec<i64> = Vec::new();
            if let Ok(tasks) = std::fs::read_dir(proc_root.join(cur.to_string()).join("task")) {
                for t in tasks.flatten() {
                    if let Ok(raw) = std::fs::read_to_string(t.path().join("children")) {
                        for tok in raw.split_whitespace() {
                            if let Ok(k) = tok.parse::<i64>() && k > 1 {
                                kids.push(k);
                            }
                        }
                    }
                }
            }
            if kids.is_empty() {
                let map = stat_children.get_or_insert_with(|| {
                    let mut m: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
                    if let Ok(entries) = std::fs::read_dir(proc_root) {
                        for entry in entries.flatten() {
                            let Ok(child) = entry.file_name().to_string_lossy().parse::<i64>() else {
                                continue;
                            };
                            if let Ok(stat) = std::fs::read_to_string(entry.path().join("stat"))
                                && let Some(close) = stat.rfind(')')
                                && let Some(ppid) = stat[close + 1..]
                                    .split_whitespace()
                                    .nth(1)
                                    .and_then(|s| s.parse::<i64>().ok())
                            {
                                m.entry(ppid).or_default().push(child);
                            }
                        }
                    }
                    m
                });
                if let Some(found) = map.get(&cur) {
                    kids.extend(found.iter().copied().filter(|k| *k > 1));
                }
            }
            for k in kids {
                if visited.insert(k) {
                    out.push(k);
                    next.push(k);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    out
}

pub fn lookup_native_id_default(
    req: &LookupNativeIdRequest,
) -> Result<LookupNativeIdOutcome, String> {
    lookup_native_id_impl(req, false, None)
}

/// Capture-mode native-id lookup (C1490 §V.1): the strict routes
/// plus the same-directory-most-recent sqlite route, used only
/// by rotate's `capture_new_native_id` flow where the seat's own
/// just-launched process is being recognised (and old/snapshot
/// exclusions guard the guess upstream).
pub fn lookup_native_id_for_capture(
    req: &LookupNativeIdRequest,
) -> Result<LookupNativeIdOutcome, String> {
    lookup_native_id_impl(req, true, None)
}

/// Expected-id self-complete verification (I-574): strict proc/store
/// proof matching `expected_native_id` (agy descendant fd + opencode
/// sqlite `(id, cwd)` exact match) without enabling blind cwd guessing.
pub fn lookup_native_id_for_expected(
    req: &LookupNativeIdRequest,
    expected_native_id: &str,
) -> Result<LookupNativeIdOutcome, String> {
    let trimmed = expected_native_id.trim();
    let expected = if trimmed.is_empty() { None } else { Some(trimmed) };
    lookup_native_id_impl(req, false, expected)
}

fn lookup_native_id_impl(
    req: &LookupNativeIdRequest,
    allow_cwd_latest: bool,
    expected_native_id: Option<&str>,
) -> Result<LookupNativeIdOutcome, String> {
    let engine = req.engine.clone().unwrap_or_default();
    let miss = |how: String| {
        Ok(LookupNativeIdOutcome {
            native_id: Some("?".to_string()),
            how: Some(how),
        })
    };
    let Some(spec) = crate::seat_env::get_engine_spec(&engine) else {
        return miss(format!("未知引擎: {engine}"));
    };
    let Some(store) = spec.session_store.clone() else {
        return miss("无 sessionStore 配置".to_string());
    };
    let pid = req.pid;
    if pid <= 0 {
        return miss("缺少进程 pid".to_string());
    }
    let proc_root = req.proc_root.clone();
    let homes = resolve_home_candidates(pid, &proc_root);
    let store_type = store.get("type").and_then(Value::as_str).unwrap_or("");
    match store_type {
        "claudeJson" => {
            let cfg_dir = read_proc_env_var(pid, "CLAUDE_CONFIG_DIR", &proc_root)
                .filter(|s| !s.trim().is_empty());
            let cfg_sessions = cfg_dir.as_ref().map(|c| PathBuf::from(c).join("sessions"));
            let mut dirs: Vec<PathBuf> = Vec::new();
            if let Some(cs) = &cfg_sessions {
                dirs.push(cs.clone());
            }
            if let Some(sd) = store.get("sessionsDir").and_then(Value::as_str) {
                dirs.extend(expand_tilde_candidates(sd, &homes));
            }
            let mut set: HashSet<String> = HashSet::new();
            let mut cfg_hit: Option<String> = None;
            for dir in dedupe_paths(dirs) {
                if let Some(sid) = read_claude_session_json_by_pid(&dir, pid) {
                    if cfg_sessions.as_deref() == Some(dir.as_path()) {
                        cfg_hit = Some(sid.clone());
                    }
                    set.insert(sid);
                }
            }
            if set.len() == 1
                && let Some(hit) = &cfg_hit
                && set.contains(hit)
            {
                return Ok(LookupNativeIdOutcome {
                    native_id: Some(hit.clone()),
                    how: Some("CLAUDE_CONFIG_DIR pid精确".to_string()),
                });
            }
            Ok(strict_unique(
                &set,
                "pid注册表精确",
                "claude 注册表未命中",
                "pid精确 多会话不写",
            ))
        }
        "codexRollout" => {
            let rollout_tail = regex::Regex::new(
                r"(?i)rollout-.*?([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$",
            )
            .expect("static rollout regex");
            let lock_tail = regex::Regex::new(
                r"(?i)thread-writer-locks/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.lock$",
            )
            .expect("static lock regex");
            let mut rollout_set: HashSet<String> = HashSet::new();
            let mut lock_set: HashSet<String> = HashSet::new();
            for spid in collect_codex_session_pids(req) {
                for id in collect_fd_matches(spid, &proc_root, &|t: &str| {
                    rollout_tail
                        .captures(t)
                        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
                }) {
                    rollout_set.insert(id);
                }
                for id in collect_fd_matches(spid, &proc_root, &|t: &str| {
                    lock_tail
                        .captures(t)
                        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
                }) {
                    lock_set.insert(id);
                }
            }
            if rollout_set.len() == 1 {
                return Ok(LookupNativeIdOutcome {
                    native_id: rollout_set.into_iter().next(),
                    how: Some("proc fd rollout精确".to_string()),
                });
            }
            if rollout_set.len() > 1 {
                return miss("proc fd 多会话不写".to_string());
            }
            if lock_set.len() == 1 {
                return Ok(LookupNativeIdOutcome {
                    native_id: lock_set.into_iter().next(),
                    how: Some("proc fd lock精确".to_string()),
                });
            }
            if lock_set.len() > 1 {
                return miss("proc fd 多会话不写".to_string());
            }
            miss("proc fd 未命中".to_string())
        }
        "agyDb" => {
            let Some(cd) = store.get("conversationsDir").and_then(Value::as_str) else {
                return miss("无 sessionStore 配置".to_string());
            };
            let candidate_dirs = expand_tilde_candidates(cd, &homes);
            let roots: Vec<PathBuf> = dedupe_paths(
                candidate_dirs
                    .iter()
                    .filter_map(|d| d.parent().map(Path::to_path_buf))
                    .collect(),
            );
            let mut set: HashSet<String> = HashSet::new();
            let is_uuid_like = |s: &str| {
                !s.contains('/') && s.len() >= 8 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
            };
            let matcher = |t: &str| -> Option<String> {
                for dir in &candidate_dirs {
                    let dir_s = dir.to_string_lossy();
                    if let Some(rest) = t.strip_prefix(&format!("{dir_s}/"))
                        && let Some(base) =
                            rest.strip_suffix(".db").or_else(|| rest.strip_suffix(".pb"))
                        && is_uuid_like(base)
                    {
                        return Some(base.to_string());
                    }
                }
                for root in &roots {
                    let root_s = root.to_string_lossy();
                    if let Some(rest) = t.strip_prefix(&format!("{root_s}/annotations/"))
                        && let Some(base) = rest.strip_suffix(".pbtxt")
                        && is_uuid_like(base)
                    {
                        return Some(base.to_string());
                    }
                    if let Some(rest) = t.strip_prefix(&format!("{root_s}/brain/")) {
                        let segment = rest.split('/').next().unwrap_or_default();
                        if !segment.is_empty() {
                            return Some(segment.to_string());
                        }
                    }
                }
                None
            };
            let base_pids = strict_pid_list(req, pid);
            let scan_pids = collect_descendant_pids(&base_pids, &proc_root, 3);
            for check_pid in scan_pids {
                for id in collect_fd_matches(check_pid, &proc_root, &matcher) {
                    set.insert(id);
                }
            }
            // saw_db: any matched id names an existing `<id>.db` or `<id>.pb` file.
            let saw_db = set.iter().any(|id| {
                candidate_dirs.iter().any(|d| {
                    d.join(format!("{id}.db")).exists() || d.join(format!("{id}.pb")).exists()
                })
            });
            if set.len() > 1 {
                if let Some(exp) = expected_native_id
                    && set.contains(exp)
                {
                    return Ok(LookupNativeIdOutcome {
                        native_id: Some(exp.to_string()),
                        how: Some("proc fd 预期会话精确".to_string()),
                    });
                }
                return miss("proc fd 多会话不写".to_string());
            }
            if set.len() == 1 {
                return Ok(LookupNativeIdOutcome {
                    native_id: set.into_iter().next(),
                    how: Some(
                        if saw_db {
                            "proc fd db精确"
                        } else {
                            "proc fd brain精确"
                        }
                        .to_string(),
                    ),
                });
            }
            miss("agy db 未命中".to_string())
        }
        "sqlite" => {
            // C1475 §1.1: never hard-miss on the liveness type.
            // `sqlitePresence` engines keep the exact pid-row route;
            // `procFdDb` engines (opencode: liveness is procFdDb,
            // session store is the sqlite `session_v2` table) fall
            // through to the cwd route below (engines.mjs sqlite
            // branch step 2), instead of an unconditional miss.
            let liv = spec.liveness.clone().unwrap_or(Value::Null);
            let liv_type = liv
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let raw_db = liv
                .get("dbPath")
                .and_then(Value::as_str)
                .or_else(|| store.get("dbPath").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string();
            let db_path = expand_tilde_candidates(&raw_db, &homes)
                .into_iter()
                .find(|p| p.exists());
            let Some(db_path) = db_path else {
                return miss(format!(
                    "sqlite 文件不存在: {}",
                    store.get("dbPath").and_then(Value::as_str).unwrap_or_default()
                ));
            };
            let Some(conn) = codinghub_engines::sqlite_ro::open_sqlite_readonly(&db_path)
            else {
                return miss(format!(
                    "sqlite 文件不存在: {}",
                    store.get("dbPath").and_then(Value::as_str).unwrap_or_default()
                ));
            };
            // 1) Exact pid presence rows (sqlitePresence only).
            if liv_type == "sqlitePresence"
                && let (Some(tbl), Some(sess), Some(pid_col)) = (
                    liv.get("table").and_then(Value::as_str).and_then(sqlite_safe_ident),
                    liv.get("sessionCol").and_then(Value::as_str).and_then(sqlite_safe_ident),
                    liv.get("pidCol").and_then(Value::as_str).and_then(sqlite_safe_ident),
                )
            {
                let sql = format!("SELECT {sess} AS sid FROM {tbl} WHERE {pid_col} = ?1");
                let mut rows: Vec<String> = Vec::new();
                if let Ok(mut stmt) = conn.prepare(&sql)
                    && let Ok(mut qrows) = stmt.query([pid])
                {
                    while let Ok(Some(row)) = qrows.next() {
                        if let Ok(s) = row.get::<_, String>(0)
                            && !s.trim().is_empty()
                        {
                            rows.push(s);
                        } else if let Ok(n) = row.get::<_, i64>(0) {
                            rows.push(n.to_string());
                        }
                    }
                }
                let set: HashSet<String> = rows.into_iter().collect();
                if !set.is_empty() {
                    return Ok(strict_unique(
                        &set,
                        "sqlite runtime_presence pid 精确",
                        &format!("{engine} sqlite 未命中"),
                        "sqlite pid精确 多会话不写",
                    ));
                }
                // Zero pid rows: fall through to the cwd route.
            }
            // 2) Cwd route:
            // - C1490 §V.1: `allow_cwd_latest` is capture-only (`lookup_native_id_for_capture`).
            let cwd = std::fs::read_link(proc_root.join(pid.to_string()).join("cwd"))
                .ok()
                .map(|target| target.to_string_lossy().to_string())
                .filter(|s| !s.trim().is_empty());
            if let Some(cwd) = cwd
                && let (Some(tbl), Some(id_col), Some(cwd_col)) = (
                    store
                        .get("table")
                        .and_then(Value::as_str)
                        .and_then(sqlite_safe_ident),
                    store
                        .get("idCol")
                        .and_then(Value::as_str)
                        .and_then(sqlite_safe_ident),
                    store
                        .get("cwdCol")
                        .and_then(Value::as_str)
                        .and_then(sqlite_safe_ident),
                )
            {
                // C1490 §V.4: realpath-first directory spellings.
                let real_cwd = codinghub_project::test_guard::safe_realpath(Path::new(&cwd))
                    .to_string_lossy()
                    .to_string();
                let mut dir_candidates = vec![real_cwd];
                if !dir_candidates.contains(&cwd) {
                    dir_candidates.push(cwd.clone());
                }
                if allow_cwd_latest {
                    let time_col = store
                        .get("timeCol")
                        .and_then(Value::as_str)
                        .and_then(sqlite_safe_ident);
                    let extra = store
                        .get("whereSql")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| format!(" AND ({s})"))
                        .unwrap_or_default();
                    let order = time_col
                        .as_deref()
                        .map(|t| format!(" ORDER BY {t} DESC"))
                        .unwrap_or_default();
                    let sql = format!(
                        "SELECT {id_col} AS sid FROM {tbl} WHERE {cwd_col} = ?1{extra}{order} LIMIT 1"
                    );
                    for dir_candidate in &dir_candidates {
                        if let Ok(mut stmt) = conn.prepare(&sql)
                            && let Ok(mut qrows) = stmt.query([dir_candidate.as_str()])
                            && let Ok(Some(row)) = qrows.next()
                            && let Ok(sid) = row.get::<_, String>(0)
                            && !sid.trim().is_empty()
                        {
                            return Ok(LookupNativeIdOutcome {
                                native_id: Some(sid),
                                how: Some("sqlite cwd 最近匹配".to_string()),
                            });
                        }
                    }
                }
            }
            miss(format!("{engine} sqlite 未命中"))
        }
        "piSessions" => {
            let tail =
                regex::Regex::new(r"(?i)_([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$")
                    .expect("static pi session regex");
            let mut set: HashSet<String> = HashSet::new();
            for check_pid in strict_pid_list(req, pid) {
                for id in collect_fd_matches(check_pid, &proc_root, &|t: &str| {
                    tail.captures(t)
                        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
                }) {
                    set.insert(id);
                }
            }
            Ok(strict_unique(
                &set,
                "proc fd pi session精确",
                "pi sessions 未命中",
                "proc fd 多会话不写",
            ))
        }
        "kimiWire" => {
            let mut set: HashSet<String> = HashSet::new();
            let mut saw_fd = false;
            let home_dir_raw = store
                .get("homeDir")
                .and_then(Value::as_str)
                .unwrap_or("~/.kimi-code")
                .to_string();
            let home_candidates = expand_tilde_candidates(&home_dir_raw, &homes);
            let locks_dirs: Vec<PathBuf> = if let Some(ld) = store.get("locksDir").and_then(Value::as_str) {
                expand_tilde_candidates(ld, &homes)
            } else {
                home_candidates
                    .iter()
                    .map(|h| h.join("locks").join("sessions"))
                    .collect()
            };
            let iso_home = read_proc_env_var(pid, "KIMI_CODE_HOME", &proc_root)
                .filter(|s| !s.trim().is_empty());
            let mut candidate_dirs: Vec<PathBuf> = Vec::new();
            if let Some(iso) = &iso_home {
                candidate_dirs.extend(
                    expand_tilde_candidates(&format!("{iso}/locks/sessions"), &homes),
                );
            }
            candidate_dirs.extend(locks_dirs);
            let file_re = regex::Regex::new(
                r"(?i)^((?:session_)?[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.lock$",
            )
            .expect("static kimi lock regex");
            for dir in dedupe_paths(candidate_dirs) {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".lock") {
                        continue;
                    }
                    let Ok(text) = std::fs::read_to_string(entry.path()) else {
                        continue;
                    };
                    let head: String = text.chars().take(4096).collect();
                    let Ok(json) = serde_json::from_str::<Value>(&head) else {
                        continue;
                    };
                    if json.get("pid").and_then(Value::as_i64) != Some(pid) {
                        continue;
                    }
                    if !proc_pid_alive(pid, &proc_root) {
                        continue;
                    }
                    let file_sid = file_re
                        .captures(&name)
                        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
                    let json_sid = json
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    if let Some(sid) = file_sid.or(json_sid) {
                        // C1490 §V.3: bare form only, so the
                        // `session_`-prefixed twin from another
                        // store cannot split the strict set.
                        set.insert(
                            sid.strip_prefix("session_")
                                .unwrap_or(&sid)
                                .to_string(),
                        );
                    }
                }
            }
            let wire_re = regex::Regex::new(
                r"(?i)/sessions/[^/]+/(session_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})/agents/[^/]+/wire\.jsonl$",
            )
            .expect("static kimi wire regex");
            for check_pid in strict_pid_list(req, pid) {
                for id in collect_fd_matches(check_pid, &proc_root, &|t: &str| {
                    wire_re
                        .captures(t)
                        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
                }) {
                    saw_fd = true;
                    // C1490 §V.3: wire paths carry the prefixed
                    // form; normalize to bare before the strict set.
                    set.insert(
                        id.strip_prefix("session_")
                            .unwrap_or(&id)
                            .to_string(),
                    );
                }
            }
            if set.len() > 1 {
                return miss("proc fd 多会话不写".to_string());
            }
            if set.len() == 1 {
                return Ok(LookupNativeIdOutcome {
                    native_id: set.into_iter().next(),
                    how: Some(
                        if saw_fd {
                            "proc fd wire.jsonl 精确"
                        } else {
                            "kimi 锁文件 pid精确"
                        }
                        .to_string(),
                    ),
                });
            }
            miss("kimi 会话未命中".to_string())
        }
        _ => miss(format!("不支持的 store 类型: {store_type}")),
    }
}

/// Default argv native-id extraction (`extractIdFromArgv` over the
/// bundled catalog), shared by the tick and the deps wiring.
pub fn extract_native_id_default(
    member: &roster_mod::RosterMember,
    g: &TerminalObservation,
) -> Option<String> {
    let engine = member.engine.as_deref().unwrap_or_default();
    crate::rotate::surgery::extract_id_from_argv_default(engine, &g.fg_argv.join(" "))
}

/// Real storage measurement for the tick overlimit check: delegates to
/// the rotate surgery default (`measureSessionStorage` subset over
/// bundled engine rules: file stat + `/proc` VmRSS for zcode).
/// T855 (I-562): check `/proc/meminfo` MemAvailable / MemTotal >= `min_ratio`.
/// Returns `true` when meminfo is unavailable (e.g. non-Linux / mock proc root)
/// so tests without a fake meminfo file are unaffected.
pub fn mem_available_ratio_at_least(proc_root: &Path, min_ratio: f64) -> bool {
    let Ok(text) = std::fs::read_to_string(proc_root.join("meminfo")) else {
        return true;
    };
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_ascii_whitespace().next().and_then(|s| s.parse().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_ascii_whitespace().next().and_then(|s| s.parse().ok());
        }
    }
    match (total_kb, avail_kb) {
        (Some(t), Some(a)) if t > 0 => (a as f64 / t as f64) >= min_ratio,
        _ => true,
    }
}

pub fn measure_storage_default(
    member: &roster_mod::RosterMember,
    g: &TerminalObservation,
    proc_root: &Path,
    terminal_io: &Arc<dyn crate::traits::TerminalIo>,
    mail_sender: &Arc<dyn crate::traits::MailSender>,
) -> Option<overlimit::StorageMeasurement> {
    let engine = member.engine.as_deref().unwrap_or_default();
    // T855 (I-561): resolve the seat's real account home instead of passing
    // `member.home` (which is the project working directory).
    let account_home = g
        .labels
        .get("agent_panel.account_home")
        .or_else(|| g.labels.get("codinghub.agy_home"))
        .map(|s| s.trim())
        .filter(|h| !h.is_empty() && *h != "—" && *h != "-")
        .map(PathBuf::from)
        .or_else(|| {
            g.fg_pid
                .or(g.pid)
                .and_then(|pid| read_proc_env_var(pid, "HOME", proc_root))
                .map(|s| s.trim().to_string())
                .filter(|h| !h.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            member
                .home
                .as_deref()
                .map(str::trim)
                .filter(|h| !h.is_empty() && *h != "—" && *h != "-")
                .map(PathBuf::from)
                .filter(|p| {
                    g.cwd.as_deref().map(Path::new) != Some(p.as_path())
                        && !p.join("ledger").join("roster.md").exists()
                })
        });
    let roster_native_id = member
        .native_id
        .clone()
        .filter(|n| !n.trim().is_empty() && n != "?" && n != "—");
    let live_native_id = extract_native_id_default(member, g)
        .or_else(|| g.labels.get("agent_panel.session_id").cloned())
        .or_else(|| g.labels.get("codinghub.native_id").cloned())
        .filter(|n| !n.trim().is_empty() && n != "?" && n != "—");
    let deps = crate::rotate::RotateDeps::new(terminal_io.clone(), mail_sender.clone());
    let measure_for = |nid: Option<String>| -> Option<overlimit::StorageMeasurement> {
        let ctx = crate::rotate::ListSessionsCtx {
            pid: g.pid.or(g.fg_pid),
            fg_pid: g.fg_pid,
            term_pid: g.pid,
            cwd: g.cwd.clone().map(PathBuf::from),
            fg_argv: g.fg_argv.join(" "),
            home: account_home.clone(),
            proc_root: Some(proc_root.to_path_buf()),
            native_id: nid,
        };
        let info = crate::rotate::surgery::measure_session_storage_default(engine, &ctx, &deps);
        if info.jsonl_bytes.is_none() && info.db_bytes.is_none() && info.rss_mb.is_none() {
            return None;
        }
        Some(overlimit::StorageMeasurement {
            db_bytes: info.db_bytes.map(|v| v as f64),
            jsonl_bytes: info.jsonl_bytes.map(|v| v as f64),
            rss_mb: info.rss_mb,
            display_label: info.display_label,
        })
    };
    // C1680 #3: live session is authoritative; ONLY fall back to roster when live cannot be measured (never max).
    match (live_native_id, roster_native_id) {
        (Some(live), Some(roster)) if live != roster => {
            measure_for(Some(live)).or_else(|| measure_for(Some(roster)))
        }
        (Some(live), _) => measure_for(Some(live)),
        (None, roster) => measure_for(roster),
    }
}

/// Real subcli orphan reaping through `codinghub_subcli::runner`
/// (JS `reapSubcliJobs`). Failures yield an empty round with a log
/// line instead of a fabricated success.
pub fn reap_subcli_default(
    root: &Path,
    now_ms: i64,
    env: &BTreeMap<String, String>,
    timeout_ms: i64,
) -> Result<Vec<ReapedJob>, String> {
    // C1464 §8: real env + 15s budget (never an empty env, which
    // could misjudge live jobs); errors propagate to the ledger.
    let run = move |root: PathBuf, env: BTreeMap<String, String>| {
        codinghub_subcli::runner::reap_jobs(&root, &env, None, None, now_ms)
            .map(|res| {
                res.reaped
                    .into_iter()
                    .map(|item| ReapedJob {
                        job: item.job,
                        reason: Some(item.reason),
                    })
                    .collect::<Vec<_>>()
            })
            .map_err(|e| e.to_string())
    };
    if timeout_ms > 0 {
        let (tx, rx) = std::sync::mpsc::channel();
        let root_c = root.to_path_buf();
        let env_c = env.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run(root_c, env_c));
        });
        match rx.recv_timeout(std::time::Duration::from_millis(timeout_ms as u64)) {
            Ok(res) => res,
            Err(_) => Err(format!("reap timeout after {timeout_ms}ms")),
        }
    } else {
        run(root.to_path_buf(), env.clone())
    }
}

/// Real daily subcli GC through `codinghub_subcli::worktree`
/// (JS `gcProject`). Errors propagate so the ledger records the
/// failure honestly instead of a fake clean sweep. C1464 §8: the
/// real tick env and the 15s budget are honoured.
pub fn gc_subcli_default(
    root: &Path,
    days: i64,
    force: bool,
    now_ms: i64,
    timeout_ms: i64,
    env: &BTreeMap<String, String>,
) -> Result<GcRawOutcome, String> {
    let run = move |root: PathBuf, env: BTreeMap<String, String>| {
        codinghub_subcli::worktree::gc_project(&root, days, force, now_ms, &env).map(|res| {
            GcRawOutcome {
                ok: true,
                detail: None,
                deleted_jobs: res.deleted_jobs,
                protected_jobs: res.protected_jobs,
                timed_out: false,
                errors: res.errors,
            }
        })
    };
    if timeout_ms > 0 {
        let (tx, rx) = std::sync::mpsc::channel();
        let root_c = root.to_path_buf();
        let env_c = env.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run(root_c, env_c));
        });
        match rx.recv_timeout(std::time::Duration::from_millis(timeout_ms as u64)) {
            Ok(res) => res.map_err(|e| e.to_string()),
            Err(_) => Err(format!("gc timeout after {timeout_ms}ms")),
        }
    } else {
        run(root.to_path_buf(), env.clone()).map_err(|e| e.to_string())
    }
}

/// Real `needsHeal` (`revive::needs_heal`) over a watchdog observation.
pub fn default_needs_heal(
    member: &roster_mod::RosterMember,
    g: &TerminalObservation,
    root: &Path,
) -> bool {
    default_needs_heal_with(member, g, root, Path::new("/proc"))
}

pub fn default_needs_heal_with(
    member: &roster_mod::RosterMember,
    g: &TerminalObservation,
    root: &Path,
    proc_root: &Path,
) -> bool {
    let obs = crate::revive::ReviveMemberObs {
        member: member.clone(),
        g: g.clone(),
        core_seat_state: None,
        resume_runtime: None,
    };
    crate::revive::needs_heal(
        &obs,
        Some(root),
        &crate::revive::NeedsHealOptions {
            proc_root: Some(proc_root.to_path_buf()),
            ..Default::default()
        },
    )
}

/// Real heal (`revive::heal_member`) adapter for the watchdog tick.
///
/// C1464 §1: every field the JS `tryHeal` passes (watchdog.mjs
/// heal ctx) is forwarded — roster `fullAccess`, `seatEnvs`, the
/// ledger log callback (via `log_sink`), the tick environment and
/// the proc root — so a `full_access: false` project revives
/// without full-access flags, exactly like the JS path.
pub fn heal_with_defaults(
    req: &HealRequest,
    terminal_io: &Arc<dyn crate::traits::TerminalIo>,
) -> HealOutcome {
    let mut ctx = crate::revive::HealContext::new(terminal_io.clone(), req.full_access);
    ctx.root = req.root.clone();
    ctx.members = req.members.clone();
    ctx.allow_rotating_retry = req.allow_rotating_retry;
    ctx.seat_envs = req.seat_envs.clone();
    ctx.env = req.env.clone();
    ctx.proc_root = req.proc_root.clone();
    if let Some(shared) = &req.used_corpses {
        ctx.used_corpses = shared.clone();
    }
    if let Some(sink) = &req.log_sink {
        let sink = Arc::clone(sink);
        ctx.on_log = Arc::new(move |event: &str, detail: &str| {
            if let Ok(mut guard) = sink.lock() {
                guard.push((event.to_string(), detail.to_string()));
            }
        });
    }
    let obs = crate::revive::ReviveMemberObs {
        member: req.member.clone(),
        g: req.observation.clone(),
        core_seat_state: req.core_seat_state.clone(),
        resume_runtime: None,
    };
    match crate::revive::heal_member(&obs, &ctx) {
        Ok(out) => HealOutcome {
            ok: out.ok,
            term: out.term,
            reason: Some(out.reason),
            detail: Some(out.detail),
        },
        Err(e) => HealOutcome {
            ok: false,
            term: None,
            reason: Some("error".to_string()),
            detail: Some(e.message.clone()),
        },
    }
}

/// Invoke the injected healer with per-seat fault isolation: a
/// panicking healer degrades to a failed heal outcome for that seat
/// only, so the remaining seats in the tick are still processed
/// (JS call sites run under the tick's per-seat error umbrella).
pub fn call_heal_isolated(heal: &HealMemberFn, req: &HealRequest) -> HealOutcome {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| heal(req))) {
        Ok(out) => out,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "healer panicked".to_string());
            HealOutcome {
                ok: false,
                term: None,
                reason: Some("error".to_string()),
                detail: Some(detail),
            }
        }
    }
}

/// Real engine-ready wait (`revive::wait_for_engine_ready`) adapter.
pub fn wait_ready_with_terminal(
    term: &str,
    engine: &str,
    terminal_io: &Arc<dyn crate::traits::TerminalIo>,
    root: &Path,
) -> WaitReadyOutcome {
    let opts = crate::revive::WaitReadyOptions {
        terminal_io: Some(terminal_io.clone()),
        project_root: Some(root.to_path_buf()),
        ..Default::default()
    };
    let res = crate::revive::wait_for_engine_ready(term, engine, &opts);
    WaitReadyOutcome {
        ready: res.ready,
        timed_out: res.timed_out,
        status: res.status,
    }
}

/// Real hard-fallback launch (C1464 §3): spawns the C1448 §1
/// independent worker process (`rotate-worker --hard-fallback
/// --watchdog-internal`) and returns the **real child pid**. The
/// watchdog-internal caller marker is used — never `human`
/// impersonation — and a seat whose surgery is already running
/// (verified live lock owner) is never launched twice. `None` when
/// the roster cannot be read, the role is unknown, a surgery is
/// already in progress, or the spawn itself fails (the tick then
/// records the failure honestly).
pub fn spawn_rotate_hard_fallback_default(
    role: &str,
    root: &Path,
    _terminal_io: &Arc<dyn crate::traits::TerminalIo>,
    _mail_sender: &Arc<dyn crate::traits::MailSender>,
) -> Option<i64> {
    let roster = roster_mod::parse_roster(root).ok()?;
    let member = roster
        .members
        .iter()
        .find(|m| m.role == role || m.name == role)?
        .clone();
    if crate::rotate::lock::surgery_in_progress(root, &member.role, Path::new("/proc")) {
        return None;
    }
    // C1490 §I.2: the watchdog hard cut takes the same per-seat
    // `flock` as cmdExec/cmdForce — a busy flock means a launch
    // (human or watchdog) already owns this seat, so only one of
    // them proceeds. The fd rides along to the worker (§I.3) and
    // the launch only reports its pid after adoption (§I.5).
    let flock_guard = match crate::rotate::lock::try_acquire_rotate_flock(root, &member.role) {
        Ok(Some(guard)) => guard,
        Ok(None) => return None,
        Err(e) => {
            eprintln!("watchdog hard-fallback flock acquire failed ({role}): {e}");
            return None;
        }
    };
    // C1480 §2: before deriving the independent worker, persist a
    // one-time `workerNonce` plus the real caller credential
    // (`watchdog`, never `human`) into the rotate lock; the worker
    // verifies the nonce and acts under the lock-recorded caller.
    let worker_nonce = match crate::rotate::write_worker_credential_to_lock(
        root,
        &member.role,
        &crate::rotate::RotateCaller::watchdog_internal(),
    ) {
        Ok(nonce) => nonce,
        Err(e) => {
            eprintln!(
                "watchdog hard-fallback worker credential write failed ({role}): {e}"
            );
            return None;
        }
    };
    let req = crate::rotate::DetachedWorkerReq {
        root: root.to_path_buf(),
        role: member.role.clone(),
        hard_fallback: true,
        watchdog_internal: true,
        worker_nonce: Some(worker_nonce),
        lock_fd: Some(flock_guard.fd()),
        ..Default::default()
    };
    match crate::rotate::default_spawn_detached_worker(&req) {
        Ok(pid) => {
            // C1490 §I.5: confirm adoption before reporting the
            // pid; a child that died or never took over is
            // terminated and reported as not launched. Our own
            // guard fd closes on return — the worker's inherited
            // dup keeps the flock held seamlessly.
            let adoption_timeout_ms = std::env::var("ROTATE_WORKER_ADOPTION_TIMEOUT_MS")
                .ok()
                .and_then(|raw| raw.trim().parse::<i64>().ok())
                .unwrap_or(3_000);
            // C1501 §I.1/§I.3: adoption must carry this launch's
            // nonce; an unadopted child is terminated to confirmed
            // exit (SIGTERM → grace → SIGKILL) before this guard
            // drops and releases the flock.
            if let Err(e) = crate::rotate::lock::await_worker_adoption(
                root,
                &member.role,
                pid,
                adoption_timeout_ms,
                req.worker_nonce.as_deref(),
                &|child| crate::revive::is_pid_alive(child, Path::new("/proc")),
            ) {
                eprintln!("watchdog hard-fallback worker adoption failed ({role}): {e}");
                if pid > 0 {
                    crate::rotate::lock::terminate_unadopted_worker(pid, &|child| {
                        crate::revive::is_pid_alive(child, Path::new("/proc"))
                    });
                }
                None
            } else {
                Some(pid)
            }
        }
        Err(e) => {
            eprintln!("watchdog hard-fallback spawn failed ({role}): {e}");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Shared tick dependencies (injected closures + the two external traits)
// ---------------------------------------------------------------------------

/// Heal outcome (JS `healMember` result subset used by watchdog).
#[derive(Debug, Clone, Default)]
pub struct HealOutcome {
    /// Whether the seat came back.
    pub ok: bool,
    /// New terminal address when the shell changed.
    pub term: Option<String>,
    /// Failure reason (`paused`/`locked`/`rotating`/`broken`/
    /// `survivor`/other).
    pub reason: Option<String>,
    /// Failure detail for the ledger event.
    pub detail: Option<String>,
}

/// Heal log sink shared with the tick ledger (JS `onLog`).
pub type HealLogSink = Arc<Mutex<Vec<(String, String)>>>;

/// Request handed to the injected healer.
#[derive(Debug, Clone)]
pub struct HealRequest {
    /// Project root.
    pub root: PathBuf,
    /// Seat member snapshot.
    pub member: roster_mod::RosterMember,
    /// Terminal observation at heal time.
    pub observation: TerminalObservation,
    /// Full (non-paused) member list.
    pub members: Vec<roster_mod::RosterMember>,
    /// Rotating-retry allowance (takeover path).
    pub allow_rotating_retry: bool,
    /// Tick-shared consumed-corpse registry (JS module-level
    /// `USED_CORPSES`): shells already taken by an earlier seat in
    /// the same tick are handed to later heals so two seats never
    /// revive into the same corpse shell. `None` = private set.
    pub used_corpses: Option<Arc<Mutex<HashSet<String>>>>,
    /// Roster `fullAccess` (JS `fullAccess: roster.fullAccess`,
    /// watchdog.mjs tryHeal): required, never defaulted here.
    pub full_access: bool,
    /// Persisted seat-env rows (JS `seatEnvs: roster.seatEnvs`).
    pub seat_envs: Option<Vec<roster_mod::SeatEnv>>,
    /// Tick environment map (proc-root / test-guard / probe env).
    pub env: Option<HashMap<String, String>>,
    /// Proc root for pid/env probes.
    pub proc_root: PathBuf,
    /// Heal log sink (JS `onLog: (n, d) => ev(L, n, d)`): lines the
    /// heal emits drain into the tick ledger by the caller.
    pub log_sink: Option<HealLogSink>,
    /// Core seat-state record for this seat, when the required
    /// `SeatStateSource` has one (core mode).
    pub core_seat_state: Option<Value>,
}

/// `waitForEngineReady` outcome subset.
#[derive(Debug, Clone, Default)]
pub struct WaitReadyOutcome {
    /// Whether the engine became ready.
    pub ready: bool,
    /// Whether the wait timed out.
    pub timed_out: bool,
    /// Last observed status label.
    pub status: Option<String>,
}

/// Legacy inbox flush counts.
#[derive(Debug, Clone, Copy, Default)]
pub struct FlushInboxOutcome {
    /// Letters migrated into the mailbox queue.
    pub flushed: usize,
    /// Corrupt letters left behind.
    pub corrupt: usize,
    /// Failed migrations.
    pub failed: usize,
}

/// One reaped subcli orphan (JS `reapSubcliJobs` rows).
#[derive(Debug, Clone, PartialEq)]
pub struct ReapedJob {
    /// Job id.
    pub job: String,
    /// Reap reason.
    pub reason: Option<String>,
}


/// Shared typed-sender closure type (JS `sendTypedFn`): returns the
/// minted letter id, when the send path mints one.
pub type SendTypedArc = Arc<dyn Fn(&str, &[String]) -> Option<String> + Send + Sync>;
/// Bare typed-sender trait object (borrowed form of [`SendTypedArc`]).
pub type SendTypedFnInner = dyn Fn(&str, &[String]) -> Option<String>;
/// Observation provider (`hcGet` equivalent).
pub type ObservationProviderFn = Arc<dyn Fn(&roster_mod::RosterMember) -> TerminalObservation + Send + Sync>;
/// Needs-heal predicate.
pub type NeedsHealFn = Arc<dyn Fn(&roster_mod::RosterMember, &TerminalObservation, &Path) -> bool + Send + Sync>;
/// Heal implementation.
pub type HealMemberFn = Arc<dyn Fn(&HealRequest) -> HealOutcome + Send + Sync>;
/// Engine-ready wait.
pub type WaitReadyFn = Arc<dyn Fn(&str, &str) -> WaitReadyOutcome + Send + Sync>;
/// Label writer (`hc label term k=v`).
pub type SetLabelFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
/// Key sender (`hc keys term key`); returns whether the key was
/// really sent (C1464 §10 trust-box honesty).
pub type SendKeysFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
/// Detached rotate hard-fallback spawner.
pub type SpawnHardFallbackFn = Arc<dyn Fn(&str, &Path) -> Option<i64> + Send + Sync>;
/// Legacy inbox flush.
pub type FlushInboxFn = Arc<dyn Fn(&Path, &str, &str) -> FlushInboxOutcome + Send + Sync>;
/// Session-storage measurement.
pub type MeasureStorageFn = Arc<dyn Fn(&roster_mod::RosterMember, &TerminalObservation) -> Option<overlimit::StorageMeasurement> + Send + Sync>;
/// Native-id extractor.
pub type ExtractNativeIdFn = Arc<dyn Fn(&roster_mod::RosterMember, &TerminalObservation) -> Option<String> + Send + Sync>;
/// Native-id lookup.
pub type LookupNativeIdFn = Arc<dyn Fn(&LookupNativeIdRequest) -> Result<LookupNativeIdOutcome, String> + Send + Sync>;
/// Half-dead screen matcher.
pub type HalfDeadMatchFn = Arc<dyn Fn(&str, &str) -> Option<HalfDeadHit> + Send + Sync>;
/// Screen-rule status probe.
pub type ScreenStatusFn = Arc<dyn Fn(&str, &str) -> Option<(String, String)> + Send + Sync>;
/// Core seat-state fetcher inner trait.
pub type CoreSeatFetchFnInner = dyn Fn(&Path, i64) -> Option<Vec<Value>>;
/// Core seat-state fetcher.
pub type CoreSeatFetchFn = Arc<dyn Fn(&Path, i64) -> Option<Vec<Value>> + Send + Sync>;
/// `hc.list` rpc fetcher.
pub type ListTerminalsRpcFn = Arc<dyn Fn(&Path) -> Option<Vec<Value>> + Send + Sync>;
/// `seat.state.get` rpc fetcher inner trait.
pub type SeatStateRpcFnInner = dyn Fn(&str, Option<&Path>) -> Option<Value>;
/// `seat.state.get` rpc fetcher.
pub type SeatStateRpcFn = Arc<dyn Fn(&str, Option<&Path>) -> Option<Value> + Send + Sync>;
/// Subcli orphan reaper.
pub type ReapSubcliFn = Arc<
    dyn Fn(&Path, i64, &BTreeMap<String, String>, i64) -> Result<Vec<ReapedJob>, String>
        + Send
        + Sync,
>;
/// Subcli gcProject: `(root, days, force, nowMs, timeoutMs, env)`.
pub type GcProjectFn = Arc<
    dyn Fn(&Path, i64, bool, i64, i64, &BTreeMap<String, String>) -> Result<GcRawOutcome, String>
        + Send
        + Sync,
>;
/// Pid RSS reader.
pub type ReadPidRssFn = Arc<dyn Fn(i64, &Path) -> Option<i64> + Send + Sync>;
/// Roster member writer for backfill.
pub type UpdateMemberFn = Arc<dyn Fn(&Path, &str, &str, &(dyn Fn(&str, &str) + Sync)) -> Result<roster_mod::UpdateRosterMemberResult, String> + Send + Sync>;
/// Seat-env upsert for backfill.
pub type UpsertSeatEnvFn = Arc<dyn Fn(&Path, &[roster_mod::SeatEnv]) -> Result<roster_mod::UpsertSeatEnvResult, String> + Send + Sync>;
/// Rotating probe override.
pub type IsRoleRotatingFn = Arc<dyn Fn(&Path, &str, &BTreeMap<String, String>) -> Option<String> + Send + Sync>;

/// Kick closure inner trait (`kickMail` equivalent).
pub type KickFnInner = dyn Fn(&Path, &str);
/// Idle re-verification closure inner trait.
pub type CheckIdleFnInner = dyn Fn() -> bool;
/// One-shot storage measurement inner trait.
pub type MeasureOnceFnInner = dyn Fn() -> Option<overlimit::StorageMeasurement>;
/// Mail reader inner trait.
pub type ReadMailFnInner = dyn Fn(&Path, &str, &str) -> Option<Value>;
/// Event sink inner trait.
pub type OnEventFnInner = dyn Fn(&str, &str);
/// Sync log sink inner trait.
pub type LogSyncFnInner = dyn Fn(&str, &str) + Sync;
/// Ledger params-line parse tuple.
pub type ParamsLineTuple = (i64, i64, Option<i64>, Option<i64>, Option<i64>);

/// Storage-label measurement for registry enrichment.
pub type MeasureLabelFn = dyn Fn(&Path, &roster_mod::RosterMember) -> Option<String>;

/// Injected tick dependencies. The two external gateways
/// (`terminal_io`, `mail_sender`) are **required** — there is no
/// silent `None` default. Every library-internal capability is
/// wired to its real implementation by [`WatchdogDeps::new`];
/// hook fields stay `Option` only so tests can override a specific
/// behavior, and clearing one falls back to the same real default
/// at the call site instead of silently skipping the work.
#[derive(Clone)]
pub struct WatchdogDeps {
    /// Terminal gateway (required).
    pub terminal_io: Arc<dyn crate::traits::TerminalIo>,
    /// Mail gateway (required; default send path + kicks).
    pub mail_sender: Arc<dyn crate::traits::MailSender>,
    /// Typed send closure returning the minted letter id.
    pub send_typed_fn: Option<SendTypedArc>,
    /// Per-seat observation provider (JS `hcGet`).
    pub get_observation: Option<ObservationProviderFn>,
    /// `hcCoreReachable` probe.
    pub hc_core_reachable: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// `needsHeal(memberObs, root)` predicate.
    pub needs_heal: Option<NeedsHealFn>,
    /// `healMember` implementation.
    pub heal: Option<HealMemberFn>,
    /// `waitForEngineReady(term, engine)`.
    pub wait_ready: Option<WaitReadyFn>,
    /// Lifecycle label writer (`setHcLifecycle`).
    pub set_lifecycle: Option<SetLabelFn>,
    /// Generic `hc label term k=v` writer (agy_home calibration).
    pub set_label: Option<SetLabelFn>,
    /// `hc keys term key` sender (trust-box answers).
    pub send_keys: Option<SendKeysFn>,
    /// Detached `rotate --exec --hard-fallback` spawner.
    pub spawn_rotate_hard_fallback: Option<SpawnHardFallbackFn>,
    /// Legacy `.inbox/` flush (JS `flushInboxQueue`).
    pub flush_inbox: Option<FlushInboxFn>,
    /// Session-storage measurement for overlimit checks.
    pub measure_storage: Option<MeasureStorageFn>,
    /// Native-id extraction from fg argv (JS `extractIdFromArgv`).
    pub extract_native_id: Option<ExtractNativeIdFn>,
    /// Strict native-id lookup for backfill.
    pub lookup_native_id: Option<LookupNativeIdFn>,
    /// Half-dead screen matcher (JS `matchHalfDeadScreen`).
    pub half_dead_match: Option<HalfDeadMatchFn>,
    /// Screen-rule status probe: `(engine, screen) -> (state, msg)`.
    pub screen_status: Option<ScreenStatusFn>,
    /// Core in-memory seat-state source (**required**, C1464 §2:
    /// replaces the former default-`None` `core_fetch` /
    /// `list_terminals_rpc` / `seat_state_rpc` seams so default
    /// `core` mode reads seat state directly, no socket).
    pub seat_state_source: Arc<dyn crate::traits::SeatStateSource>,
    /// Subcli orphan reaper (JS `reapSubcliJobs`).
    pub reap: Option<ReapSubcliFn>,
    /// Subcli gcProject (JS `gcProject` deps point).
    pub gc: Option<GcProjectFn>,
    /// Subcli gc throttle override (JS `deps.intervalMs`).
    pub gc_interval_ms: Option<i64>,
    /// Pid RSS reader override.
    pub read_pid_rss: Option<ReadPidRssFn>,
    /// Roster member writer for backfill (JS `updateRosterMember`).
    pub update_member: Option<UpdateMemberFn>,
    /// Seat-env upsert for backfill (JS `upsertRosterSeatEnv`).
    pub upsert_seat_env: Option<UpsertSeatEnvFn>,
    /// Rotating probe override (JS `isRoleRotating`).
    pub is_role_rotating: Option<IsRoleRotatingFn>,
}

impl WatchdogDeps {
    /// Fully wired dependencies: both external gateways are required
    /// arguments, and every library-internal hook defaults to the
    /// real implementation (revive heal / needs-heal / ready-wait,
    /// rotate hard fallback, storage measurement, native-id lookup,
    /// screen rules, draft recognition, subcli gc/reap, inbox flush,
    /// trust keys, unread-alert spec, label/keys via `TerminalIo`).
    pub fn new(
        terminal_io: Arc<dyn crate::traits::TerminalIo>,
        mail_sender: Arc<dyn crate::traits::MailSender>,
        seat_state_source: Arc<dyn crate::traits::SeatStateSource>,
    ) -> Self {
        let heal_terminal = terminal_io.clone();
        let wait_terminal = terminal_io.clone();
        let label_terminal = terminal_io.clone();
        let label_terminal2 = terminal_io.clone();
        let keys_terminal = terminal_io.clone();
        let measure_terminal = terminal_io.clone();
        let measure_mail = mail_sender.clone();
        let spawn_terminal = terminal_io.clone();
        let spawn_mail = mail_sender.clone();
        Self {
            terminal_io,
            mail_sender,
            send_typed_fn: None,
            get_observation: None,
            hc_core_reachable: None,
            needs_heal: None,
            heal: Some(Arc::new(move |req: &HealRequest| {
                heal_with_defaults(req, &heal_terminal)
            })),
            wait_ready: Some(Arc::new(move |term: &str, engine: &str| {
                wait_ready_with_terminal(term, engine, &wait_terminal, Path::new(""))
            })),
            set_lifecycle: Some(Arc::new(move |term: &str, state: &str| {
                label_terminal.set_label(term, LIFECYCLE_LABEL, state).is_ok()
            })),
            set_label: Some(Arc::new(move |term: &str, kv: &str| {
                match kv.split_once('=') {
                    Some((k, v)) => label_terminal2.set_label(term, k, v).is_ok(),
                    None => false,
                }
            })),
            send_keys: Some(Arc::new(move |term: &str, key: &str| {
                keys_terminal.send_keys(term, key).is_ok()
            })),
            spawn_rotate_hard_fallback: Some(Arc::new(move |role: &str, root: &Path| {
                spawn_rotate_hard_fallback_default(
                    role,
                    root,
                    &spawn_terminal,
                    &spawn_mail,
                )
            })),
            flush_inbox: Some(Arc::new(|root: &Path, role: &str, term: &str| {
                let out = crate::rotate::lock::flush_inbox_queue(root, role, term, None);
                FlushInboxOutcome {
                    flushed: usize::try_from(out.flushed).unwrap_or(0),
                    corrupt: usize::try_from(out.corrupt).unwrap_or(0),
                    failed: usize::try_from(out.failed).unwrap_or(0),
                }
            })),
            measure_storage: Some(Arc::new(move |member, g| {
                measure_storage_default(
                    member,
                    g,
                    Path::new("/proc"),
                    &measure_terminal,
                    &measure_mail,
                )
            })),
            extract_native_id: Some(Arc::new(|member: &roster_mod::RosterMember, g| {
                extract_native_id_default(member, g)
            })),
            lookup_native_id: Some(Arc::new(|req: &LookupNativeIdRequest| {
                lookup_native_id_default(req)
            })),
            half_dead_match: Some(Arc::new(|engine: &str, screen: &str| {
                match_half_dead_screen_default(engine, screen)
            })),
            screen_status: Some(Arc::new(|engine: &str, screen: &str| {
                screen_status_default(engine, screen)
            })),
            seat_state_source,
            reap: Some(Arc::new(|root: &Path, now_ms: i64, env: &BTreeMap<String, String>, timeout_ms: i64| {
                reap_subcli_default(root, now_ms, env, timeout_ms)
            })),
            gc: Some(Arc::new(|root: &Path, days: i64, force: bool, now: i64, timeout: i64, env: &BTreeMap<String, String>| {
                gc_subcli_default(root, days, force, now, timeout, env)
            })),
            gc_interval_ms: None,
            read_pid_rss: None,
            update_member: None,
            upsert_seat_env: None,
            is_role_rotating: None,
        }
    }
}

/// JS `readPidRssMb(pid)` default: `/proc/<pid>/status` VmRSS (kB →
/// MiB, rounded). `proc_root` is injectable for tests.
pub fn read_pid_rss_mb(pid: i64, proc_root: &Path) -> Option<i64> {
    let text = std::fs::read_to_string(proc_root.join(pid.to_string()).join("status")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: i64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some((kb as f64 / 1024.0).round() as i64);
        }
    }
    None
}

/// JS `readProcEnvVar(pid, name, procRoot)`: `/proc/<pid>/environ`
/// lookup, `None` when unreadable or absent.
pub fn read_proc_env_var(pid: i64, name: &str, proc_root: &Path) -> Option<String> {
    let bytes = std::fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    let prefix = format!("{name}=");
    for entry in bytes.split(|b| *b == 0) {
        if let Some(value) = entry
            .strip_prefix(prefix.as_bytes())
            .map(|v| String::from_utf8_lossy(v).to_string())
        {
            return Some(value);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Status-file / activity probes (pure filesystem, read-only)
// ---------------------------------------------------------------------------

/// Extracts the value of a `waiting_until` / `eta` line, aligned with
/// the legacy JS regex
/// `^\s*(?:-\s*)?\*{0,2}(?:waiting_until|eta)\*{0,2}\s*[:：]\s*(.+?)\s*$`:
/// an optional `-` list dash, up to two `*` emphasis stars on either
/// side of the key (so `**waiting_until**: …`, `- **waiting_until**: …`
/// and `*waiting_until*: …` all match), then `:` or `：`. The key is
/// matched case-insensitively, as before.
fn extract_waiting_until_value(line: &str) -> Option<String> {
    let mut s = line.trim_start();
    if let Some(rest) = s.strip_prefix('-') {
        s = rest.trim_start();
    }
    for _ in 0..2 {
        if let Some(rest) = s.strip_prefix('*') {
            s = rest;
        }
    }
    let lower = s.to_lowercase();
    let key_len = if lower.starts_with("waiting_until") {
        "waiting_until".len()
    } else if lower.starts_with("eta") {
        "eta".len()
    } else {
        return None;
    };
    s = &s[key_len..];
    for _ in 0..2 {
        if let Some(rest) = s.strip_prefix('*') {
            s = rest;
        }
    }
    let rest = s
        .trim_start()
        .strip_prefix(':')
        .or_else(|| s.trim_start().strip_prefix('：'))?;
    Some(rest.trim().to_string())
}

/// JS `parseWaitingUntilMs(text, anchorMs)`.
pub fn parse_waiting_until_ms(text: &str, anchor_ms: i64) -> Option<i64> {
    let mut found: Option<String> = None;
    for line in text.lines() {
        if let Some(value) = extract_waiting_until_value(line) {
            found = Some(value);
            break;
        }
    }
    let raw_full = found?;
    let raw = raw_full
        .trim()
        .trim_start_matches(['`', '"', '\'', '~', ' ', '约'])
        .trim()
        .to_string();
    if raw.is_empty() {
        return None;
    }
    // Relative +N(s|m|h)
    if let Some(rest) = raw.strip_prefix('+') {
        let num_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        if num_end > 0
            && let Ok(n) = rest[..num_end].parse::<f64>()
        {
                let unit = rest[num_end..].trim_start().to_lowercase();
                let mult: i64 = if unit.starts_with('s') {
                    1_000
                } else if unit.starts_with('h') {
                    3_600_000
                } else if unit.starts_with('m') {
                    MIN_MS
                } else {
                    return None;
                };
                if n.is_finite() && n > 0.0 {
                    return Some(anchor_ms + (n * mult as f64) as i64);
                }
        }
        return None;
    }
    // Absolute datetime prefix (only the leading token matters).
    if let Some(ts) = parse_waiting_datetime_prefix(&raw) {
        return Some(ts);
    }
    // HH:MM today (local), rolls +24h when more than 1min in the past.
    let bytes = raw.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() && bytes[idx].is_ascii_digit() {
        idx += 1;
    }
    if (1..=2).contains(&idx) && bytes.get(idx) == Some(&b':') {
        let hour: i64 = raw[..idx].parse().ok()?;
        let mm = &raw[idx + 1..];
        if mm.len() >= 2 && mm[..2].bytes().all(|b| b.is_ascii_digit()) {
            let minute: i64 = mm[..2].parse().ok()?;
            if hour > 23 || minute > 59 {
                return None;
            }
            use chrono::TimeZone;
            let base = chrono::Local
                .timestamp_millis_opt(anchor_ms)
                .single()?;
            let naive = base.date_naive().and_hms_opt(hour as u32, minute as u32, 0)?;
            let mut t = match chrono::Local.from_local_datetime(&naive) {
                chrono::LocalResult::Single(dt) => dt.timestamp_millis(),
                chrono::LocalResult::Ambiguous(dt, _) => dt.timestamp_millis(),
                chrono::LocalResult::None => return None,
            };
            if t < anchor_ms - MIN_MS {
                t += 86_400_000;
            }
            return Some(t);
        }
    }
    // Date-only prefix.
    if raw.len() >= 10 && digits_at(raw.as_bytes(), 0, 4).is_some() {
        let date_part = &raw[..10];
        if let Ok(parsed) = chrono::NaiveDate::parse_from_str(date_part, "%Y-%m-%d") {
            use chrono::TimeZone;
            let naive = parsed.and_hms_opt(0, 0, 0)?;
            return match chrono::Local.from_local_datetime(&naive) {
                chrono::LocalResult::Single(dt) => Some(dt.timestamp_millis()),
                chrono::LocalResult::Ambiguous(dt, _) => Some(dt.timestamp_millis()),
                chrono::LocalResult::None => None,
            };
        }
    }
    None
}

fn parse_waiting_datetime_prefix(raw: &str) -> Option<i64> {
    // ^(\d{4})-(\d{2})-(\d{2})(?:[T\s]+(\d{1,2}):(\d{2})(?::(\d{2})(?:\.(\d+))?)?)?(?:\s*([Zz]|[+-]\d{2}:?\d{2}))?
    let bytes = raw.as_bytes();
    if bytes.len() < 10 || digits_at(bytes, 0, 4).is_none() || bytes.get(4) != Some(&b'-') {
        return None;
    }
    let year = digits_at(bytes, 0, 4)? as i32;
    let month = digits_at(bytes, 5, 2)? as u32;
    let day = digits_at(bytes, 8, 2)? as u32;
    let mut idx = 10usize;
    let (mut hour, mut minute, mut second, mut ms) = (0i64, 0i64, 0i64, 0i64);
    let mut has_time = false;
    if matches!(bytes.get(idx), Some(b'T') | Some(b' ') | Some(b't')) {
        idx += 1;
        while bytes.get(idx) == Some(&b' ') {
            idx += 1;
        }
        let hs = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() && idx - hs < 2 {
            idx += 1;
        }
        if idx == hs || bytes.get(idx) != Some(&b':') {
            return None;
        }
        hour = raw[hs..idx].parse().ok()?;
        idx += 1;
        if idx + 2 > bytes.len() || digits_at(bytes, idx, 2).is_none() {
            return None;
        }
        minute = digits_at(bytes, idx, 2)?;
        idx += 2;
        has_time = true;
        if bytes.get(idx) == Some(&b':') {
            idx += 1;
            if idx + 2 > bytes.len() || digits_at(bytes, idx, 2).is_none() {
                return None;
            }
            second = digits_at(bytes, idx, 2)?;
            idx += 2;
            if bytes.get(idx) == Some(&b'.') {
                idx += 1;
                let fs = idx;
                while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                    idx += 1;
                }
                let frac = &raw[fs..idx];
                let first3: String = frac.chars().take(3).collect();
                ms = format!("{first3:0<3}").parse().ok()?;
            }
        }
    }
    if !has_time {
        return None;
    }
    // Optional zone suffix (single space allowed before it in JS).
    let mut rest = &raw[idx..];
    if let Some(stripped) = rest.strip_prefix(' ') {
        rest = stripped;
    }
    let tz_offset: Option<i64> = if rest.starts_with('Z') || rest.starts_with('z') {
        Some(0)
    } else if rest.len() >= 3 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        let body = &rest[1..];
        let (oh, om) = if body.len() >= 5 && body.as_bytes().get(2) == Some(&b':') {
            (digits_at(body.as_bytes(), 0, 2)?, digits_at(body.as_bytes(), 3, 2)?)
        } else if body.len() >= 4 {
            (digits_at(body.as_bytes(), 0, 2)?, digits_at(body.as_bytes(), 2, 2)?)
        } else {
            (0, 0)
        };
        Some(sign * (oh * 60 + om))
    } else {
        None
    };
    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
    let naive = date.and_hms_milli_opt(
        hour as u32,
        minute as u32,
        second as u32,
        ms as u32,
    )?;
    match tz_offset {
        Some(offset) => Some(naive.and_utc().timestamp_millis() - offset * 60_000),
        None => {
            use chrono::TimeZone;
            match chrono::Local.from_local_datetime(&naive) {
                chrono::LocalResult::Single(dt) => Some(dt.timestamp_millis()),
                chrono::LocalResult::Ambiguous(dt, _) => Some(dt.timestamp_millis()),
                chrono::LocalResult::None => None,
            }
        }
    }
}

/// JS `readRoleStatusFile(projectRoot, role)` result.
#[derive(Debug, Clone, Default)]
pub struct RoleStatusFile {
    /// Whether the status file exists (and parsed).
    pub exists: bool,
    /// File mtime (epoch ms, truncated).
    pub mtime_ms: i64,
    /// Busy label detected.
    pub busy: bool,
    /// Waiting label detected.
    pub waiting: bool,
    /// Parsed `waiting_until` instant.
    pub waiting_until_ms: Option<i64>,
    /// First non-empty line.
    pub first_line: String,
    /// Resolved state text (first line or `state:` override).
    pub label: String,
}

/// JS `readRoleStatusFile(projectRoot, role)`.
pub fn read_role_status_file(root: &Path, role: &str) -> RoleStatusFile {
    let path = root
        .join("work")
        .join("status")
        .join(format!("{role}.md"));
    let Ok(meta) = std::fs::metadata(&path) else {
        return RoleStatusFile::default();
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return RoleStatusFile::default();
    };
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let lines: Vec<&str> = raw.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    let first_line = lines.first().copied().unwrap_or_default().to_string();
    let mut state_text = first_line.clone();
    let starts_symbol = state_text.starts_with('🟡')
        || state_text.starts_with('⏳')
        || state_text.starts_with('🟢');
    if !starts_symbol {
        // /^(?:-\s*)?\*{0,2}state\*{0,2}\s*[:：]\s*(.+)$/im — first hit.
        let mut found_state: Option<String> = None;
        for line in raw.lines() {
            let body = line.trim();
            let body = body.strip_prefix("- ").unwrap_or(body).trim_start();
            let body = body.trim_start_matches('*');
            let lower = body.to_lowercase();
            if let Some(rest) = lower.strip_prefix("state") {
                let rest2 = rest.trim_start_matches('*').trim_start();
                if let Some(value) = rest2
                    .strip_prefix(':')
                    .or_else(|| rest2.strip_prefix('：'))
                {
                    let vstart = body.len() - value.len();
                    found_state = Some(body[vstart..].trim().to_string());
                    break;
                }
            }
        }
        if let Some(found) = found_state {
            state_text = found;
        } else if let Some(sym) = lines
            .iter()
            .find(|l| !l.starts_with('#')
                && (l.starts_with('🟡') || l.starts_with('⏳') || l.starts_with('🟢')))
        {
            state_text = sym.to_string();
        }
    }
    let explicit_idle = state_text.starts_with('🟢')
        || regex_idle_word(&state_text);
    let waiting = !explicit_idle
        && (state_text.starts_with('⏳')
            || state_text.to_lowercase().starts_with("waiting"));
    let busy = !explicit_idle
        && !waiting
        && (state_text.starts_with('🟡') || regex_busy_word(&state_text));
    RoleStatusFile {
        exists: true,
        mtime_ms,
        busy,
        waiting,
        waiting_until_ms: parse_waiting_until_ms(&raw, mtime_ms),
        first_line,
        label: state_text,
    }
}

fn regex_idle_word(s: &str) -> bool {
    let lower = s.to_lowercase();
    for w in ["idle", "done", "standby", "paused", "completed"] {
        if lower.starts_with(w) {
            return true;
        }
    }
    for w in ["awaiting_human", "awaiting-human", "awaitinghuman"] {
        if lower.starts_with(w) {
            return true;
        }
    }
    false
}

fn regex_busy_word(s: &str) -> bool {
    let lower = s.to_lowercase();
    for w in ["busy", "working", "running"] {
        if lower.starts_with(w) {
            return true;
        }
    }
    for w in ["in_progress", "in-progress", "inprogress", "in progress", "verifying"] {
        if lower.starts_with(w) {
            return true;
        }
    }
    false
}

/// JS `latestMtimeMs(p, depthLeft = 2)`.
pub fn latest_mtime_ms(path: &Path, depth_left: i32) -> i64 {
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    if !meta.is_dir() {
        return mtime;
    }
    if depth_left <= 0 {
        return 0;
    }
    let mut max = 0i64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let m = latest_mtime_ms(&entry.path(), depth_left - 1);
            if m > max {
                max = m;
            }
        }
    }
    max
}

/// JS `resolveActiveStageDir(projectRoot)`.
pub fn resolve_active_stage_dir(root: &Path) -> Option<PathBuf> {
    let tasks_path = root.join("ledger").join("tasks.md");
    if tasks_path.exists()
        && let Ok(text) = std::fs::read_to_string(&tasks_path)
    {
        let head_lines: Vec<&str> = text.lines().take(20).collect();
        let head = head_lines.join("\n");
        let ptr_line = head
            .lines()
            .find(|l| l.contains("当前指针"))
            .unwrap_or(head_lines.last().copied().unwrap_or(""));
        if let Some(slug) = find_stage_slug(ptr_line) {
            let dir = root.join("work").join("stages").join(&slug);
            if dir.exists() {
                return Some(dir);
            }
        }
    }
    let stages_root = root.join("work").join("stages");
    if !stages_root.exists() {
        return None;
    }
    let Ok(entries) = std::fs::read_dir(&stages_root) else {
        return None;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| {
            n.len() > 4
                && n[..3].chars().all(|c| c.is_ascii_digit())
                && n.as_bytes().get(3) == Some(&b'-')
        })
        .collect();
    names.sort();
    names.reverse();
    names.first().map(|n| stages_root.join(n))
}

fn find_stage_slug(line: &str) -> Option<String> {
    // /work\/stages\/(\d{3}-[^\s)`/]+)/
    let idx = line.find("work/stages/")?;
    let rest = &line[idx + "work/stages/".len()..];
    let bytes = rest.as_bytes();
    if bytes.len() < 4
        || !bytes[..3].iter().all(|b| b.is_ascii_digit())
        || bytes.get(3) != Some(&b'-')
    {
        return None;
    }
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '`' || c == ')' || c == '/')
        .unwrap_or(rest.len());
    if end <= 4 {
        return None;
    }
    Some(rest[..end].to_string())
}

/// JS `supervisorStageFiles(role)` (protocol.mjs): unified
/// `execution-<name>.md` / `submission-<name>.md` naming.
pub fn supervisor_stage_files(role: &str) -> (String, String) {
    (
        format!("execution-{role}.md"),
        format!("submission-{role}.md"),
    )
}

/// JS `isEditedStageDoc(fp)`: exists and is not the bare template.
pub fn is_edited_stage_doc(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    // /^#\s*(?:T###|NNN)-<slug>/
    let first = trimmed.lines().next().unwrap_or_default();
    let after_hash = first.strip_prefix('#').unwrap_or(first).trim_start();
    !(after_hash.starts_with("T###-<slug>") || after_hash.starts_with("NNN-<slug>"))
}

/// JS `readRoleActivityMs(projectRoot, role, stageDirArg, position)`.
pub fn read_role_activity_ms(
    root: &Path,
    role: &str,
    stage_dir_arg: Option<&Path>,
    position: Option<&str>,
    roster: &roster_mod::Roster,
) -> i64 {
    let mut max = 0i64;
    let mut bump = |m: i64| {
        if m > max {
            max = m;
        }
    };
    let pos_owned: String = match position {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => roster
            .members
            .iter()
            .find(|m| m.role == role || m.name == role)
            .map(|m| {
                if !m.position.is_empty() {
                    m.position.clone()
                } else {
                    m.role.clone()
                }
            })
            .unwrap_or_else(|| role.to_string()),
    };
    let pos = pos_owned.as_str();
    let coord_dir = root.join("work").join("coordination");
    if coord_dir.exists()
        && let Ok(entries) = std::fs::read_dir(&coord_dir)
    {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let matches = if pos == "leader" {
                name.ends_with("-reply.md") || name.ends_with("-query.md")
            } else {
                name.ends_with("-request.md")
                    || name.ends_with("-response.md")
                    || name.ends_with("-notify.md")
            };
            if matches && entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                bump(latest_mtime_ms(&entry.path(), 0));
            }
        }
    }
    let stage_dir_owned;
    let stage_dir: Option<&Path> = match stage_dir_arg {
        Some(p) => Some(p),
        None => {
            stage_dir_owned = resolve_active_stage_dir(root);
            stage_dir_owned.as_deref()
        }
    };
    if pos == "supervisor" {
        if let Some(stage_dir) = stage_dir {
            let (exec_file, sub_file) = supervisor_stage_files(role);
            bump(latest_mtime_ms(&stage_dir.join(&exec_file), 0));
            bump(latest_mtime_ms(&stage_dir.join(&sub_file), 0));
            if role == "supervisor" {
                for legacy in ["execution.md", "submission.md"] {
                    let legacy_path = stage_dir.join(legacy);
                    if is_edited_stage_doc(&legacy_path) {
                        bump(latest_mtime_ms(&legacy_path, 0));
                    }
                }
            }
            bump(latest_mtime_ms(&stage_dir.join("evidence"), 2));
        }
    } else if pos == "verifier" {
        bump(latest_mtime_ms(&root.join("work").join("verification"), 1));
    } else if pos == "leader" {
        if let Some(stage_dir) = stage_dir {
            bump(latest_mtime_ms(&stage_dir.join("contract.md"), 0));
        }
        for f in [
            "tasks.md",
            "log.md",
            "issues.md",
            "decisions.md",
            "gotchas.md",
            "params.md",
        ] {
            bump(latest_mtime_ms(&root.join("ledger").join(f), 0));
        }
    }
    max
}

// ---------------------------------------------------------------------------
// Member status probe + idle-poke settlement + mailbox reconciliation
// ---------------------------------------------------------------------------

fn probe_member_status(
    member: &roster_mod::RosterMember,
    g: &TerminalObservation,
    st: &mut Value,
    deps: &WatchdogDeps,
    screen_ok: bool,
    screen_text: &str,
    now_ms: i64,
) -> LegacySeatStatus {
    if g.status_present {
        st_set(st, "screenHash", Value::Null);
        st_set(st, "screenChangedAt", Value::Null);
        return LegacySeatStatus {
            state: g.status_state.clone(),
            msg: g.status_msg.clone(),
            status_ms: g.status_ms,
        };
    }
    if !screen_ok {
        return LegacySeatStatus::default();
    }
    let clean = strip_ansi(screen_text);
    let clean_trimmed = clean.trim_end();
    let lines: Vec<&str> = clean_trimmed
        .split('\n')
        .map(|l| l.trim_end())
        .filter(|l| !l.is_empty())
        .collect();
    let tail_lines: Vec<&str> = lines[lines.len().saturating_sub(35)..].to_vec();
    let hash = js_slice(&sha1_hex(tail_lines[tail_lines.len().saturating_sub(15)..].join("\n").as_bytes()), 16);
    let prev_hash = st_str(st, "screenHash");
    st_set(st, "screenHash", Value::from(hash.clone()));
    let engine = member.engine.as_deref().unwrap_or_default();
    let resolved = match &deps.screen_status {
        Some(screen_fn) => screen_fn(engine, clean_trimmed),
        None => screen_status_default(engine, clean_trimmed),
    };
    match resolved {
        Some((state, msg)) if state == "blocked" => {
            st_set(st, "screenChangedAt", Value::Null);
            LegacySeatStatus {
                state: Some("blocked".to_string()),
                msg: js_slice(msg.trim(), 80),
                status_ms: None,
            }
        }
        Some((state, msg)) if state == "working" => {
            let changed_at_present = st_present(st, "screenChangedAt");
            if prev_hash.as_deref() != Some(hash.as_str()) || !changed_at_present {
                st_set(st, "screenChangedAt", Value::from(now_ms));
            }
            LegacySeatStatus {
                state: Some("working".to_string()),
                msg: js_slice(msg.trim(), 80),
                status_ms: st_number(st, "screenChangedAt").map(|v| v as i64),
            }
        }
        Some((state, msg)) if state == "idle" => {
            st_set(st, "screenChangedAt", Value::Null);
            LegacySeatStatus {
                state: Some("idle".to_string()),
                msg: js_slice(msg.trim(), 80),
                status_ms: None,
            }
        }
        Some((state, msg)) => LegacySeatStatus {
            state: Some(state),
            msg: js_slice(msg.trim(), 80),
            status_ms: None,
        },
        None => {
            st_set(st, "screenChangedAt", Value::Null);
            LegacySeatStatus::default()
        }
    }
}

fn describe_knock_letter(
    root: &Path,
    role: &str,
    letter_id: Option<&str>,
    read_mail_fn: Option<&ReadMailFnInner>,
) -> String {
    let Some(letter_id) = letter_id.filter(|s| !s.is_empty()) else {
        return "敲门信投递结果未知".to_string();
    };
    if letter_id == "transient_terminal_poke" {
        return "已终端瞬时敲门".to_string();
    }
    let rec = match read_mail_fn {
        Some(f) => f(root, role, letter_id),
        None => read_mail_file(root, role, letter_id),
    };
    let Some(rec) = rec else {
        return "敲门信投递结果未知".to_string();
    };
    match rec.get("state").and_then(Value::as_str) {
        Some("delivered") => "敲门信已投".to_string(),
        Some("dead") => format!(
            "敲门信死信（{}）",
            rec.get("deadReason")
                .map(js_to_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "?".to_string())
        ),
        _ => format!(
            "敲门信留局（hold:{}）",
            rec.get("holdReason")
                .map(js_to_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "queued".to_string())
        ),
    }
}

/// JS `settleIdlePokeReview(o, st, L2)`: activity refresh clears the
/// review; window expiry without refresh fires exactly one
/// `false_idle` alert (leader-origin seats notify human).
#[allow(clippy::too_many_arguments)]
fn settle_idle_poke_review(
    root: &Path,
    role: &str,
    position: &str,
    st: &mut Value,
    ledger: &mut WatchdogLedger,
    roster: &roster_mod::Roster,
    now_ms: i64,
    inquiry_window_min: i64,
    send: &SendTypedFnInner,
) {
    if !st_present(st, "idlePokeAt") {
        return;
    }
    let sf = read_role_status_file(root, role);
    let activity_ms = sf
        .mtime_ms
        .max(read_role_activity_ms(root, role, None, Some(position), roster));
    let poke_activity = st_number(st, "idlePokeActivityMs").unwrap_or(0.0) as i64;
    if activity_ms > poke_activity {
        st_set(st, "idlePokeAt", Value::Null);
        st_set(st, "idlePokeActivityMs", Value::Null);
        st_set(st, "idlePokeLetterId", Value::Null);
        st_set(st, "idlePokeAlerted", Value::Bool(false));
        st_set(st, "falseIdleMtimeMs", Value::Null);
        record_ledger_event(
            ledger,
            &format!("{role} 假闲置复审通过"),
            "敲门后心跳/交付已刷新（lastActivity 推进），视为在场",
            now_ms,
        );
        return;
    }
    let poke_at = st_number(st, "idlePokeAt").unwrap_or(0.0) as i64;
    if now_ms - poke_at >= inquiry_window_min * MIN_MS && !st_bool(st, "idlePokeAlerted") {
        st_set(st, "idlePokeAlerted", Value::Bool(true));
        st_set(st, "falseIdleMtimeMs", Value::from(poke_activity));
        let age_min = status_file_age_min(now_ms, sf.mtime_ms);
        let label40 = js_slice(
            if !sf.label.is_empty() {
                &sf.label
            } else {
                &sf.first_line
            },
            40,
        );
        let letter_id = st_str(st, "idlePokeLetterId");
        let knock = describe_knock_letter(root, role, letter_id.as_deref(), None);
        let window_min = ((now_ms - poke_at) as f64 / MIN_MS as f64).round() as i64;
        record_ledger_event(
            ledger,
            &format!("{role} 疑似假闲置（撞限流/异常退回空闲）"),
            &format!(
                "心跳「{label40}」已 {age_min}min 无活动；敲门复审 {window_min}min 无刷新——{knock}"
            ),
            now_ms,
        );
        let to = if position == "leader" { "human" } else { "leader" };
        let _ = send(
            to,
            &[
                "--type".to_string(),
                "watchdog_alert".to_string(),
                "--code".to_string(),
                "false_idle".to_string(),
                "--role".to_string(),
                role.to_string(),
                "--metric".to_string(),
                format!("{age_min}min"),
            ],
        );
    }
}

enum PokeRes { Sent, DryRun, EnterFail, Skip, Err(String) }

struct KnockScreenTransport<'a>(&'a dyn crate::traits::TerminalIo);
impl codinghub_mail::steps::screen::ScreenTransport for KnockScreenTransport<'_> {
    fn run_hc(&self, args: &[String], _ms: u64) -> codinghub_mail::hc::HcResult {
        let term = args.get(1).map(String::as_str).unwrap_or("");
        let (status, out, err) = match args.first().map(String::as_str) {
            Some("get") => match self.0.get_terminal(term) {
                Ok(Some(s)) => (0, serde_json::json!({"address": s.address.clone().unwrap_or_else(|| s.hc_term.clone()), "name": s.hc_term.clone(), "state": if s.live { "live" } else { "gone" }, "status": s.state.clone().map(|w| serde_json::json!({"state": w}))}).to_string(), String::new()),
                Ok(None) => (0, serde_json::json!({"error": "terminal_absent"}).to_string(), String::new()),
                Err(e) => (1, String::new(), e.to_string()),
            },
            Some("read") => match self.0.read_terminal(term) {
                Ok(text) => (0, serde_json::json!({"text": text, "complete": true}).to_string(), String::new()),
                Err(e) => (1, String::new(), e.to_string()),
            },
            _ => (1, String::new(), "unsupported".into()),
        };
        codinghub_mail::hc::HcResult { status, out, err: err.clone(), error: (status != 0).then_some(err) }
    }
    fn is_circuit_open(&self, _term: &str) -> bool { false }
    fn sleep_ms(&self, _ms: u64) {}
    fn now_ms(&self) -> i64 { codinghub_mail::hc::now_ms() }
    fn paste_no_enter(&self, _term: &str, _text: &str) -> codinghub_mail::pty_lock::PasteOutcome { codinghub_mail::pty_lock::PasteOutcome { ok: false, skipped: true, reason: Some("unsupported".into()), error: None, bytes: 0, cols: 0, rows: 0 } }
}

fn try_transient_knock(
    m: &roster_mod::RosterMember, role: &str, probe_screen_ok: bool, st: &mut Value, deps: &WatchdogDeps, no_send: bool,
) -> PokeRes {
    if no_send { return PokeRes::DryRun; }
    let Some(term) = m.hc_term.as_deref().filter(|s| !s.is_empty()) else { return PokeRes::Err("无终端可发送".into()); };
    let pair = codinghub_mail::steps::screen::read_screen_pair(&KnockScreenTransport(deps.terminal_io.as_ref()), term, m.engine.as_deref().unwrap_or_default());
    let send_enter = || deps.send_keys.as_ref().map_or_else(|| deps.terminal_io.send_keys(term, "enter").is_ok(), |f| f(term, "enter"));
    let norm_ws = |x: &str| x.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let pend = norm_ws(&st_str(st, "pokePendingLine").unwrap_or_default());
    if pair.error.is_none() && pair.rec.state == "draft" && !pend.is_empty() && norm_ws(&pair.rec.draft_text) == pend {
        return if send_enter() { st_set(st, "pokePendingLine", Value::Null); PokeRes::Sent } else { PokeRes::EnterFail };
    }
    if !probe_screen_ok || pair.error.is_some() || !matches!(pair.rec.state.as_str(), "ready" | "placeholder") { return PokeRes::Skip; }
    st_set(st, "pokePendingLine", Value::Null);
    let vars = BTreeMap::from([("seat".to_string(), role.to_string())]);
    let raw = codinghub_project::system_prompts::render_system_prompt(
        "watchdog_inquiry", &vars, &codinghub_project::system_prompts::RenderOptions::default(),
    ).unwrap_or_else(|_| format!("[看门狗] 请检查当前任务并刷新 work/status/{role}.md，已完工请正常收尾。"));
    let line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Err(e) = deps.terminal_io.write_terminal(term, &line) { return PokeRes::Err(format!("write_terminal 失败: {e}")); }
    if send_enter() { PokeRes::Sent } else { st_set(st, "pokePendingLine", Value::from(line)); PokeRes::EnterFail }
}

// ---------------------------------------------------------------------------
// Single-round tick (watchdog.mjs CLI main body)
// ---------------------------------------------------------------------------

/// Tick execution context (JS CLI globals root/roster/IS_S_MODE/NOW).
pub struct WatchdogTickContext {
    /// Project root.
    pub root: PathBuf,
    /// Parsed roster (mutated in memory by native-id backfill).
    pub roster: roster_mod::Roster,
    /// S-mode flag (explicit `mode: S` only).
    pub is_s_mode: bool,
    /// Tick clock (JS `NOW`).
    pub now_ms: i64,
    /// Environment map for env-driven switches.
    pub env: HashMap<String, String>,
    /// Proc root for storage/proc probes.
    pub proc_root: PathBuf,
    /// Rotate-settings file to read at tick start.
    pub rotate_settings_path: Option<PathBuf>,
    /// Rotate settings override (skips the file read when set).
    pub rotate_settings_override: Option<RotateSettings>,
    /// Health-probe log path override.
    pub health_probe_log_path: Option<PathBuf>,
    /// Health-probe port override.
    pub health_probe_port: Option<String>,
}

/// Tick outcome.
#[derive(Debug)]
pub struct WatchdogTickOutcome {
    /// Final ledger in memory.
    pub ledger: WatchdogLedger,
    /// Ledger path written (or attempted).
    pub ledger_path: PathBuf,
    /// Ledger state after the tick.
    pub state: String,
    /// Seats healed this round.
    pub healed: usize,
    /// Whether the hc-core-down short circuit fired.
    pub hc_core_down: bool,
    /// All-paused short circuit.
    pub paused_short_circuit: bool,
    /// All-members-paused exit.
    pub members_paused_short_circuit: bool,
    /// `saveLedger` failure text.
    pub save_error: Option<String>,
    /// Unread-mail scan result (retired in Stage 205; always `None`).
    pub unread: Option<()>,
    /// Daily subcli gc result.
    pub gc: Option<DailyGcOutcome>,
    /// Reaped subcli orphans.
    pub reaped: Vec<ReapedJob>,
}

#[derive(Clone)]
struct Obs {
    member: roster_mod::RosterMember,
    g: TerminalObservation,
    labels: BTreeMap<String, String>,
    rot_state: Option<String>,
}

fn member_pos_of(member: &roster_mod::RosterMember) -> String {
    if !member.position.is_empty() {
        member.position.clone()
    } else {
        member.role.clone()
    }
}

pub(crate) fn observation_from_snapshot(
    snap: Option<&crate::traits::TerminalSnapshot>,
) -> TerminalObservation {
    match snap {
        None => TerminalObservation {
            error: true,
            not_found: true,
            ..Default::default()
        },
        Some(snap) => {
            // The snapshot's own label map wins; env-carried labels
            // (`label.*` / `codinghub.*`) fill any gaps for backends
            // that still pack labels into the env snapshot.
            let mut labels = snap.labels.clone();
            for (k, v) in &snap.env {
                if let Some(stripped) = k.strip_prefix("label.") {
                    labels.entry(stripped.to_string()).or_insert_with(|| v.clone());
                } else if k == LIFECYCLE_LABEL || k.starts_with("codinghub.") {
                    labels.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            let fg_argv = if !snap.fg_argv.is_empty() {
                snap.fg_argv.clone()
            } else if let Some(raw) = snap.env.get("fgArgv") {
                raw.split_whitespace().map(str::to_string).collect()
            } else {
                snap.argv.clone()
            };
            TerminalObservation {
                error: false,
                not_found: false,
                state: if snap.live {
                    Some("live".to_string())
                } else {
                    snap.state.clone()
                },
                status_present: snap.state.is_some(),
                status_state: snap.state.clone(),
                status_msg: snap.env.get("statusMsg").cloned().unwrap_or_default(),
                status_app: snap
                    .status_app
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| snap.env.get("statusApp").cloned())
                    .or_else(|| snap.env.get("app").cloned()),
                status_ms: snap.env.get("statusMs").and_then(|s| s.parse::<i64>().ok()),
                labels,
                fg_pid: snap.fg_pid,
                pid: snap.pid,
                cwd: snap
                    .cwd
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .or_else(|| snap.env.get("PWD").cloned()),
                argv: snap.argv.clone(),
                fg_argv,
                address: snap.address.clone(),
                name: snap.name.clone(),
                screen: None,
            }
        }
    }
}

fn rotate_blocked_reason(root: &Path, role: &str, settings: &RotateSettings) -> String {
    if let Some(lock) = read_rotate_lock(root, role)
        && lock.get("blocked").and_then(Value::as_bool) == Some(true)
    {
        return "锁已标 blocked（新生阻塞确认）".to_string();
    }
    let phase = read_rotate_lock(root, role)
        .and_then(|l| l.get("phase").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "?".to_string());
    format!(
        "phase={phase} 死锁超 {}min 且持锁进程已死",
        settings.switch_deadlock_min
    )
}

#[allow(clippy::too_many_arguments)]
pub fn transition_to_rotating_blocked(
    member: &roster_mod::RosterMember,
    st: &mut Value,
    ledger: &mut WatchdogLedger,
    reason: &str,
    root: &Path,
    now_ms: i64,
    deps: &WatchdogDeps,
    send: &SendTypedFnInner,
) {
    let first = !st_bool(st, "rotateBlocked");
    // C1490 §IV.1: lock first, label second. The blocked flag in
    // the rotate lock is what the next tick keys on; setting the
    // lifecycle label first and then failing the lock write left
    // `rotating_blocked` labels the tick skipped forever. A label
    // failure now simply retries next tick (lock already blocked,
    // machine state still un-blocked so nothing is ledgered yet).
    if crate::rotate::lock::write_rotate_lock(
        root,
        &member.role,
        &Value::Object(Map::from_iter([(
            "blocked".to_string(),
            Value::Bool(true),
        )])),
    )
    .is_err()
    {
        return;
    }
    if let (Some(term), Some(setter)) = (member.hc_term.as_deref(), &deps.set_lifecycle)
        && !setter(term, "rotating_blocked")
    {
        // C1475 §3.2: the blocked marking did not land — the
        // ledger must not record a blocked transition that never
        // happened, and the machine state stays un-blocked so the
        // next tick retries the marking.
        return;
    }
    st_set(st, "rotateBlocked", Value::Bool(true));
    if first {
        record_ledger_event(
            ledger,
            &format!("{} 会话新生阻塞（rotating_blocked）", member.role),
            &format!("blocked｜{reason}"),
            now_ms,
        );
        let to = if member_pos_of(member) == "leader" {
            "human"
        } else {
            "leader"
        };
        let _ = send(
            to,
            &[
                "--type".to_string(),
                "watchdog_alert".to_string(),
                "--code".to_string(),
                "rotate_blocked".to_string(),
                "--role".to_string(),
                member.role.clone(),
                "--metric".to_string(),
                js_slice(reason, 48),
            ],
        );
    }
}

const DEFAULT_REVIVE_LAUNCH_TTL_MS: i64 = 120_000;
const REVIVE_LAUNCH_SPAWN_GRACE_MS: i64 = 10_000;

thread_local! {
    static COLD_BOOT_PASS: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

/// Scope a `watchdog_tick` invocation to a cold-boot pass (`Some(1)` or `Some(2)`).
pub fn with_cold_boot_pass<R>(pass: Option<u8>, f: impl FnOnce() -> R) -> R {
    COLD_BOOT_PASS.with(|c| {
        let prev = c.replace(pass);
        struct Reset(Option<u8>);
        impl Drop for Reset { fn drop(&mut self) { COLD_BOOT_PASS.with(|c| c.set(self.0)); } }
        let _guard = Reset(prev);
        f()
    })
}

fn is_bare_shell_obs(member: &roster_mod::RosterMember, g: &TerminalObservation, proc_root: &Path) -> bool {
    if g.error || g.state.as_deref() != Some("live") { return false; }
    if g.fg_pid.or(g.pid).is_some_and(|p| p > 0) {
        let obs = crate::revive::ReviveMemberObs { member: member.clone(), g: g.clone(), core_seat_state: None, resume_runtime: None };
        return crate::revive::bare_shell_proc_age_ms(&obs, proc_root).is_some();
    }
    crate::seat_env::is_idle_shell(&g.fg_argv.join(" "))
}

fn is_cold_boot_heal_candidate(member: &roster_mod::RosterMember, g: &TerminalObservation, proc_root: &Path) -> bool {
    if g.error && !g.not_found { return false; }
    g.not_found || g.state.as_deref() != Some("live") || is_bare_shell_obs(member, g, proc_root)
}

fn revive_launching_blocks_heal(st: &Value, member: &roster_mod::RosterMember, g: &TerminalObservation, proc_root: &Path, now_ms: i64) -> bool {
    let Some(obj) = st.get("reviveLaunching").and_then(Value::as_object) else { return false; };
    let started = obj.get("startedAtMs").and_then(Value::as_i64).unwrap_or(0);
    let expires = obj.get("expiresAtMs").and_then(Value::as_i64).unwrap_or(0);
    if now_ms >= expires { return false; }
    let elapsed = now_ms.saturating_sub(started);
    if elapsed >= REVIVE_LAUNCH_SPAWN_GRACE_MS && is_cold_boot_heal_candidate(member, g, proc_root) { return false; }
    true
}

#[allow(clippy::too_many_arguments)]
fn try_heal(
    obs_slot: &mut Obs,
    all_members: &[roster_mod::RosterMember],
    root: &Path,
    ledger: &mut WatchdogLedger,
    ledger_path: &Path,
    env: &HashMap<String, String>,
    now_ms: i64,
    deps: &WatchdogDeps,
    send: &SendTypedFnInner,
    used_corpses: &Arc<Mutex<HashSet<String>>>,
    roster: &roster_mod::Roster,
    proc_root: &Path,
    cas_conflict_roles_this_tick: &mut HashSet<String>,
) -> bool {
    let role = obs_slot.member.role.clone();
    let mut st = member_state_mut(&mut ledger.machine, &role).clone();
    if st_bool(&st, "healCircuitOpen") {
        st_set(&mut st, "healCircuitStablePid", Value::Null);
        *member_state_mut(&mut ledger.machine, &role) = st;
        return false;
    }
    let failures = st_number(&st, "healFailures").unwrap_or(0.0) as i64;
    if failures >= MAX_HEAL_FAILURES && st_str(&st, "st").as_deref() == Some("down") {
        return false;
    }
    // Honest accounting (erratum 24 §1.4): the retry counter only
    // moves once a heal attempt is actually being made. The default
    // deps always carry the real `revive::heal_member`; an explicit
    // `None` override means "do not attempt", so nothing is counted
    // and nothing is claimed in the ledger.
    let Some(heal) = &deps.heal else {
        return false;
    };
    let recent = prune_heal_attempts(&st, now_ms);
    if recent.len() >= MAX_HEAL_PER_WINDOW {
        st_set(&mut st, "healAttemptTs", Value::Array(recent.into_iter().map(Value::from).collect()));
        st_set(&mut st, "healCircuitOpen", Value::Bool(true));
        st_set(&mut st, "healCircuitStablePid", Value::Null);
        record_ledger_event(ledger, &format!("{role} 自动复活熔断（30分钟内已达3次）"), "", now_ms);
        let to = if member_pos_of(&obs_slot.member) == "leader" { "human" } else { "leader" };
        let _ = send(
            to,
            &[
                "--type".to_string(),
                "watchdog_alert".to_string(),
                "--code".to_string(),
                "down".to_string(),
                "--role".to_string(),
                role.clone(),
            ],
        );
        *member_state_mut(&mut ledger.machine, &role) = st;
        return false;
    }
    let heal_count = (st_number(&st, "healCount").unwrap_or(0.0) as i64) + 1;
    st_set(&mut st, "healCount", Value::from(heal_count));
    *member_state_mut(&mut ledger.machine, &role) = st.clone();
    let _ = save_ledger(ledger, ledger_path, Some(env));
    let log_sink: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let core_seat_state = if watchdog_core_state_mode(Some(env)) == "core" {
        deps.seat_state_source
            .get_seat_state(root, &role)
            .ok()
            .flatten()
    } else {
        None
    };
    let request = HealRequest {
        root: root.to_path_buf(),
        member: obs_slot.member.clone(),
        observation: obs_slot.g.clone(),
        members: all_members.to_vec(),
        allow_rotating_retry: false,
        used_corpses: Some(used_corpses.clone()),
        full_access: roster.full_access,
        seat_envs: Some(roster.seat_envs.clone()),
        env: Some(env.clone()),
        proc_root: proc_root.to_path_buf(),
        log_sink: Some(Arc::clone(&log_sink)),
        core_seat_state,
    };
    let res = call_heal_isolated(heal, &request);
    // Heal log lines land in the ledger (JS `onLog: ev(L, ...)`).
    for (event, detail) in log_sink.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        record_ledger_event(ledger, &event, &detail, now_ms);
    }
    if res.ok {
        record_heal_attempt(&mut st, now_ms);
        if let Some(term) = &res.term {
            obs_slot.member.hc_term = Some(term.clone());
        }
        st_set(&mut st, "st", Value::from("normal"));
        st_set(&mut st, "inquiryAt", Value::Null);
        st_set(&mut st, "falseIdleMtimeMs", Value::Null);
        st_set(&mut st, "healFailures", Value::from(0));
        st_set(&mut st, "rosterCasConflicts", Value::from(0));
        st_set(&mut st, "rosterCasAlerted", Value::Bool(false));
        st_set(&mut st, "screenHash", Value::Null);
        st_set(&mut st, "screenChangedAt", Value::Null);
        st_set(&mut st, "rssWarned", Value::Bool(false));
        let launch_ttl_ms = env
            .get("CODINGHUB_REVIVE_LAUNCH_TTL_MS")
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(DEFAULT_REVIVE_LAUNCH_TTL_MS);
        st_set(&mut st, "reviveLaunching", serde_json::json!({ "startedAtMs": now_ms, "expiresAtMs": now_ms + launch_ttl_ms }));
        if env.get("WATCHDOG_NO_SEND").map(|v| v.trim()) != Some("1")
            && let Some(wait_fn) = &deps.wait_ready
        {
            let term = res
                .term
                .clone()
                .unwrap_or_else(|| obs_slot.member.hc_term.clone().unwrap_or_default());
            let engine = obs_slot.member.engine.clone().unwrap_or_default();
            let ready = wait_fn(&term, &engine);
            if !ready.ready {
                let max_ms = env
                    .get("REVIVE_READY_MAX_MS")
                    .and_then(|s| crate::traits::js_parse_number_string(s))
                    .unwrap_or(15_000.0) as i64;
                let status = ready.status.clone().unwrap_or_else(|| "?".to_string());
                let detail = if ready.timed_out {
                    format!("waitForEngineReady 超时（上限 {max_ms}ms）｜status={status}——仍投递唤醒消息")
                } else {
                    format!("引擎未就绪（status={status}）——仍投递唤醒消息")
                };
                record_ledger_event(ledger, &format!("{role} 复活后就绪等待失败"), &detail, now_ms);
            }
        }
        let _ = send(
            &role,
            &[
                "--type".to_string(),
                "watchdog_revived".to_string(),
                "--role".to_string(),
                role.clone(),
            ],
        );
        if member_pos_of(&obs_slot.member) != "leader" {
            let _ = send(
                "leader",
                &[
                    "--type".to_string(),
                    "watchdog_alert".to_string(),
                    "--code".to_string(),
                    "revived".to_string(),
                    "--role".to_string(),
                    role.clone(),
                ],
            );
        }
        *member_state_mut(&mut ledger.machine, &role) = st;
        return true;
    }
    if res.reason.as_deref() != Some("roster_cas_conflict") {
        st_set(&mut st, "rosterCasConflicts", Value::from(0));
        st_set(&mut st, "rosterCasAlerted", Value::Bool(false));
    }
    match res.reason.as_deref() {
        Some("already_live") => {
            st_set(&mut st, "st", Value::from("normal"));
            st_set(&mut st, "healFailures", Value::from(0));
            *member_state_mut(&mut ledger.machine, &role) = st;
            false
        }
        Some("paused") | Some("locked") | Some("rotating") => {
            *member_state_mut(&mut ledger.machine, &role) = st;
            false
        }
        Some("roster_cas_conflict") => {
            cas_conflict_roles_this_tick.insert(role.clone());
            let conflicts = (st_number(&st, "rosterCasConflicts").unwrap_or(0.0) as i64) + 1;
            st_set(&mut st, "rosterCasConflicts", Value::from(conflicts));
            record_ledger_event(ledger, &format!("{role} roster 并发改写让路"), &format!("名册冲突 {conflicts} 次"), now_ms);
            if conflicts >= 3 && !st_bool(&st, "rosterCasAlerted") {
                let to = if member_pos_of(&obs_slot.member) == "leader" { "human" } else { "leader" };
                if send(
                    to,
                    &[
                        "--type".to_string(),
                        "watchdog_alert".to_string(),
                        "--code".to_string(),
                        "seat_error".to_string(),
                        "--role".to_string(),
                        role.clone(),
                        "--metric".to_string(),
                        "roster_cas_conflict>=3".to_string(),
                    ],
                )
                .is_some()
                {
                    st_set(&mut st, "rosterCasAlerted", Value::Bool(true));
                }
            }
            *member_state_mut(&mut ledger.machine, &role) = st;
            false
        }
        Some("uncertain_pane") => {
            if st_str(&st, "st").as_deref() != Some("down") {
                st_set(&mut st, "st", Value::from("down"));
                let to = if member_pos_of(&obs_slot.member) == "leader" { "human" } else { "leader" };
                let _ = send(
                    to,
                    &["--type".into(), "watchdog_alert".into(), "--code".into(), "down".into(), "--role".into(), role.clone()],
                );
            }
            *member_state_mut(&mut ledger.machine, &role) = st;
            false
        }
        Some("broken") => {
            if st_str(&st, "st").as_deref() != Some("broken") {
                st_set(&mut st, "st", Value::from("broken"));
                record_ledger_event(
                    ledger,
                    &format!("{role} 映射断裂"),
                    res.detail.as_deref().unwrap_or_default(),
                    now_ms,
                );
                let to = if member_pos_of(&obs_slot.member) == "leader" {
                    "human"
                } else {
                    "leader"
                };
                let _ = send(
                    to,
                    &[
                        "--type".to_string(),
                        "watchdog_alert".to_string(),
                        "--code".to_string(),
                        "broken".to_string(),
                        "--role".to_string(),
                        role.clone(),
                    ],
                );
            }
            *member_state_mut(&mut ledger.machine, &role) = st;
            false
        }
        Some("survivor") => {
            if st_str(&st, "st").as_deref() != Some("survivor") {
                st_set(&mut st, "st", Value::from("survivor"));
                record_ledger_event(
                    ledger,
                    &format!("{role} 终端死但原生进程幸存"),
                    res.detail.as_deref().unwrap_or_default(),
                    now_ms,
                );
                let to = if member_pos_of(&obs_slot.member) == "leader" {
                    "human"
                } else {
                    "leader"
                };
                let _ = send(
                    to,
                    &[
                        "--type".to_string(),
                        "watchdog_alert".to_string(),
                        "--code".to_string(),
                        "survivor".to_string(),
                        "--role".to_string(),
                        role.clone(),
                    ],
                );
            }
            *member_state_mut(&mut ledger.machine, &role) = st;
            false
        }
        _ => {
            st_set(&mut st, "reviveLaunching", Value::Null);
            record_heal_attempt(&mut st, now_ms);
            let new_failures = (st_number(&st, "healFailures").unwrap_or(0.0) as i64) + 1;
            st_set(&mut st, "healFailures", Value::from(new_failures));
            if st_str(&st, "st").as_deref() != Some("down") {
                st_set(&mut st, "st", Value::from("down"));
                let to = if member_pos_of(&obs_slot.member) == "leader" {
                    "human"
                } else {
                    "leader"
                };
                let _ = send(
                    to,
                    &[
                        "--type".to_string(),
                        "watchdog_alert".to_string(),
                        "--code".to_string(),
                        "down".to_string(),
                        "--role".to_string(),
                        role.clone(),
                    ],
                );
            }
            *member_state_mut(&mut ledger.machine, &role) = st;
            false
        }
    }
}

/// One watchdog tick for `ctx.root` (JS CLI main body).
#[allow(clippy::needless_range_loop, clippy::type_complexity)]
pub fn watchdog_tick(ctx: &mut WatchdogTickContext, deps: &WatchdogDeps) -> WatchdogTickOutcome {
    // C1464 §6 backstop: even an unisolated segment panic still ends
    // with a ledger save (per-seat/per-segment isolation above keeps
    // this path cold in practice).
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        watchdog_tick_inner(ctx, deps)
    })) {
        Ok(outcome) => outcome,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "watchdog tick panicked".to_string());
            let ledger_path = ledger_path_for(&ctx.root, ctx.is_s_mode);
            let mut ledger = load_ledger(&ledger_path);
            record_ledger_event(
                &mut ledger,
                "watchdog tick 异常隔离",
                &js_slice(&detail, 200),
                ctx.now_ms,
            );
            let save_error = save_ledger(&ledger, &ledger_path, Some(&ctx.env))
                .err()
                .map(|e| e.message);
            WatchdogTickOutcome {
                state: ledger.state.clone(),
                ledger_path,
                ledger,
                healed: 0,
                hc_core_down: false,
                paused_short_circuit: false,
                members_paused_short_circuit: false,
                save_error,
                unread: None,
                gc: None,
                reaped: Vec::new(),
            }
        }
    }
}

#[allow(clippy::needless_range_loop)]
fn watchdog_tick_inner(ctx: &mut WatchdogTickContext, deps: &WatchdogDeps) -> WatchdogTickOutcome {
    let root = ctx.root.clone();
    let now_ms = ctx.now_ms;
    let env: HashMap<String, String> = ctx.env.clone();
    let proc_root = ctx.proc_root.clone();
    let is_s_mode = ctx.is_s_mode;
    let ledger_path = ledger_path_for(&root, is_s_mode);
    let mut ledger = load_ledger(&ledger_path);
    let params_snapshot = ledger.params;
    {
        let machine = &mut ledger.machine;
        if !machine.is_object() {
            *machine = Value::Object(Map::new());
        }
        let obj = machine.as_object_mut().expect("object ensured");
        let members = obj
            .entry("members".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !members.is_object() {
            *members = Value::Object(Map::new());
        }
    }
    let probe_port = ctx
        .health_probe_port
        .clone()
        .unwrap_or_else(|| health_probe_port(&env));
    let probe_log = ctx
        .health_probe_log_path
        .clone()
        .unwrap_or_else(|| health_probe_log_path(&env));
    read_health_probe_events(&mut ledger, &probe_log, &probe_port, now_ms);

    let finish = |ledger: WatchdogLedger,
                  save_error: Option<String>,
                  healed: usize,
                  hc_down: bool,
                  paused: bool,
                  members_paused: bool,
                  unread: Option<()>,
                  gc: Option<DailyGcOutcome>,
                  reaped: Vec<ReapedJob>| WatchdogTickOutcome {
        state: ledger.state.clone(),
        ledger_path: ledger_path.clone(),
        ledger,
        healed,
        hc_core_down: hc_down,
        paused_short_circuit: paused,
        members_paused_short_circuit: members_paused,
        save_error,
        unread,
        gc,
        reaped,
    };

    let term_snapshots: Vec<crate::traits::TerminalSnapshot> =
        deps.terminal_io.list_terminals(&root).unwrap_or_default();
    let get_obs = |member: &roster_mod::RosterMember| -> TerminalObservation {
        if let Some(provider) = &deps.get_observation
            && let Ok(obs) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                provider(member)
            }))
        {
            return obs;
        }
        let hc_term = member.hc_term.as_deref().unwrap_or_default();
        // C1480 §1: the terminal list is machine-wide, so a seat is
        // matched ONLY by its exact roster `hc_term` (terminal id,
        // address, or name). Matching on `role` alone would credit a
        // dead project-local seat with another project's live
        // same-role terminal and misjudge its liveness.
        let snap = term_snapshots.iter().find(|t| {
            !hc_term.is_empty()
                && (t.hc_term == hc_term
                    || t.address.as_deref() == Some(hc_term)
                    || t.name.as_deref() == Some(hc_term))
        });
        // List snapshot too thin to judge liveness (no state, no argv)
        // or missing entirely: re-check this one terminal directly
        // instead of condemning it as dead (contract erratum 24 §2.3).
        let thin = match snap {
            None => true,
            Some(s) => {
                s.state.is_none() || (s.argv.is_empty() && s.fg_argv.is_empty())
            }
        };
        if thin
            && let Ok(Some(fresh)) = deps.terminal_io.get_terminal(hc_term)
        {
            return observation_from_snapshot(Some(&fresh));
        }
        observation_from_snapshot(snap)
    };
    // Post-heal re-probe (JS: after `o.hcTerm = res.term` the state
    // machine re-reads `hcGet` fresh): force a direct single-terminal
    // fetch for seats revived this tick instead of trusting the
    // tick-start list snapshot that just pronounced them dead.
    let get_obs_fresh = |member: &roster_mod::RosterMember| -> TerminalObservation {
        if let Some(provider) = &deps.get_observation
            && let Ok(obs) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                provider(member)
            }))
        {
            return obs;
        }
        let hc_term = member.hc_term.as_deref().unwrap_or_default();
        if !hc_term.is_empty()
            && let Ok(Some(fresh)) = deps.terminal_io.get_terminal(hc_term)
        {
            return observation_from_snapshot(Some(&fresh));
        }
        get_obs(member)
    };
    let hc_reachable = || match &deps.hc_core_reachable {
        Some(f) => f(),
        // Real probe through the mandatory terminal gateway.
        None => deps.terminal_io.list_terminals(&root).is_ok(),
    };
    let needs_heal_of = |member: &roster_mod::RosterMember, g: &TerminalObservation| -> bool {
        // C1464 §6: a panicking predicate degrades to "no heal" for
        // this seat only, never aborting the tick.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &deps.needs_heal {
            Some(f) => f(member, g, &root),
            None => default_needs_heal_with(member, g, &root, &proc_root),
        }))
        .unwrap_or_default()
    };

    let send_fn: SendTypedArc =
        match &deps.send_typed_fn {
            Some(f) => f.clone(),
            None => {
                let sender = deps.mail_sender.clone();
                let root_clone = root.clone();
                let roster_snap = Arc::new(ctx.roster.clone());
                let no_send = env.get("WATCHDOG_NO_SEND").is_some_and(|v| !v.is_empty());
                Arc::new(move |to: &str, args: &[String]| {
                    send_typed_with_context(
                        to,
                        args,
                        &SendTypedContext {
                            root: root_clone.clone(),
                            is_s_mode,
                            roster: Some(&roster_snap),
                            mail_sender: &*sender,
                            no_send,
                        },
                    )
                })
            }
        };
    let send_ref: &SendTypedFnInner = &*send_fn;

    let all_roster_members: Vec<roster_mod::RosterMember> = ctx
        .roster
        .members
        .iter()
        .filter(|m| {
            crate::plugin_watchdog_hook::is_local_seat_in_roster(&root, Some(m))
                && m.hc_term.as_deref().is_some_and(|t| !t.is_empty() && t != "—")
        })
        .cloned()
        .collect();
    let members: Vec<roster_mod::RosterMember> = all_roster_members
        .iter()
        .filter(|m| !roster_mod::is_member_paused(Some(&root), m))
        .cloned()
        .collect();
    if members.is_empty() && !all_roster_members.is_empty() {
        let save_error = save_ledger(&ledger, &ledger_path, Some(&env)).err().map(|e| e.message);
        return finish(ledger, save_error, 0, false, false, true, None, None, Vec::new());
    }

    let mut obs: Vec<Obs> = members
        .iter()
        .map(|m| {
            let g = get_obs(m);
            Obs {
                member: m.clone(),
                labels: if g.error { BTreeMap::new() } else { g.labels.clone() },
                g,
                rot_state: None,
            }
        })
        .collect();
    let all_hc_err = !obs.is_empty() && obs.iter().all(|o| o.g.error);
    let all_not_found_only = all_hc_err && obs.iter().all(|o| o.g.not_found);
    let hc_core_down = all_hc_err && !all_not_found_only && !hc_reachable();
    let force_heal = env.get("WATCHDOG_FORCE_HEAL_ON_ALL_ERR").map(|v| v.trim()) == Some("1");
    if hc_core_down && !force_heal {
        if let Some(obj) = ledger.machine.as_object_mut() {
            obj.insert("hcCoreDown".to_string(), Value::Bool(true));
        }
        record_ledger_event(
            &mut ledger,
            "hc core 不可达",
            "本次 tick 全员 hc 通信失败，短路跳过自愈与暂停判定；若持续失败查 herdr-core 安装",
            now_ms,
        );
        let save_error = save_ledger(&ledger, &ledger_path, Some(&env)).err().map(|e| e.message);
        return finish(ledger, save_error, 0, true, false, false, None, None, Vec::new());
    }
    let mut hc_core_recovered_this_tick = false;
    if !hc_core_down
        && (ledger.machine.get("hcCoreDown").and_then(Value::as_bool) == Some(true)
            || ledger.events.first().is_some_and(|e| e.contains("hc core 不可达")))
    {
        hc_core_recovered_this_tick = true;
        if let Some(obj) = ledger.machine.as_object_mut() {
            obj.insert("hcCoreDown".to_string(), Value::Bool(false));
            obj.insert("hcRecoveryPass2DueAtMs".to_string(), Value::from(now_ms + 60_000));
        }
        record_ledger_event(&mut ledger, "hc core 恢复", "herdr-core 通信恢复正常，告警自动解除", now_ms);
    }

    let rotate_settings: RotateSettings = match &ctx.rotate_settings_override {
        Some(s) => s.clone(),
        None => match &ctx.rotate_settings_path {
            Some(p) => crate::rotate_config::read_rotate_settings(p),
            // JS `readRotateSettings()` global-config path (never a
            // hardcoded default when no explicit path is wired).
            None => crate::rotate_config::read_rotate_settings(
                &crate::rotate_config::get_rotate_settings_path_with_env(Some(&env)),
            ),
        },
    };

    for o in obs.iter_mut() {
        o.labels = if o.g.error { BTreeMap::new() } else { o.g.labels.clone() };
        // C1464 §6: per-seat isolation for the rotating probe too.
        o.rot_state = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match &deps.is_role_rotating {
                Some(f) => f(&root, &o.member.role, &o.labels),
                None => is_role_rotating(
                    &root,
                    &o.member.role,
                    &o.labels,
                    &rotate_settings,
                    now_ms,
                    &proc_root,
                )
                .map(str::to_string),
            }
        }))
        .unwrap_or_default();
    }

    let obs_snapshot_members: Vec<roster_mod::RosterMember> =
        obs.iter().map(|o| o.member.clone()).collect();
    // JS module-level USED_CORPSES, scoped to this tick: every heal
    // attempt below (rotating-retry takeover + crash self-heal)
    // shares this one consumed-shell registry.
    let used_corpses: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    for idx in 0..obs.len() {
        let label = obs[idx].labels.get(LIFECYCLE_LABEL).cloned().unwrap_or_default();
        if label != "rotating" && label != "rotating_blocked" {
            continue;
        }
        let role = obs[idx].member.role.clone();
        let mut st = member_state_mut(&mut ledger.machine, &role).clone();
        if label == "rotating_blocked" {
            st_set(&mut st, "rotateBlocked", Value::Bool(true));
            *member_state_mut(&mut ledger.machine, &role) = st;
            continue;
        }
        if obs[idx].rot_state.as_deref() == Some("rotating_blocked") {
            if crate::rotate::blue_green_ops::try_reconcile_dead_worker_from_watchdog(&root, &role, Path::new(&proc_root), &ctx.env, deps.terminal_io.clone(), deps.mail_sender.clone()) { *member_state_mut(&mut ledger.machine, &role) = st; continue; }
            let reason = rotate_blocked_reason(&root, &role, &rotate_settings);
            transition_to_rotating_blocked(
                &obs[idx].member.clone(),
                &mut st,
                &mut ledger,
                &reason,
                &root,
                now_ms,
                deps,
                send_ref,
            );
            *member_state_mut(&mut ledger.machine, &role) = st;
            continue;
        }
        let lock = read_rotate_lock(&root, &role);
        if lock.as_ref().and_then(|l| l.get("phase")).and_then(Value::as_str) == Some("preparing") {
            let g = obs[idx].g.clone();
            let mut seat_error_sustained = false;
            if g.state.as_deref() == Some("live") {
                let err_res = evaluate_error_state_alert(
                    &role,
                    g.status_state.as_deref(),
                    &sanitize_metric(Some(&g.status_msg)),
                    &mut st,
                    now_ms,
                    &ErrorStateOpts::default(),
                );
                match err_res.action {
                    "alert" => {
                        let summary = err_res.summary.clone().unwrap_or_default();
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 席位报错（error 异常态）"),
                            &summary,
                            now_ms,
                        );
                        let to = if member_pos_of(&obs[idx].member) == "leader" { "human" } else { "leader" };
                        let _ = send_ref(
                            to,
                            &[
                                "--type".to_string(),
                                "watchdog_alert".to_string(),
                                "--code".to_string(),
                                "seat_error".to_string(),
                                "--role".to_string(),
                                role.clone(),
                                "--metric".to_string(),
                                format!("error:{summary}"),
                            ],
                        );
                    }
                    "cleared" => {
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 席位报错告警解除"),
                            &format!("当前状态={}", err_res.state.clone().unwrap_or_default()),
                            now_ms,
                        );
                    }
                    _ => {}
                }
                seat_error_sustained = st_bool(&st, "seatErrorActive")
                    && st_present(&st, "seatErrorSince")
                    && now_ms - (st_number(&st, "seatErrorSince").unwrap_or(0.0) as i64) >= 30_000;
            }
            let decision = evaluate_preparing_takeover(
                lock.as_ref(),
                seat_error_sustained,
                now_ms,
                &PreparingSettings::from_rotate_settings(&rotate_settings),
            );
            match decision {
                "hard_fallback" | "force_hard_fallback" if member_pos_of(&obs[idx].member) == "leader" => {
                    // C1680 #6: human 要求绝不用脚本强制 leader 重生；只记录并提醒，不调 spawn_rotate_hard_fallback。
                    let lock_started = lock.as_ref().and_then(|l| l.get("phaseStartedAt").or_else(|| l.get("startedAt")))
                        .and_then(js_to_number).unwrap_or(0.0) as i64;
                    if st_number(&st, "leaderPreparingAlertedStartedAt").map(|v| v as i64) != Some(lock_started) {
                        st_set(&mut st, "leaderPreparingAlertedStartedAt", Value::from(lock_started));
                        record_ledger_event(&mut ledger, &format!("{role} 新生准备期超时/报错（leader 免自动硬切）"),
                            "human 规矩禁止脚本强制 leader 重生，已发提醒请 leader/human 自行处置", now_ms);
                        let _ = send_ref("human", &["--type".into(), "watchdog_alert".into(), "--code".into(), "blocked".into(),
                            "--role".into(), role.clone(), "--metric".into(), format!("leader_{decision}_manual_only")]);
                        let _ = send_ref(&role, &["--type".into(), "watchdog_alert".into(), "--code".into(), "rotate_require".into(),
                            "--role".into(), role.clone(), "--metric".into(), "preparing_timeout_manual_only".into()]);
                    }
                }
                "hard_fallback" => {
                    let since = st_number(&st, "seatErrorSince").map(|v| v as i64).unwrap_or(now_ms);
                    let dur_min = (((now_ms - since) as f64 / MIN_MS as f64).round() as i64).max(1);
                    // Honest ledger: attempt the launch first; only a
                    // real spawn earns the "已拉起" wording.
                    let spawned = match &deps.spawn_rotate_hard_fallback {
                        Some(spawn_fn) => spawn_fn(&role, &root),
                        None => spawn_rotate_hard_fallback_default(
                            &role,
                            &root,
                            &deps.terminal_io,
                            &deps.mail_sender,
                        ),
                    };
                    if spawned.is_some() {
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 新生准备期席位持续报错"),
                            &format!("旧会话 error 态已持续 {dur_min}min（≥30s）→ 跳过写作等待，立即宿主拉起 rotate --exec --hard-fallback 硬切"),
                            now_ms,
                        );
                    } else {
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 新生准备期席位持续报错"),
                            &format!("旧会话 error 态已持续 {dur_min}min（≥30s）→ rotate --exec --hard-fallback 硬切拉起失败：未启动"),
                            now_ms,
                        );
                    }
                }
                "force_hard_fallback" => {
                    let spawned = match &deps.spawn_rotate_hard_fallback {
                        Some(spawn_fn) => spawn_fn(&role, &root),
                        None => spawn_rotate_hard_fallback_default(
                            &role,
                            &root,
                            &deps.terminal_io,
                            &deps.mail_sender,
                        ),
                    };
                    if spawned.is_some() {
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 新生写作超时（force）"),
                            &format!("preparing 超 {}min → 宿主拉起 rotate --exec --hard-fallback 硬切（不进 rotating_blocked）", rotate_settings.prepare_timeout_min),
                            now_ms,
                        );
                    } else {
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 新生写作超时（force）"),
                            &format!("preparing 超 {}min → rotate --exec --hard-fallback 硬切拉起失败：未启动（不进 rotating_blocked）", rotate_settings.prepare_timeout_min),
                            now_ms,
                        );
                    }
                }
                "retry" => {
                    let retry_count = lock
                        .as_ref()
                        .and_then(|l| l.get("retryCount"))
                        .and_then(js_to_number)
                        .unwrap_or(0.0) as i64;
                    // C1490 §IV.2: book first, launch second — the
                    // incremented retry count and reset phase clock
                    // are persisted BEFORE any heal runs, so a
                    // crash mid-heal cannot lose (or double-spend)
                    // the retry. Only a landed write may launch.
                    let mut retry_recorded = false;
                    if let Some(heal) = &deps.heal {
                        match crate::rotate::lock::write_rotate_lock(
                            &root,
                            &role,
                            &Value::Object(Map::from_iter([
                                ("retryCount".to_string(), Value::from(retry_count + 1)),
                                ("phaseStartedAt".to_string(), Value::from(now_ms)),
                            ])),
                        ) {
                            Ok(_) => {
                                retry_recorded = true;
                                let retry_sink: Arc<Mutex<Vec<(String, String)>>> =
                                    Arc::new(Mutex::new(Vec::new()));
                                let _ = call_heal_isolated(
                                    heal,
                                    &HealRequest {
                                        root: root.clone(),
                                        member: obs[idx].member.clone(),
                                        observation: obs[idx].g.clone(),
                                        members: obs_snapshot_members.clone(),
                                        allow_rotating_retry: true,
                                        used_corpses: Some(used_corpses.clone()),
                                        full_access: ctx.roster.full_access,
                                        seat_envs: Some(ctx.roster.seat_envs.clone()),
                                        env: Some(env.clone()),
                                        proc_root: proc_root.clone(),
                                        log_sink: Some(Arc::clone(&retry_sink)),
                                        core_seat_state: if watchdog_core_state_mode(Some(&env))
                                            == "core"
                                        {
                                            deps.seat_state_source
                                                .get_seat_state(&root, &role)
                                                .ok()
                                                .flatten()
                                        } else {
                                            None
                                        },
                                    },
                                );
                                for (event, detail) in
                                    retry_sink.lock().unwrap_or_else(|e| e.into_inner()).drain(..)
                                {
                                    record_ledger_event(&mut ledger, &event, &detail, now_ms);
                                }
                                record_ledger_event(
                                    &mut ledger,
                                    &format!("{role} 新生写作超时→同壳重试"),
                                    &format!("第 {}/{} 次（保持 rotating，重计 {}min）", retry_count + 1, rotate_settings.max_prepare_retries, rotate_settings.prepare_timeout_min),
                                    now_ms,
                                );
                            }
                            Err(_) => {
                                record_ledger_event(
                                    &mut ledger,
                                    &format!("{role} 新生写作超时→同壳重试计数写入失败"),
                                    "retryCount 未落盘，未记重试次数，未拉起复活",
                                    now_ms,
                                );
                            }
                        }
                    } else {
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 新生写作超时→同壳重试未执行"),
                            "无可用复活实现，未记重试计数",
                            now_ms,
                        );
                    }
                    if retry_recorded {
                        let _ = send_ref(
                            &role,
                            &[
                                "--type".to_string(),
                                "watchdog_alert".to_string(),
                                "--code".to_string(),
                                "rotate_retry".to_string(),
                                "--role".to_string(),
                                role.clone(),
                                "--metric".to_string(),
                                format!("{}/{}", retry_count + 1, rotate_settings.max_prepare_retries),
                            ],
                        );
                    }
                }
                "blocked" => {
                    let retry_count = lock
                        .as_ref()
                        .and_then(|l| l.get("retryCount"))
                        .and_then(js_to_number)
                        .unwrap_or(0.0) as i64;
                    let reason = format!(
                        "preparing 超时且重试耗尽（{retry_count}/{}），不再自动第 {} 次重试",
                        rotate_settings.max_prepare_retries,
                        retry_count + 1
                    );
                    transition_to_rotating_blocked(
                        &obs[idx].member.clone(),
                        &mut st,
                        &mut ledger,
                        &reason,
                        &root,
                        now_ms,
                        deps,
                        send_ref,
                    );
                }
                _ => {}
            }
        }
        *member_state_mut(&mut ledger.machine, &role) = st;
    }

    let mut cold_boot_pass = COLD_BOOT_PASS.with(|c| c.get());
    if cold_boot_pass.is_none() {
        if hc_core_recovered_this_tick {
            cold_boot_pass = Some(1);
        } else if ledger
            .machine
            .get("hcRecoveryPass2DueAtMs")
            .and_then(Value::as_i64)
            .is_some_and(|due| now_ms >= due)
        {
            cold_boot_pass = Some(2);
        }
    }
    if cold_boot_pass == Some(2)
        && let Some(obj) = ledger.machine.as_object_mut()
    {
        obj.remove("hcRecoveryPass2DueAtMs");
    }
    let should_heal_seat = |o: &Obs, ledger: &WatchdogLedger| -> bool {
        if o.rot_state.as_deref() == Some("rotating") { return false; }
        if o.labels.contains_key(LIFECYCLE_LABEL) { return false; }
        if cold_boot_pass.is_some() && o.g.error && !o.g.not_found { return false; }
        let st = ledger.machine.get("members").and_then(|m| m.get(&o.member.role)).unwrap_or(&Value::Null);
        if revive_launching_blocks_heal(st, &o.member, &o.g, &proc_root, now_ms) { return false; }
        let cold_cand = cold_boot_pass.is_some() && is_cold_boot_heal_candidate(&o.member, &o.g, &proc_root);
        cold_cand || needs_heal_of(&o.member, &o.g)
    };
    let mut need_heal_idx: Vec<usize> = obs
        .iter()
        .enumerate()
        .filter(|(_, o)| should_heal_seat(o, &ledger))
        .map(|(i, _)| i)
        .collect();
    // T855 (I-562): on multi-seat startup recovery, heal leader first and stagger
    // subsequent seats (>= 5s interval, only when MemAvailable >= 25%).
    need_heal_idx.sort_by_key(|&i| if member_pos_of(&obs[i].member) == "leader" { 0u8 } else { 1u8 });
    let stagger_ms: u64 = env
        .get("WATCHDOG_REVIVE_STAGGER_MS")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or_else(|| {
            if env.contains_key("HC_BIN") || env.get("CODINGHUB_TEST").map(String::as_str) == Some("1") {
                0
            } else {
                5_000
            }
        });
    let mut healed = 0usize;
    let mut healed_idx: HashSet<usize> = HashSet::new();
    let mut cas_conflict_roles_this_tick: HashSet<String> = HashSet::new();
    for (heal_pos, idx) in need_heal_idx.into_iter().enumerate() {
        if heal_pos > 0 {
            if !mem_available_ratio_at_least(&proc_root, 0.25) {
                record_ledger_event(
                    &mut ledger,
                    "开机错峰自愈暂停（内存余量不足 25%）",
                    &format!("已自愈 {healed} 席，剩余席位待下轮内存回升后恢复"),
                    now_ms,
                );
                break;
            }
            if stagger_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(stagger_ms));
            }
            // C1680 #4: re-check fresh terminal state after stagger/earlier heals; skip if already online.
            let fresh_g = get_obs_fresh(&obs[idx].member);
            obs[idx].labels = if fresh_g.error { BTreeMap::new() } else { fresh_g.labels.clone() };
            obs[idx].g = fresh_g;
            if !should_heal_seat(&obs[idx], &ledger) {
                continue;
            }
        }
        if try_heal(
            &mut obs[idx],
            &obs_snapshot_members,
            &root,
            &mut ledger,
            &ledger_path,
            &env,
            now_ms,
            deps,
            send_ref,
            &used_corpses,
            &ctx.roster,
            &proc_root,
            &mut cas_conflict_roles_this_tick,
        ) {
            healed += 1;
            healed_idx.insert(idx);
        }
    }

    let normal_seats: Vec<usize> = obs
        .iter()
        .enumerate()
        .filter(|(_, o)| !o.labels.contains_key(LIFECYCLE_LABEL))
        .map(|(i, _)| i)
        .collect();
    let all_dead_unhealed = !normal_seats.is_empty()
        && normal_seats.iter().all(|&idx| {
            let fresh = if healed_idx.contains(&idx) {
                get_obs_fresh(&obs[idx].member)
            } else {
                get_obs(&obs[idx].member)
            };
            fresh.error || fresh.state.as_deref() != Some("live")
        });
    if all_dead_unhealed {
        if ledger.state != "paused" {
            ledger.state = "paused".to_string();
            record_ledger_event(
                &mut ledger,
                "全员死且自愈全败→项目暂停",
                "停测停报，恰此一次。人工排查：hc 状态/映射表/磁盘。",
                now_ms,
            );
            let _ = send_ref(
                "human",
                &[
                    "--type".to_string(),
                    "watchdog_alert".to_string(),
                    "--code".to_string(),
                    "all_paused".to_string(),
                ],
            );
        }
        let save_error = save_ledger(&ledger, &ledger_path, Some(&env)).err().map(|e| e.message);
        return finish(ledger, save_error, healed, hc_core_down, true, false, None, None, Vec::new());
    }
    if ledger.state == "paused" || ledger.state == "stopped" {
        let prev = ledger.state.clone();
        ledger.state = "normal".to_string();
        if prev == "paused" {
            record_ledger_event(&mut ledger, "成员复活→恢复监控", &format!("自愈 {healed} 席"), now_ms);
        }
    }

    let watchdog_mode = watchdog_core_state_mode(Some(&env));
    // C1464 §2: core-mode seat state reads straight from the
    // required SeatStateSource memory snapshot (no socket fetcher).
    let core_fetch_closure = |root: &Path, _timeout_ms: i64| -> Option<Vec<Value>> {
        deps.seat_state_source.list_seat_states(root).ok()
    };
    let core_fetch_fn: &dyn Fn(&Path, i64) -> Option<Vec<Value>> = &core_fetch_closure;
    let core_map = if watchdog_mode == "core" {
        fetch_core_seat_state_map(Some(&root), Some(&env), None, Some(core_fetch_fn))
    } else {
        None
    };

    for idx in 0..obs.len() {
        let seat_role = obs[idx].member.role.clone();
        // C1464 §6: per-seat segment isolation — a panic in any
        // segment (backfill/overlimit/draft/half-dead/revive/
        // unread inputs) is ledgered and skipped; the remaining
        // seats and segments still run, and the ledger is saved
        // at the end of the tick regardless.
        let seat_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || {
        let member_snapshot = obs[idx].member.clone();
        let role = member_snapshot.role.clone();
        let position = member_pos_of(&member_snapshot);
        let g = if healed_idx.contains(&idx) {
            get_obs_fresh(&member_snapshot)
        } else {
            get_obs(&member_snapshot)
        };
        if g.error || g.state.as_deref() != Some("live") {
            return;
        }
        let mut st = member_state_mut(&mut ledger.machine, &role).clone();
        let commit = |ledger: &mut WatchdogLedger, st: &Value| {
            *member_state_mut(&mut ledger.machine, &role) = st.clone();
        };
        let needs_heal_now = needs_heal_of(&member_snapshot, &g);
        let (eff_pid, eff_argv) =
            crate::fg_agent::resolve_effective_fg(&proc_root, g.fg_pid, g.pid, &g.fg_argv);
        let idle_shell_now = crate::seat_env::is_idle_shell(&eff_argv.join(" "));
        if !needs_heal_now && !idle_shell_now {
            if st.get("reviveLaunching").is_some_and(Value::is_object) {
                st_set(&mut st, "reviveLaunching", Value::Null);
            }
            if !cas_conflict_roles_this_tick.contains(&role)
                && (st_number(&st, "rosterCasConflicts").unwrap_or(0.0) > 0.0
                    || st_bool(&st, "rosterCasAlerted"))
            {
                st_set(&mut st, "rosterCasConflicts", Value::from(0));
                st_set(&mut st, "rosterCasAlerted", Value::Bool(false));
            }
            if st_bool(&st, "healCircuitOpen") {
                match eff_pid.or(g.pid).filter(|&p| p > 0) {
                    Some(pid) if st_number(&st, "healCircuitStablePid").map(|n| n as i64) == Some(pid) => {
                        st_set(&mut st, "healCircuitOpen", Value::Bool(false));
                        st_set(&mut st, "healAttemptTs", Value::Array(Vec::new()));
                        st_set(&mut st, "healCircuitStablePid", Value::Null);
                    }
                    Some(pid) => st_set(&mut st, "healCircuitStablePid", Value::from(pid)),
                    None => st_set(&mut st, "healCircuitStablePid", Value::Null),
                }
            }
            if matches!(st_str(&st, "st").as_deref(), Some("down") | Some("broken") | Some("survivor")) {
                st_set(&mut st, "st", Value::from("normal"));
                st_set(&mut st, "healFailures", Value::from(0));
                record_ledger_event(&mut ledger, &format!("{role} 回到在线"), "", now_ms);
            }
        } else if st_bool(&st, "healCircuitOpen") {
            st_set(&mut st, "healCircuitStablePid", Value::Null);
        }
        let agy_cur = g.labels.get("codinghub.agy_home").cloned();
        let agy_probe_ok = member_snapshot.engine.as_deref() == Some("agy") && {
            let mut o = g.clone();
            o.fg_pid = eff_pid;
            o.fg_argv = eff_argv;
            crate::seat_env::should_probe_agy_home(&o, agy_cur.is_some())
        };
        if !needs_heal_now
            && !idle_shell_now
            && agy_probe_ok
            && let Some(pid) = eff_pid
            && let Some(env_home) = read_proc_env_var(pid, "HOME", &proc_root)
            && !env_home.is_empty()
        {
            if agy_cur.as_deref() != Some(env_home.as_str()) {
                let ok = match (&member_snapshot.hc_term, &deps.set_label) {
                    (Some(term), Some(setter)) => setter(term, &format!("codinghub.agy_home={env_home}")),
                    _ => false,
                };
                if ok {
                    record_ledger_event(
                        &mut ledger,
                        &format!("{role} agy_home 标签校准"),
                        &format!("{} → {env_home}（前台进程 environ HOME）", agy_cur.as_deref().unwrap_or("（无）")),
                        now_ms,
                    );
                }
            }
        }
        if member_snapshot.engine.as_deref() == Some("claude")
            && let Some(pid) = eff_pid
            && pid > 0
            && read_proc_env_var(pid, "HOME", &proc_root).is_some_and(|h| !h.is_empty())
        {
            let off = read_proc_env_var(pid, "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", &proc_root);
            if off.as_deref() != Some("false")
                && st_number(&st, "ghostSuggestionPid").unwrap_or(-1.0) as i64 != pid
            {
                st_set(&mut st, "ghostSuggestionPid", Value::from(pid));
                record_ledger_event(
                    &mut ledger,
                    &format!("{role} ghost_suggestion_on"),
                    &format!("pid={pid} 前台 claude 缺 CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false（提示建议未关闭；rotate/revive 拉起已自动关闭，此为面板/手工拉起路径）"),
                    now_ms,
                );
            }
        }
        let life_label = g.labels.get(LIFECYCLE_LABEL).cloned();
        if life_label.as_deref() == Some("rotating")
            || life_label.as_deref() == Some("rotating_blocked")
        {
            commit(&mut ledger, &st);
            return;
        }
        {
            let mut member_for_backfill = member_snapshot.clone();
            let seg_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let outcome = try_backfill_native_id(BackfillParams {
                root: root.clone(),
                member: &mut member_for_backfill,
                live: &g,
                roster_seat_envs: Some(ctx.roster.seat_envs.as_mut_slice()),
                roster: None,
                proc_root: proc_root.clone(),
                on_log: None,
                ledger: Some(&mut ledger),
                now_ms,
                deps,
                env: Some(&env),
                rotate_settings: Some(rotate_settings.clone()),
            });
            if outcome.updated {
                obs[idx].member.native_id = member_for_backfill.native_id.clone();
                if let Some(m) = ctx.roster.members.iter_mut().find(|m| m.role == role) {
                    m.native_id = member_for_backfill.native_id.clone();
                }
            } else if outcome.reason == "lookup_error" {
                record_ledger_event(
                    &mut ledger,
                    &format!("{role} 会话编号回填异常"),
                    &js_slice(outcome.how.as_deref().unwrap_or_default(), 200),
                    now_ms,
                );
            }
            }));
            if seg_result.is_err() {
                record_ledger_event(
                    &mut ledger,
                    &format!("{role} 回填段异常已隔离（其余段继续）"),
                    "panic 已捕获，本席位其余段继续执行",
                    now_ms,
                );
            }
        }
        if st_bool(&st, "rotateBlocked") {
            st_set(&mut st, "rotateBlocked", Value::Bool(false));
            record_ledger_event(
                &mut ledger,
                &format!("{role} 会话新生阻塞告警解除"),
                "lifecycle 标签已清，恢复正常监控",
                now_ms,
            );
        }
        {
            let flushed = match &deps.flush_inbox {
                Some(f) => f(&root, &role, member_snapshot.hc_term.as_deref().unwrap_or_default()),
                None => {
                    let out = crate::rotate::lock::flush_inbox_queue(
                        &root,
                        &role,
                        member_snapshot.hc_term.as_deref().unwrap_or_default(),
                        None,
                    );
                    FlushInboxOutcome {
                        flushed: usize::try_from(out.flushed).unwrap_or(0),
                        corrupt: usize::try_from(out.corrupt).unwrap_or(0),
                        failed: usize::try_from(out.failed).unwrap_or(0),
                    }
                }
            };
            if flushed.flushed > 0 || flushed.corrupt > 0 || flushed.failed > 0 {
                record_ledger_event(
                    &mut ledger,
                    &format!("{role} 旧信箱迁移入邮局"),
                    &format!(
                        "迁移 {} 封入 work/mail/{role}/queue{}，已唤醒投递员",
                        flushed.flushed,
                        if flushed.corrupt > 0 {
                            format!("，坏信留置 {}", flushed.corrupt)
                        } else {
                            String::new()
                        }
                    ),
                    now_ms,
                );
            }
        }
        let screen_cache: std::cell::RefCell<Option<(bool, String)>> =
            std::cell::RefCell::new(None);
        let read_screen = |member: &roster_mod::RosterMember,
                           g: &TerminalObservation,
                           deps: &WatchdogDeps|
         -> (bool, String) {
            if let Some(cached) = screen_cache.borrow().clone() {
                return cached;
            }
            let result = match &g.screen {
                Some(text) => (true, text.clone()),
                None => match member.hc_term.as_deref() {
                    Some(term) => match deps.terminal_io.read_terminal(term) {
                        Ok(text) => (true, text),
                        Err(_) => (false, String::new()),
                    },
                    None => (false, String::new()),
                },
            };
            *screen_cache.borrow_mut() = Some(result.clone());
            result
        };
        {
            let (scr_ok, scr_text) = read_screen(&member_snapshot, &g, deps);
            let engine_id = member_snapshot.engine.as_deref().unwrap_or_default();
            let seg_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let hit = match &deps.half_dead_match {
                Some(matcher) => matcher(engine_id, &scr_text),
                None => match_half_dead_screen_default(engine_id, &scr_text),
            };
            let hd_active = deps.half_dead_match.is_some()
                || hit.is_some()
                || has_half_dead_rules(engine_id);
            if scr_ok && hd_active {
                let hd = evaluate_half_dead_alert(
                    &role,
                    hit.as_ref(),
                    &mut st,
                    &HalfDeadOpts {
                        now_ms: Some(now_ms),
                        blocked_cooldown_min: None,
                        screen_text: Some(scr_text.clone()),
                    },
                    now_ms,
                );
                match hd.action {
                    "alert" => {
                        let summary = hd.summary.clone().unwrap_or_default();
                        let pattern = hit.as_ref().map(|h| h.pattern.clone()).unwrap_or_default();
                        let tail_hash = matched_tail_hash(&scr_text);
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 半死屏幕：{summary}"),
                            &format!("引擎 {} 命中规则「{pattern}」（按 role+pattern 冷却去重，屏尾摘要 {tail_hash}）；不自动处置：未重启、未发键", member_snapshot.engine.as_deref().unwrap_or_default()),
                            now_ms,
                        );
                        let to = if position == "leader" { "human" } else { "leader" };
                        let _ = send_ref(
                            to,
                            &[
                                "--type".to_string(),
                                "watchdog_alert".to_string(),
                                "--code".to_string(),
                                "blocked".to_string(),
                                "--role".to_string(),
                                role.clone(),
                                "--metric".to_string(),
                                js_slice(&summary, 48),
                            ],
                        );
                    }
                    "cleared" => {
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 半死屏幕告警解除"),
                            "屏面已恢复正常",
                            now_ms,
                        );
                    }
                    _ => {}
                }
            }
            }));
            if seg_result.is_err() {
                record_ledger_event(
                    &mut ledger,
                    &format!("{role} 半死屏段异常已隔离（其余段继续）"),
                    "panic 已捕获，本席位其余段继续执行",
                    now_ms,
                );
            }
        }
        if member_snapshot.engine.as_deref() == Some("codex") {
            let (scr_ok, scr_text) = read_screen(&member_snapshot, &g, deps);
            if scr_ok {
                let pb = evaluate_codex_policy_block_loop(
                    member_snapshot.engine.as_deref().unwrap_or_default(),
                    &role,
                    &scr_text,
                    &mut st,
                    now_ms,
                );
                match pb.action {
                    "alert" => {
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 连续命中响应拦截（{} 轮）", pb.hits),
                            &format!("命中「{}」——会话已进入不可恢复拦截态，建议执行 codinghub rotate {role} --force 强制硬切（不自动强杀）", pb.line.clone().unwrap_or_default()),
                            now_ms,
                        );
                        let to = if position == "leader" { "human" } else { "leader" };
                        let _ = send_ref(
                            to,
                            &[
                                "--type".to_string(),
                                "watchdog_alert".to_string(),
                                "--code".to_string(),
                                "blocked".to_string(),
                                "--role".to_string(),
                                role.clone(),
                                "--metric".to_string(),
                                js_slice(&format!("rotate_force:{role}"), 48),
                            ],
                        );
                    }
                    "cleared" => {
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 响应拦截告警解除"),
                            "屏面已恢复正常",
                            now_ms,
                        );
                    }
                    _ => {}
                }
            }
        }
        if params_snapshot.rss_warn_mb > 0 {
            let track_pid = g.fg_pid.or(g.pid);
            let rss_mb = track_pid.and_then(|pid| match &deps.read_pid_rss {
                Some(f) => f(pid, &proc_root),
                None => read_pid_rss_mb(pid, &proc_root),
            });
            if let Some(rss) = rss_mb {
                if rss >= params_snapshot.rss_warn_mb {
                    if !st_bool(&st, "rssWarned") {
                        st_set(&mut st, "rssWarned", Value::Bool(true));
                        record_ledger_event(
                            &mut ledger,
                            &format!("{role} 内存占用偏高（{rss} MiB）"),
                            &format!("pid={} 超过 rssWarnMb={} MiB 阈值，建议在闲态用 codinghub revive {role} --recycle 重建释放", track_pid.unwrap_or_default(), params_snapshot.rss_warn_mb),
                            now_ms,
                        );
                        let to = if position == "leader" { "human" } else { "leader" };
                        let _ = send_ref(
                            to,
                            &[
                                "--type".to_string(),
                                "watchdog_alert".to_string(),
                                "--code".to_string(),
                                "rss_high".to_string(),
                                "--role".to_string(),
                                role.clone(),
                                "--metric".to_string(),
                                format!("{rss}MiB/{}MiB", params_snapshot.rss_warn_mb),
                            ],
                        );
                    }
                } else if st_bool(&st, "rssWarned")
                    && rss < ((params_snapshot.rss_warn_mb as f64) * 0.85).round() as i64
                {
                    st_set(&mut st, "rssWarned", Value::Bool(false));
                    record_ledger_event(
                        &mut ledger,
                        &format!("{role} RSS 告警解除"),
                        &format!("当前 RSS={rss} MiB"),
                        now_ms,
                    );
                }
            }
        }
        let (probe_screen_ok, probe_screen_text) = read_screen(&member_snapshot, &g, deps);
        let raw_s = probe_member_status(
            &member_snapshot,
            &g,
            &mut st,
            deps,
            probe_screen_ok,
            &probe_screen_text,
            now_ms,
        );
        let core_rec: Option<Value> = core_map
            .as_ref()
            .and_then(|m| m.lookup(&role, member_snapshot.hc_term.as_deref().unwrap_or_default()).cloned());
        // T855 (I-562): non-solo leader running native subagents -> record alert.
        if position == "leader"
            && !is_s_mode
            && ctx.roster.members.iter().any(|m| member_pos_of(m) == "supervisor")
        {
            let native_subs = core_rec
                .as_ref()
                .and_then(|r| {
                    r.get("runningNativeSubagents")
                        .or_else(|| r.get("running_native_subagents"))
                })
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if native_subs > 0 {
                if !st_bool(&st, "leaderNativeSubagentAlerted") {
                    st_set(&mut st, "leaderNativeSubagentAlerted", Value::Bool(true));
                    record_ledger_event(
                        &mut ledger,
                        &format!("{role} 非独奏模式检测到原生子代理（{native_subs} 个）"),
                        "非独奏阵容禁止 leader 启动原生子代理，请尽快回收并改由 supervisor 执行",
                        now_ms,
                    );
                    let _ = send_ref(
                        "human",
                        &[
                            "--type".to_string(),
                            "watchdog_alert".to_string(),
                            "--code".to_string(),
                            "blocked".to_string(),
                            "--role".to_string(),
                            role.clone(),
                            "--metric".to_string(),
                            format!("running_native_subagents={native_subs}"),
                        ],
                    );
                }
            } else if st_bool(&st, "leaderNativeSubagentAlerted") {
                st_set(&mut st, "leaderNativeSubagentAlerted", Value::Bool(false));
            }
        }
        let core_eval = classify_watchdog_seat_state(core_rec.as_ref(), &raw_s, watchdog_mode);
        let s_state: Option<String> = core_eval.state.clone();
        let s_msg: String = core_eval.msg.clone();
        let mut s_status_ms: Option<i64> = raw_s.status_ms;
        if core_eval.source == "core"
            && s_state.as_deref() == Some("working")
            && let Some(since) = core_rec
                .as_ref()
                .and_then(|r| r.get("stateSinceMs"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
        {
            s_status_ms = Some(since as i64);
        }
        {
            let seg_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let extracted = match &deps.extract_native_id {
                Some(f) => f(&member_snapshot, &g),
                None => extract_native_id_default(&member_snapshot, &g),
            };
            let native_id = extracted
                .or_else(|| g.labels.get("agent_panel.session_id").cloned())
                .or_else(|| {
                    member_snapshot
                        .native_id
                        .clone()
                        .filter(|n| !n.trim().is_empty() && n != "—")
                });
            let seat_idle = is_idle_for_rotate_overlimit(
                core_rec.as_ref(),
                &core_eval,
                raw_s.state.as_deref(),
                watchdog_mode,
            );
            let mut fresh_idle_value = seat_idle;
            if rotate_settings.warn_enabled && seat_idle {
                let fresh_map = if watchdog_mode == "legacy" {
                    None
                } else {
                    fetch_core_seat_state_map(Some(&root), Some(&env), Some(1_500), Some(core_fetch_fn))
                };
                let fresh_rec = fresh_map.as_ref().and_then(|m| {
                    m.lookup(&role, member_snapshot.hc_term.as_deref().unwrap_or_default())
                        .cloned()
                });
                let fresh_raw = probe_member_status(
                    &member_snapshot,
                    &g,
                    &mut st,
                    deps,
                    probe_screen_ok,
                    &probe_screen_text,
                    now_ms,
                );
                let fresh_eval =
                    classify_watchdog_seat_state(fresh_rec.as_ref(), &fresh_raw, watchdog_mode);
                fresh_idle_value = is_idle_for_rotate_overlimit(
                    fresh_rec.as_ref(),
                    &fresh_eval,
                    fresh_raw.state.as_deref(),
                    watchdog_mode,
                );
            }
            let event_sink: Arc<std::sync::Mutex<Vec<(String, String)>>> =
                Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink_clone = event_sink.clone();
            let on_event = move |event: &str, detail: &str| {
                sink_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((event.to_string(), detail.to_string()));
            };
            // Live re-measure on every call (JS tick passes
            // `measureStorage: () => measureSessionStorage(...)`):
            // the overlimit check's pre-send re-evaluation must see a
            // fresh measurement, never a clone of the first one. A
            // panicking measurer degrades to `None` for this seat.
            let measure_fn = deps.measure_storage.clone();
            let measure_member = member_snapshot.clone();
            let measure_g = g.clone();
            let measure_proc = proc_root.clone();
            let measure_io = deps.terminal_io.clone();
            let measure_mail = deps.mail_sender.clone();
            let measure_live = move || -> Option<overlimit::StorageMeasurement> {
                let attempt = std::panic::AssertUnwindSafe(|| match &measure_fn {
                    Some(f) => f(&measure_member, &measure_g),
                    None => measure_storage_default(
                        &measure_member,
                        &measure_g,
                        &measure_proc,
                        &measure_io,
                        &measure_mail,
                    ),
                });
                std::panic::catch_unwind(attempt).ok().flatten()
            };
            let mut st_for_overlimit = st.clone();
            let kick_sender = deps.mail_sender.clone();
            run_watchdog_overlimit_check(OverlimitCheckParams {
                root: root.clone(),
                member: &member_snapshot,
                position: Some(position.clone()),
                is_s_mode,
                native_id,
                settings: rotate_settings.clone(),
                seat_idle,
                check_idle_fn: Some(&move || fresh_idle_value),
                measure_storage: Some(&measure_live),
                read_mail_fn: None,
                send_typed_fn: Some(send_ref),
                on_event: Some(&on_event),
                st: &mut st_for_overlimit,
                now_ms,
                env: Some(&env),
                kick_fn: Some(&move |r: &Path, ro: &str| {
                    if kick_sender.kick_mail(r, ro).is_err() {
                        kick_mail_file(r, ro, wall_now_ms());
                    }
                }),
            });
            st = st_for_overlimit;
            for (event, detail) in event_sink.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
                record_ledger_event(&mut ledger, &event, &detail, now_ms);
            }
            }));
            if seg_result.is_err() {
                record_ledger_event(
                    &mut ledger,
                    &format!("{role} 超限段异常已隔离（其余段继续）"),
                    "panic 已捕获，本席位其余段继续执行",
                    now_ms,
                );
            }
        }
        {
            let err_res = evaluate_error_state_alert(
                &role,
                s_state.as_deref(),
                &sanitize_metric(Some(&s_msg)),
                &mut st,
                now_ms,
                &ErrorStateOpts::default(),
            );
            match err_res.action {
                "alert" => {
                    let summary = err_res.summary.clone().unwrap_or_default();
                    record_ledger_event(
                        &mut ledger,
                        &format!("{role} 席位报错（error 异常态）"),
                        &summary,
                        now_ms,
                    );
                    let to = if position == "leader" { "human" } else { "leader" };
                    let _ = send_ref(
                        to,
                        &[
                            "--type".to_string(),
                            "watchdog_alert".to_string(),
                            "--code".to_string(),
                            "seat_error".to_string(),
                            "--role".to_string(),
                            role.clone(),
                            "--metric".to_string(),
                            format!("error:{summary}"),
                        ],
                    );
                }
                "cleared" => {
                    record_ledger_event(
                        &mut ledger,
                        &format!("{role} 席位报错告警解除"),
                        &format!("当前状态={}", err_res.state.clone().unwrap_or_default()),
                        now_ms,
                    );
                }
                _ => {}
            }
        }
        if s_state.as_deref() == Some("error") {
            settle_idle_poke_review(
                &root,
                &role,
                &position,
                &mut st,
                &mut ledger,
                &ctx.roster,
                now_ms,
                params_snapshot.inquiry_window_min,
                send_ref,
            );
            commit(&mut ledger, &st);
            return;
        }
        if s_state.as_deref() == Some("blocked") {
            let msg = sanitize_metric(Some(&s_msg));
            if !st_bool(&st, "bl") {
                st_set(&mut st, "bl", Value::Bool(true));
                record_ledger_event(&mut ledger, &format!("{role} blocked（权限框等人）"), &msg, now_ms);
                let to = if position == "leader" { "human" } else { "leader" };
                let metric = {
                    let m = js_slice(&msg, 48);
                    if m.is_empty() { "blocked".to_string() } else { m }
                };
                let _ = send_ref(
                    to,
                    &[
                        "--type".to_string(),
                        "watchdog_alert".to_string(),
                        "--code".to_string(),
                        "blocked".to_string(),
                        "--role".to_string(),
                        role.clone(),
                        "--metric".to_string(),
                        metric,
                    ],
                );
            }
            settle_idle_poke_review(
                &root,
                &role,
                &position,
                &mut st,
                &mut ledger,
                &ctx.roster,
                now_ms,
                params_snapshot.inquiry_window_min,
                send_ref,
            );
            commit(&mut ledger, &st);
            return;
        }
        if s_state.is_some() && s_state.as_deref() != Some("blocked") {
            if st_bool(&st, "bl") {
                record_ledger_event(
                    &mut ledger,
                    &format!("{role} blocked 告警解除"),
                    &format!("当前状态={}", s_state.clone().unwrap_or_default()),
                    now_ms,
                );
            }
            st_set(&mut st, "bl", Value::Bool(false));
        }
        if is_s_mode {
            commit(&mut ledger, &st);
            return;
        }
        let sf = read_role_status_file(&root, &role);
        let role_work_ms = read_role_activity_ms(&root, &role, None, Some(&position), &ctx.roster);
        let last_activity_ms = sf.mtime_ms.max(role_work_ms);
        let in_wait_window = sf.waiting_until_ms.is_some_and(|until| now_ms < until);
        let hc_working_ms = if s_state.as_deref() == Some("working") {
            s_status_ms.map(|since| now_ms - since)
        } else {
            None
        };
        let effective_working_ms =
            hc_working_ms.map(|_| (now_ms - (s_status_ms.unwrap_or(0).max(last_activity_ms))).max(0));
        let eff: EffectiveState = if s_state.as_deref() == Some("working") {
            // C1464 §2: terminal rows come from the required
            // SeatStateSource memory snapshot when it carries
            // address/name rows; otherwise the TerminalIo snapshot
            // list (already real, no socket) supplies them.
            let source_rows: Vec<Value> = deps
                .seat_state_source
                .list_seat_states(&root)
                .unwrap_or_default();
            let terminals: Vec<Value> = if source_rows.iter().any(|r| {
                r.get("address").is_some() || r.get("name").is_some()
            }) {
                source_rows
            } else {
                term_snapshots
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "address": t.address,
                            "name": t.name,
                            "state": t.state,
                            "effectiveState": t.state,
                            "watchArmed": t.env.get("watchArmed").map(|v| v == "true"),
                        })
                    })
                    .collect()
            };
            let seat_source_arc = deps.seat_state_source.clone();
            let root_arc = root.clone();
            let seat_state_adapter: SeatStateRpcFn = Arc::new(
                move |term: &str, root_opt: Option<&Path>| -> Option<Value> {
                    let lookup_root = root_opt.unwrap_or(&root_arc);
                    seat_source_arc
                        .get_seat_state(lookup_root, term)
                        .ok()
                        .flatten()
                },
            );
            let seat_state_fn: &SeatStateRpcFnInner = &*seat_state_adapter;
            resolve_effective_state_for_watchdog(&ResolveEffectiveParams {
                root: Some(root.clone()),
                member_hc_term: member_snapshot.hc_term.clone(),
                terminal_address: g.labels.get("address").cloned(),
                terminal_name: member_snapshot.hc_term.clone(),
                hc_state: s_state.clone(),
                terminals,
                seat_state_fn: Some(seat_state_fn),
            })
        } else {
            EffectiveState {
                state: s_state.clone(),
                watch_armed: false,
            }
        };
        let is_idle_watching = s_state.as_deref() == Some("working")
            && eff.state.as_deref() == Some("idle")
            && eff.watch_armed;
        let rot_now = match &deps.is_role_rotating {
            Some(f) => f(&root, &role, &g.labels),
            None => is_role_rotating(&root, &role, &g.labels, &rotate_settings, now_ms, &proc_root)
                .map(str::to_string),
        };
        let suspicious_working = effective_working_ms.is_some_and(|v| {
            v > params_snapshot.working_timeout_min * MIN_MS
                && !in_wait_window
                && !is_idle_watching
                && rot_now.is_none()
        });
        let hard_exempt = roster_mod::is_member_paused(Some(&root), &member_snapshot) || st_present(&st, "halfDeadKey");
        let quota_exhausted = probe_screen_ok
            && codinghub_mail::steps::unread_ladder::is_quota_exhausted_screen(&probe_screen_text);
        if !quota_exhausted && st_bool(&st, "quotaExemptLogged") { st_set(&mut st, "quotaExemptLogged", Value::Bool(false)); }
        let no_send = env.get("WATCHDOG_NO_SEND").is_some_and(|v| !v.is_empty());
        if s_state.as_deref() == Some("working") {
            let poke_act = st_number(&st, "idlePokeActivityMs").unwrap_or(0.0) as i64;
            if !st_present(&st, "idlePokeAt") || last_activity_ms > poke_act {
                for k in ["falseIdleMtimeMs", "idlePokeAt", "idlePokeActivityMs", "idlePokeLetterId"] { st_set(&mut st, k, Value::Null); }
                st_set(&mut st, "idlePokeAlerted", Value::Bool(false));
            }
            if !suspicious_working {
                st_set(&mut st, "idlePokeSkipAt", Value::Null);
                st_set(&mut st, "pokePendingLine", Value::Null);
            } else if st_str(&st, "st").as_deref() == Some("normal") && !hard_exempt {
                let mins = ((effective_working_ms.unwrap_or(0) as f64) / MIN_MS as f64).round() as i64;
                if position == "leader" {
                    st_set(&mut st, "st", Value::from("stuck"));
                    st_set(&mut st, "inquiryAt", Value::from(now_ms));
                    st_set(&mut st, "inquiryStatusMs", s_status_ms.map(Value::from).unwrap_or(Value::Null));
                    st_set(&mut st, "inquiryActivityMs", Value::from(last_activity_ms));
                    record_ledger_event(&mut ledger, &format!("{role} 判定卡死/死循环"),
                        &format!("leader working 持续 {mins}min（阈值 {}）——不敲终端不建信，仅落账本告警", params_snapshot.working_timeout_min), now_ms);
                } else {
                    match try_transient_knock(&member_snapshot, &role, probe_screen_ok, &mut st, deps, no_send) {
                        PokeRes::Sent => {
                            st_set(&mut st, "idlePokeSkipAt", Value::Null);
                            st_set(&mut st, "st", Value::from("inquiry"));
                            st_set(&mut st, "inquiryAt", Value::from(now_ms));
                            st_set(&mut st, "inquiryStatusMs", s_status_ms.map(Value::from).unwrap_or(Value::Null));
                            st_set(&mut st, "inquiryActivityMs", Value::from(last_activity_ms));
                            record_ledger_event(&mut ledger, &format!("{role} working 超时→终端瞬时问询"),
                                &format!("持续 {mins}min（阈值 {}）——已敲终端并回车（零建信），{}min 无活动报 leader", params_snapshot.working_timeout_min, params_snapshot.inquiry_window_min), now_ms);
                        }
                        PokeRes::DryRun => record_ledger_event(&mut ledger, &format!("{role} working 超时（演练跳过）"), "WATCHDOG_NO_SEND=1 跳过终端敲门", now_ms),
                        res @ (PokeRes::Skip | PokeRes::EnterFail | PokeRes::Err(_)) => {
                            let skip_at = st_get(&st, "idlePokeSkipAt").and_then(Value::as_i64).unwrap_or_else(|| { st_set(&mut st, "idlePokeSkipAt", Value::from(now_ms)); match &res { PokeRes::Err(d) => record_ledger_event(&mut ledger, &format!("{role} 终端瞬时敲门失败"), d, now_ms), PokeRes::EnterFail => record_ledger_event(&mut ledger, &format!("{role} 终端瞬时敲门失败"), "send_keys(enter) 发送失败", now_ms), _ => {} } now_ms });
                            if now_ms - skip_at >= params_snapshot.inquiry_window_min * MIN_MS {
                                st_set(&mut st, "idlePokeSkipAt", Value::Null); st_set(&mut st, "pokePendingLine", Value::Null);
                                st_set(&mut st, "st", Value::from("stuck")); st_set(&mut st, "inquiryAt", Value::from(now_ms));
                                st_set(&mut st, "inquiryStatusMs", s_status_ms.map(Value::from).unwrap_or(Value::Null));
                                st_set(&mut st, "inquiryActivityMs", Value::from(last_activity_ms));
                                record_ledger_event(&mut ledger, &format!("{role} 判定卡死/死循环"), &format!("working 持续 {mins}min，因输入框阻塞/回车失败超 {}min", params_snapshot.inquiry_window_min), now_ms);
                                let _ = send_ref("leader", &["--type".into(), "watchdog_alert".into(), "--code".into(), "stuck".into(), "--role".into(), role.clone()]);
                            }
                        }
                    }
                }
                commit(&mut ledger, &st);
                return;
            }
        }
        if st_str(&st, "st").as_deref() == Some("inquiry") {
            let anchor = st_number(&st, "inquiryActivityMs")
                .or_else(|| st_number(&st, "inquiryAt"))
                .unwrap_or(0.0) as i64;
            let activity_advanced = last_activity_ms > anchor;
            let responded = s_status_ms != st_number(&st, "inquiryStatusMs").map(|v| v as i64)
                || (s_state.is_some() && s_state.as_deref() != Some("working"))
                || activity_advanced
                || is_idle_watching;
            if responded {
                st_set(&mut st, "st", Value::from("normal"));
                st_set(&mut st, "inquiryAt", Value::Null);
                record_ledger_event(
                    &mut ledger,
                    &format!("{role} 问询后有活动"),
                    if is_idle_watching {
                        "有效状态 idle 且守望在岗（watchArmed）：无在跑子任务——视为已恢复"
                    } else if activity_advanced {
                        "心跳/交付文件已刷新"
                    } else {
                        ""
                    },
                    now_ms,
                );
            } else {
                let inquiry_at = st_number(&st, "inquiryAt").unwrap_or(0.0) as i64;
                if !hard_exempt && now_ms - inquiry_at > params_snapshot.inquiry_window_min * MIN_MS {
                    st_set(&mut st, "st", Value::from("stuck"));
                    record_ledger_event(
                        &mut ledger,
                        &format!("{role} 判定卡死/死循环"),
                        &format!("问询 {}min 窗口内零活动（质询排队消息未被消化）", params_snapshot.inquiry_window_min),
                        now_ms,
                    );
                    let to = if position == "leader" { "human" } else { "leader" };
                    let _ = send_ref(
                        to,
                        &[
                            "--type".to_string(),
                            "watchdog_alert".to_string(),
                            "--code".to_string(),
                            "stuck".to_string(),
                            "--role".to_string(),
                            role.clone(),
                        ],
                    );
                }
                commit(&mut ledger, &st);
                return;
            }
        }
        if st_str(&st, "st").as_deref() == Some("stuck") {
            let anchor = st_number(&st, "inquiryActivityMs")
                .or_else(|| st_number(&st, "inquiryAt"))
                .unwrap_or(0.0) as i64;
            let activity_advanced = last_activity_ms > anchor;
            if s_status_ms != st_number(&st, "inquiryStatusMs").map(|v| v as i64)
                || (s_state.is_some() && s_state.as_deref() != Some("working"))
                || activity_advanced
                || is_idle_watching
            {
                st_set(&mut st, "st", Value::from("normal"));
                st_set(&mut st, "inquiryAt", Value::Null);
                record_ledger_event(
                    &mut ledger,
                    &format!("{role} 卡死后恢复活动"),
                    if is_idle_watching {
                        "有效状态 idle 且守望在岗（watchArmed）：无在跑子任务——视为已恢复"
                    } else {
                        ""
                    },
                    now_ms,
                );
            } else {
                commit(&mut ledger, &st);
                return;
            }
        }
        if s_state.as_deref() == Some("working") {
            commit(&mut ledger, &st);
            return;
        }
        if s_state.is_none() || matches!(s_state.as_deref(), Some("idle") | Some("done")) {
            let stale_ms = if sf.exists { (now_ms - last_activity_ms).max(0) } else { 0 };
            let wait_default_min = params_snapshot.wait_default_min;
            let wait_mtime_age_ms = if sf.exists { (now_ms - sf.mtime_ms).max(0) } else { 0 };
            let is_default_wait = sf.waiting && sf.waiting_until_ms.is_none();
            let wait_expired = sf.waiting
                && ((sf.waiting_until_ms.is_some_and(|u| now_ms >= u && sf.mtime_ms < u))
                    || (is_default_wait && wait_mtime_age_ms >= wait_default_min * MIN_MS));
            let effective_busy = sf.busy || wait_expired;
            let trigger_idle_review = if is_default_wait {
                wait_expired && stale_ms >= wait_default_min * MIN_MS
            } else {
                effective_busy && !in_wait_window && stale_ms > params_snapshot.suspicious_min * MIN_MS
            };
            if core_eval.allow_false_idle_knock && sf.exists && trigger_idle_review {
                let age_min = (((if is_default_wait { wait_mtime_age_ms } else { stale_ms }) as f64)
                    / MIN_MS as f64)
                    .round() as i64;
                let threshold_min = if is_default_wait { wait_default_min } else { params_snapshot.suspicious_min };
                let shown = js_slice(if !sf.label.is_empty() { &sf.label } else { &sf.first_line }, 40);
                if hard_exempt {
                } else if quota_exhausted {
                    if !st_bool(&st, "quotaExemptLogged") {
                        st_set(&mut st, "quotaExemptLogged", Value::Bool(true));
                        record_ledger_event(&mut ledger, &format!("{role} 假闲置豁免（限额耗尽）"),
                            "终端末行命中额度耗尽提示，跳过假闲置敲门与告警", now_ms);
                    }
                } else if position == "leader" {
                    if !st_present(&st, "falseIdleMtimeMs") {
                        st_set(&mut st, "falseIdleMtimeMs", Value::from(last_activity_ms));
                        st_set(&mut st, "idlePokeAlerted", Value::Bool(true));
                        record_ledger_event(&mut ledger, &format!("{role} 疑似假闲置（撞限流/异常退回空闲）"),
                            &format!("leader 终端={}，心跳「{shown}」已 {age_min}min 无活动（阈值 {threshold_min}min）——不敲终端不建信，仅落账本告警", s_state.clone().unwrap_or_else(|| "null".to_string())), now_ms);
                    }
                } else if !st_present(&st, "idlePokeAt") {
                    if rot_now.is_none() {
                        match try_transient_knock(&member_snapshot, &role, probe_screen_ok, &mut st, deps, no_send) {
                            PokeRes::Sent => {
                                st_set(&mut st, "idlePokeSkipAt", Value::Null);
                                st_set(&mut st, "idlePokeAt", Value::from(now_ms));
                                st_set(&mut st, "idlePokeActivityMs", Value::from(last_activity_ms));
                                st_set(&mut st, "idlePokeLetterId", Value::from("transient_terminal_poke"));
                                st_set(&mut st, "idlePokeAlerted", Value::Bool(false));
                                record_ledger_event(&mut ledger, &format!("{role} 疑似假闲置→终端瞬时敲门"),
                                    &format!("终端={}，心跳「{shown}」已 {age_min}min 无活动（阈值 {threshold_min}min）——已敲终端并回车（零建信），{}min 内刷新即复审通过", s_state.clone().unwrap_or_else(|| "null".to_string()), params_snapshot.inquiry_window_min), now_ms);
                            }
                            PokeRes::DryRun => record_ledger_event(&mut ledger, &format!("{role} 疑似假闲置（演练跳过）"), "WATCHDOG_NO_SEND=1 跳过终端敲门", now_ms),
                            res @ (PokeRes::Skip | PokeRes::EnterFail | PokeRes::Err(_)) => {
                                let skip_at = st_get(&st, "idlePokeSkipAt").and_then(Value::as_i64).unwrap_or_else(|| { st_set(&mut st, "idlePokeSkipAt", Value::from(now_ms)); match &res { PokeRes::Err(d) => record_ledger_event(&mut ledger, &format!("{role} 终端瞬时敲门失败"), d, now_ms), PokeRes::EnterFail => record_ledger_event(&mut ledger, &format!("{role} 终端瞬时敲门失败"), "send_keys(enter) 发送失败", now_ms), _ => {} } now_ms });
                                if now_ms - skip_at >= params_snapshot.inquiry_window_min * MIN_MS && !st_bool(&st, "idlePokeAlerted") {
                                    st_set(&mut st, "idlePokeAlerted", Value::Bool(true)); st_set(&mut st, "falseIdleMtimeMs", Value::from(last_activity_ms)); st_set(&mut st, "pokePendingLine", Value::Null);
                                    record_ledger_event(&mut ledger, &format!("{role} 疑似假闲置（持续草稿/弹卡或回车失败→上报 leader）"),
                                        &format!("心跳「{shown}」已 {age_min}min 无活动，跳过/失败超 {}min", params_snapshot.inquiry_window_min), now_ms);
                                    let _ = send_ref("leader", &["--type".into(), "watchdog_alert".into(), "--code".into(), "false_idle".into(), "--role".into(), role.clone(), "--metric".into(), format!("{age_min}min")]);
                                }
                            }
                        }
                    }
                } else if last_activity_ms > st_number(&st, "idlePokeActivityMs").unwrap_or(0.0) as i64 {
                    for k in ["idlePokeAt", "idlePokeActivityMs", "idlePokeLetterId", "idlePokeSkipAt", "pokePendingLine", "falseIdleMtimeMs"] { st_set(&mut st, k, Value::Null); }
                    st_set(&mut st, "idlePokeAlerted", Value::Bool(false));
                    record_ledger_event(&mut ledger, &format!("{role} 假闲置复审通过"), "敲门后心跳/交付已刷新（lastActivity 推进），视为在场", now_ms);
                } else {
                    settle_idle_poke_review(&root, &role, &position, &mut st, &mut ledger, &ctx.roster, now_ms, params_snapshot.inquiry_window_min, send_ref);
                }
            } else {
                st_set(&mut st, "idlePokeSkipAt", Value::Null);
                st_set(&mut st, "pokePendingLine", Value::Null);
                if st_present(&st, "idlePokeAt") && last_activity_ms > st_number(&st, "idlePokeActivityMs").unwrap_or(0.0) as i64 {
                    for k in ["idlePokeAt", "idlePokeActivityMs", "idlePokeLetterId", "falseIdleMtimeMs"] { st_set(&mut st, k, Value::Null); }
                    st_set(&mut st, "idlePokeAlerted", Value::Bool(false));
                    record_ledger_event(&mut ledger, &format!("{role} 假闲置复审通过"), "敲门后心跳/交付已刷新（lastActivity 推进），视为在场", now_ms);
                } else if st_present(&st, "falseIdleMtimeMs") {
                    st_set(&mut st, "falseIdleMtimeMs", Value::Null);
                    st_set(&mut st, "idlePokeAlerted", Value::Bool(false));
                    record_ledger_event(&mut ledger, &format!("{role} 假闲置告警解除"), "旧账本 falseIdleMtimeMs 已清：心跳/状态不再满足假闲置条件", now_ms);
                }
            }
        }
        commit(&mut ledger, &st);
            },
        ));
        if let Err(payload) = seat_result {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "tick seat segment panicked".to_string());
            record_ledger_event(
                &mut ledger,
                &format!("{seat_role} tick 段异常隔离"),
                &js_slice(&detail, 200),
                now_ms,
            );
        }
    }

    let mut reaped: Vec<ReapedJob> = Vec::new();
    if root.join("work").join("subcli").join("jobs").exists() {
        // Segment isolation (JS end-of-tick try/catch): a reap
        // failure is ledgered and never blocks GC or the final save.
        let env_btree: BTreeMap<String, String> =
            env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        reaped = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match &deps.reap {
                Some(reap) => reap(&root, now_ms, &env_btree, 15_000),
                None => reap_subcli_default(&root, now_ms, &env_btree, 15_000),
            }
        })) {
            Ok(Ok(jobs)) => jobs,
            Ok(Err(detail)) => {
                // C1464 §8: reap failures land in the ledger.
                record_ledger_event(
                    &mut ledger,
                    "subcli reap 失败",
                    &js_slice(&detail, 200),
                    now_ms,
                );
                Vec::new()
            }
            Err(payload) => {
                let detail = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "reap panicked".to_string());
                record_ledger_event(
                    &mut ledger,
                    "subcli reap 异常",
                    &js_slice(&detail, 200),
                    now_ms,
                );
                Vec::new()
            }
        };
        if !reaped.is_empty() {
            let detail = format!(
                "已收割 {} 项：{}",
                reaped.len(),
                reaped
                    .iter()
                    .map(|r: &ReapedJob| format!(
                        "{}({})",
                        r.job,
                        r.reason.clone().unwrap_or_else(|| "runner_died".to_string())
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            record_ledger_event(&mut ledger, "subcli 孤儿任务回收", &detail, now_ms);
        }
    }
    // Segment isolation (JS: GC catch stamps `subcliGcAt` and the
    // tick still ends with `saveLedger`): a GC panic is ledgered,
    // the anchor advances, and the ledger is saved below regardless.
    let gc_outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_daily_subcli_gc(&root, &mut ledger, &ctx.roster, now_ms, &env, deps)
    })) {
        Ok(outcome) => outcome,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "daily gc panicked".to_string());
            record_ledger_event(
                &mut ledger,
                "subcli 每日清理异常",
                &js_slice(&detail, 200),
                now_ms,
            );
            if let Some(obj) = ledger.machine.as_object_mut() {
                obj.insert("subcliGcAt".to_string(), Value::from(now_ms));
            }
            DailyGcOutcome {
                ran: true,
                error: true,
                detail: Some(detail),
                ..Default::default()
            }
        }
    };
    let save_error = save_ledger(&ledger, &ledger_path, Some(&env)).err().map(|e| e.message);
    finish(
        ledger,
        save_error,
        healed,
        hc_core_down,
        false,
        false,
        None,
        Some(gc_outcome),
        reaped,
    )
}

fn matched_tail_hash(screen_text: &str) -> String {
    let clean = strip_ansi(screen_text);
    let lines: Vec<&str> = clean
        .split('\n')
        .map(|l| l.trim_end())
        .filter(|l| !l.is_empty())
        .collect();
    let tail = &lines[lines.len().saturating_sub(15)..];
    js_slice(&sha1_hex(tail.join("\n").as_bytes()), 16)
}

// ---------------------------------------------------------------------------
// Registry scan + alert collection (server.mjs scan/collect parity,
// read-only) backing watchdog.status / watchdog.registry /
// watchdog.alerts
// ---------------------------------------------------------------------------

fn build_lineup(members: &[roster_mod::RosterMember], verifier_mode: &str) -> Value {
    let mut lineup = Map::new();
    let mut leaders = 0i64;
    let mut architects = 0i64;
    let mut supervisors = 0i64;
    let mut verifiers = 0i64;
    for m in members {
        let name = if !m.name.is_empty() { m.name.as_str() } else { m.role.as_str() };
        if name.trim().is_empty() || name == "human" {
            continue;
        }
        let position = if !m.position.is_empty() {
            m.position.as_str()
        } else {
            m.role.as_str()
        };
        match position.trim() {
            "leader" => leaders += 1,
            "architect" => architects += 1,
            "supervisor" => supervisors += 1,
            "verifier" => verifiers += 1,
            _ => {}
        }
    }
    lineup.insert("leaders".to_string(), Value::from(leaders));
    lineup.insert("architects".to_string(), Value::from(architects));
    lineup.insert("supervisors".to_string(), Value::from(supervisors));
    lineup.insert("verifiers".to_string(), Value::from(verifiers));
    lineup.insert(
        "verifierMode".to_string(),
        Value::from(verifier_mode.to_string()),
    );
    Value::Object(lineup)
}

fn scan_member_rows(
    root: &Path,
    members: &[roster_mod::RosterMember],
    terminal_io: &(dyn crate::traits::TerminalIo + 'static),
    measure_label: Option<&MeasureLabelFn>,
    enrich: bool,
) -> Vec<WatchdogMemberItem> {
    let snapshots: Vec<crate::traits::TerminalSnapshot> =
        terminal_io.list_terminals(root).unwrap_or_default();
    let find_snap = |hc_term: &str| -> Option<&crate::traits::TerminalSnapshot> {
        snapshots.iter().find(|t| {
            t.hc_term == hc_term
                || t.address.as_deref() == Some(hc_term)
                || t.name.as_deref() == Some(hc_term)
        })
    };
    members
        .iter()
        .map(|m| {
            let hc_term = m.hc_term.clone().unwrap_or_default();
            // Thin list snapshot (missing / no state / no argv):
            // re-check the single terminal before reporting it idle.
            let snap_owned: Option<crate::traits::TerminalSnapshot> = {
                let listed = find_snap(&hc_term);
                let thin = match listed {
                    None => true,
                    Some(s) => {
                        s.state.is_none() || (s.argv.is_empty() && s.fg_argv.is_empty())
                    }
                };
                if thin
                    && let Ok(Some(fresh)) = terminal_io.get_terminal(&hc_term)
                {
                    Some(fresh)
                } else {
                    listed.cloned()
                }
            };
            let snap = snap_owned.as_ref();
            let mut item = WatchdogMemberItem {
                role: Some(Some(m.role.clone())),
                engine: Some(Some(m.engine.clone().unwrap_or_default())),
                hc_term: Some(Some(hc_term.clone())),
                native_id: Some(Some(m.native_id.clone().unwrap_or_default())),
                status: Some(Some(m.status.clone().unwrap_or_default())),
                live: Some(snap.map(|t| t.live)),
                state: Some(Some(
                    snap.and_then(|t| t.state.clone())
                        .unwrap_or_default(),
                )),
                ..Default::default()
            };
            if snap.and_then(|t| t.state.clone()).is_none() {
                item.state = Some(None);
            }
            if enrich && let Some(snap) = snap {
                if let Some(life) = snap
                    .env
                    .get(LIFECYCLE_LABEL)
                    .or_else(|| snap.env.get("label.codinghub.lifecycle"))
                {
                    item.lifecycle = Some(Some(life.clone()));
                }
                if let Some(label_fn) = measure_label
                    && let Some(label) = label_fn(root, m)
                {
                    item.storage_label = Some(Some(label));
                }
                // C1464 §7: a failed queue read reads as unknown
                // (`None` outer), never a fabricated zero count.
                item.inbox_count = match list_queue_checked(root, &m.role) {
                    Ok(letters) => Some(Some(letters.len() as i64)),
                    Err(_) => None,
                };
            }
            item
        })
        .collect()
}

/// JS `scanWatchdogRegistry({enrich})` (read-only; `runTicks` is a
/// server-side scheduler concern and never fires here).
pub fn scan_watchdog_registry(
    registry_path: &Path,
    env: &HashMap<String, String>,
    now_ms: i64,
    enrich: bool,
    terminal_io: &(dyn crate::traits::TerminalIo + 'static),
    measure_label: Option<&MeasureLabelFn>,
) -> Vec<WatchdogProjectItem> {
    let entries = crate::watchdog_daemon::read_registry_at(registry_path, now_ms).projects;
    let mut result = Vec::new();
    for item in &entries {
        let dir = PathBuf::from(&item.dir);
        let entry_mode = item.mode.clone().unwrap_or_else(|| "M".to_string());
        let decorate = |base_health: &str,
                        _warning: Option<&str>,
                        _mode: &str,
                        members: &[roster_mod::RosterMember],
                        vm: Option<&str>|
         -> (String, Value, String) {
            let eff_vm = roster_mod::derive_verifier_mode(members, vm);
            let lineup = build_lineup(members, &eff_vm);
            (base_health.to_string(), lineup, eff_vm)
        };
        if !dir.exists() {
            let (health, lineup, vm) = decorate("missing", Some("项目目录不存在"), &entry_mode, &[], None);
            result.push(WatchdogProjectItem {
                dir: item.dir.clone(),
                mode: entry_mode.clone(),
                legacy_mode_s: Some(entry_mode == "S"),
                verifier_mode: Some(Some(vm)),
                lineup: Some(Some(lineup)),
                health,
                wd_state: "normal".to_string(),
                warning: Some(Some("项目目录不存在".to_string())),
                time: Some(Some(item.time.clone())),
                registered_at: Some(Some(item.registered_at.clone())),
                updated_at: Some(Some(item.updated_at.clone())),
                members: Vec::new(),
                ..Default::default()
            });
            continue;
        }
        if !dir.join("ledger").join("roster.md").exists() {
            let (health, lineup, vm) = decorate("missing", Some("缺少 ledger/roster.md"), &entry_mode, &[], None);
            result.push(WatchdogProjectItem {
                dir: item.dir.clone(),
                mode: entry_mode.clone(),
                legacy_mode_s: Some(entry_mode == "S"),
                verifier_mode: Some(Some(vm)),
                lineup: Some(Some(lineup)),
                health,
                wd_state: "normal".to_string(),
                warning: Some(Some("缺少 ledger/roster.md".to_string())),
                time: Some(Some(item.time.clone())),
                registered_at: Some(Some(item.registered_at.clone())),
                updated_at: Some(Some(item.updated_at.clone())),
                members: Vec::new(),
                ..Default::default()
            });
            continue;
        }
        let opts = roster_mod::ParseRosterOptions {
            default_mode: None,
            ..Default::default()
        };
        let proj = match roster_mod::parse_roster_with_options_with_env(&dir, &opts, env) {
            Ok(p) => p,
            Err(_) => {
                let (health, lineup, vm) = decorate("error", Some("roster.md 解析失败"), &entry_mode, &[], None);
                result.push(WatchdogProjectItem {
                    dir: item.dir.clone(),
                    mode: entry_mode.clone(),
                    legacy_mode_s: Some(entry_mode == "S"),
                    verifier_mode: Some(Some(vm)),
                    lineup: Some(Some(lineup)),
                    health,
                    wd_state: "normal".to_string(),
                    warning: Some(Some("roster.md 解析失败".to_string())),
                    time: Some(Some(item.time.clone())),
                    registered_at: Some(Some(item.registered_at.clone())),
                    updated_at: Some(Some(item.updated_at.clone())),
                    members: Vec::new(),
                    ..Default::default()
                });
                continue;
            }
        };
        let mode = proj
            .mode
            .clone()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| entry_mode.clone());
        let wd_path = ledger_path_for(&dir, mode == "S");
        let mut wd_state = "normal".to_string();
        if wd_path.exists()
            && let Ok(text) = std::fs::read_to_string(&wd_path)
            && let Some(parsed) = parse_state_line(&text)
        {
            wd_state = parsed;
        }
        let eff_vm = roster_mod::derive_verifier_mode(&proj.members, Some(&proj.verifier_mode));
        let lineup = build_lineup(&proj.members, &eff_vm);
        let health = if wd_state == "paused" {
            "paused"
        } else if wd_state == "stopped" {
            "stopped"
        } else {
            "ok"
        }
        .to_string();
        let member_rows = scan_member_rows(&dir, &proj.members, terminal_io, measure_label, enrich);
        result.push(WatchdogProjectItem {
            dir: item.dir.clone(),
            mode: mode.clone(),
            legacy_mode_s: Some(mode == "S"),
            verifier_mode: Some(Some(eff_vm)),
            lineup: Some(Some(lineup)),
            health,
            wd_state,
            warning: None,
            time: Some(Some(item.time.clone())),
            registered_at: Some(Some(item.registered_at.clone())),
            updated_at: Some(Some(item.updated_at.clone())),
            members: member_rows,
            ..Default::default()
        });
    }
    result
}

const WARN_RE_NEEDLES: &[&str] = &[
    "全员死",
    "项目暂停",
    "映射断裂",
    "原生进程幸存",
    "死且自愈失败",
    "blocked",
    "判定卡死",
    "疑似假闲置",
    "内存占用偏高",
    "hc core 不可达",
    "会话新生阻塞",
    "席位报错",
    "error 异常态",
];
const RESOLVED_RE_NEEDLES: &[&str] = &[
    "回到在线",
    "告警解除",
    "问询后有活动",
    "卡死后恢复",
    "已停止",
    "恢复监控",
    "hc core 恢复",
    "席位报错告警解除",
];

fn row_dimension(row: &str, machine_members: Option<&Map<String, Value>>) -> String {
    let cells: Vec<&str> = row.split('|').map(|c| c.trim()).filter(|c| !c.is_empty()).collect();
    let event_text = cells.get(1).copied().unwrap_or_default();
    if event_text.contains("hc core") {
        return "machine:hc-core".to_string();
    }
    if event_text.contains("全员死") || event_text.contains("项目暂停") || event_text.contains("成员复活") {
        return "machine:project-pause".to_string();
    }
    if let Some(name) = extract_row_member_name(row, machine_members) {
        return format!("member:{name}");
    }
    "machine:project".to_string()
}

fn extract_row_member_name(row: &str, machine_members: Option<&Map<String, Value>>) -> Option<String> {
    let cells: Vec<&str> = row.split('|').map(|c| c.trim()).filter(|c| !c.is_empty()).collect();
    let event_text = cells.get(1).copied().unwrap_or_default();
    let first = event_text.split_whitespace().next().unwrap_or_default();
    if first.is_empty() || first == "hc" {
        return None;
    }
    if let Some(members) = machine_members
        && members.contains_key(first)
    {
        return Some(first.to_string());
    }
    if first
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && event_text.len() > first.len()
    {
        return Some(first.to_string());
    }
    None
}

/// JS `collectWatchdogAlerts(options)` (read-only): scan the registry,
/// surface the newest still-active WARN row per project (dimension
/// aware), plus the system-prompts fallback alert. Plugin alerts are
/// a server.mjs surface outside the watchdog scripts and are not
/// collected here.
pub fn collect_watchdog_alerts(
    registry_path: &Path,
    env: &HashMap<String, String>,
    now_ms: i64,
    terminal_io: &(dyn crate::traits::TerminalIo + 'static),
) -> WatchdogAlertsResult {
    let registered = scan_watchdog_registry(registry_path, env, now_ms, false, terminal_io, None);
    let mut alerts: Vec<WatchdogAlertItem> = Vec::new();
    for entry in &registered {
        if entry.health == "missing" || entry.health == "error" {
            continue;
        }
        let dir = PathBuf::from(&entry.dir);
        let wd_path = ledger_path_for(&dir, entry.mode == "S");
        if !wd_path.exists() {
            continue;
        }
        let Ok(w_text) = std::fs::read_to_string(&wd_path) else {
            continue;
        };
        let state = parse_state_line(&w_text).unwrap_or_else(|| "normal".to_string());
        if state == "stopped" {
            continue;
        }
        let machine = parse_machine_block(&w_text);
        let machine_obj = machine.as_ref().filter(|v| v.is_object());
        let machine_members: Option<Map<String, Value>> = machine_obj
            .and_then(|m| m.get("members"))
            .and_then(Value::as_object)
            .cloned();
        let members_arr: Option<Vec<Value>> = machine_members
            .as_ref()
            .map(|m| m.values().cloned().collect());
        let is_warn = |row: &str| WARN_RE_NEEDLES.iter().any(|n| row.contains(n));
        let is_resolved_row = |row: &str| -> bool {
            if !RESOLVED_RE_NEEDLES.iter().any(|n| row.contains(n)) {
                return false;
            }
            if !is_warn(row) {
                return true;
            }
            row.contains("告警解除")
        };
        let row_still_active = |row: &str| -> bool {
            if row.contains("hc core 不可达") {
                if let Some(mo) = machine_obj
                    && let Some(down) = mo.get("hcCoreDown")
                {
                    return down.as_bool() == Some(true);
                }
                return !(state == "normal"
                    && members_arr.as_ref().is_some_and(|arr| {
                        !arr.is_empty()
                            && arr.iter().all(|m| {
                                m.get("st").and_then(Value::as_str) == Some("normal")
                            })
                    }));
            }
            if row.contains("全员死") || row.contains("项目暂停") {
                return state == "paused";
            }
            if row.contains("对账提醒") {
                return false;
            }
            let Some(arr) = &members_arr else {
                return true;
            };
            let row_member = extract_row_member_name(row, machine_members.as_ref());
            let specific: Option<&Value> = row_member.as_ref().and_then(|name| {
                machine_members.as_ref().and_then(|m| m.get(name))
            });
            let to_check: Vec<&Value> = match specific {
                Some(v) => vec![v],
                None => arr.iter().collect(),
            };
            let any = |pred: &dyn Fn(&Value) -> bool| to_check.iter().any(|m| pred(m));
            if row.contains("会话新生阻塞") || row.contains("rotating_blocked") {
                return any(&|m: &Value| m.get("rotateBlocked").and_then(Value::as_bool) == Some(true));
            }
            if row.contains("席位报错") || row.contains("error 异常态") {
                return any(&|m: &Value| m.get("seatErrorActive").and_then(Value::as_bool) == Some(true));
            }
            if row.to_lowercase().contains("blocked") {
                return any(&|m: &Value| m.get("bl").and_then(Value::as_bool) == Some(true));
            }
            if row.contains("内存占用偏高") {
                return any(&|m: &Value| m.get("rssWarned").and_then(Value::as_bool) == Some(true));
            }
            if row.contains("疑似假闲置") {
                return any(&|m: &Value| {
                    m.get("falseIdleMtimeMs").is_some_and(|v| !v.is_null())
                });
            }
            if row.contains("判定卡死") {
                return any(&|m: &Value| m.get("st").and_then(Value::as_str) == Some("stuck"));
            }
            true
        };
        let rows: Vec<&str> = w_text
            .lines()
            .filter(|l| l.starts_with("| 2"))
            .take(8)
            .collect();
        let mut resolved_dims: HashSet<String> = HashSet::new();
        let mut top_warn: Option<&str> = None;
        for row in &rows {
            let dimension = row_dimension(row, machine_members.as_ref());
            if resolved_dims.contains(&dimension) {
                continue;
            }
            if is_resolved_row(row) {
                resolved_dims.insert(dimension);
                continue;
            }
            if is_warn(row) && row_still_active(row) {
                top_warn = Some(row);
                break;
            }
        }
        if state == "paused" || top_warn.is_some() {
            let cells: Vec<&str> = top_warn
                .unwrap_or_default()
                .split('|')
                .map(|c| c.trim())
                .filter(|c| !c.is_empty())
                .collect();
            alerts.push(WatchdogAlertItem {
                project: dir
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                dir: entry.dir.clone(),
                mode: entry.mode.clone(),
                registered_at: entry.time.clone(),
                state: state.clone(),
                time: cells.first().copied().unwrap_or_default().to_string(),
                event: cells
                    .get(1)
                    .copied()
                    .unwrap_or(if state == "paused" { "项目暂停" } else { "" })
                    .to_string(),
                detail: cells.get(2).copied().unwrap_or_default().to_string(),
                ..Default::default()
            });
        }
    }
    // System-prompt fallback alert (inspectSystemPrompts surface).
    let mut inspect = codinghub_project::system_prompts::inspect_system_prompts(
        &codinghub_project::system_prompts::InspectOptions {
            load: codinghub_project::system_prompts::PromptLoadOptions {
                env: Some(env.clone()),
                file_path: None,
            },
            include_runtime_issues: true,
        },
    ); inspect.issues.retain(|i| i.reason != "missing_entry");
    if !inspect.issues.is_empty() {
        let summary_codes = inspect
            .issues
            .iter()
            .take(6)
            .map(|i| format!("{}({})", i.code, i.reason))
            .collect::<Vec<_>>()
            .join(", ");
        let issues: Vec<Value> = inspect
            .issues
            .iter()
            .filter_map(|i| serde_json::to_value(i).ok())
            .collect();
        alerts.push(WatchdogAlertItem {
            project: "system-prompts".to_string(),
            dir: inspect.path.to_string_lossy().to_string(),
            mode: "global".to_string(),
            registered_at: Some(Some(String::new())),
            state: "warn".to_string(),
            time: if inspect.updated_at_ms > 0 {
                millis_to_iso(inspect.updated_at_ms)
            } else {
                String::new()
            },
            event: "系统提示词回退告警".to_string(),
            detail: format!(
                "{} 条自定义提示词校验未通过已自动回退默认：{summary_codes}",
                inspect.issues.len()
            ),
            issues: Some(issues),
            ..Default::default()
        });
    }
    WatchdogAlertsResult {
        ok: Some(true),
        alerts,
        projects: registered,
        ..Default::default()
    }
}

#[cfg(test)]
mod i574_tests {
    use super::*;

    #[test]
    fn i574_agy_descendant_pb_fd_and_expected_native_id_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let seat_home = dir.path().join("seat-home");
        let conv_dir = seat_home.join(".gemini").join("antigravity-cli").join("conversations");
        std::fs::create_dir_all(&conv_dir).expect("conv_dir");
        let sid_old = "aaaaaaaa-1111-2222-3333-444444444444";
        let sid_new = "bbbbbbbb-1111-2222-3333-444444444444";
        let pb_old = conv_dir.join(format!("{sid_old}.pb"));
        let pb_new = conv_dir.join(format!("{sid_new}.pb"));
        std::fs::write(&pb_old, b"old").expect("pb_old");
        std::fs::write(&pb_new, b"new").expect("pb_new");

        let proc_root = dir.path().join("proc");
        let parent_dir = proc_root.join("5001");
        let child_dir = proc_root.join("5002");
        std::fs::create_dir_all(parent_dir.join("task/5001")).expect("task");
        std::fs::create_dir_all(child_dir.join("fd")).expect("child fd");
        std::fs::write(
            parent_dir.join("environ"),
            format!("HOME={}\0", seat_home.to_string_lossy()).as_bytes(),
        )
        .expect("env");
        std::fs::write(parent_dir.join("task/5001/children"), "5002\n").expect("children");
        std::os::unix::fs::symlink(&pb_old, child_dir.join("fd/3")).expect("fd3");
        std::os::unix::fs::symlink(&pb_new, child_dir.join("fd/4")).expect("fd4");

        let req = LookupNativeIdRequest {
            engine: Some("agy".to_string()),
            pid: 5001,
            fg_pid: Some(5001),
            term_pid: None,
            fg_argv: Vec::new(),
            proc_root,
        };
        // Multiple sessions without expected_native_id -> strict reject.
        let strict = lookup_native_id_default(&req).expect("strict");
        assert_eq!(strict.native_id.as_deref(), Some("?"), "{strict:?}");
        // Expected id matches open descendant .pb fd -> exact match.
        let ok = lookup_native_id_for_expected(&req, sid_new).expect("expected ok");
        assert_eq!(ok.native_id.as_deref(), Some(sid_new), "{ok:?}");
        // Mismatched expected id -> Fail-Closed reject.
        let bad = lookup_native_id_for_expected(&req, "cccccccc-1111-2222-3333-444444444444")
            .expect("expected bad");
        assert_eq!(bad.native_id.as_deref(), Some("?"), "{bad:?}");
    }
}
