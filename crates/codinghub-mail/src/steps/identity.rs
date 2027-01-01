//! `m1e`: 1:1 port of `scripts/mail/steps/identity.mjs` — `hc` calls, per-terminal
//! circuit breaker (I-158 / G6), herdr agent identity check (I-191), watchdog
//! anomaly inspection, core seat state integration (Stage 169 W3-A), and the
//! D2 delivery gate (`check_gate`).
//!
//! JS exports mirrored:
//! - `DEFAULT_MAIL_CORE_STATE_TIMEOUT_MS` → [`DEFAULT_MAIL_CORE_STATE_TIMEOUT_MS`]
//! - `mailCoreStateMode` → [`mail_core_state_mode`]
//! - `resolveMailCoreSeatState` → [`resolve_mail_core_seat_state`]
//! - `isAuthoritativeMailSeatState` → [`is_authoritative_mail_seat_state`]
//! - `setGateDeps` → [`set_gate_deps`]
//! - `hcAsyncDefault` → [`hc_async_default`]
//! - `resetTerminalCircuitBreakers` → [`reset_terminal_circuit_breakers`]
//! - `isTerminalCircuitOpen` → [`is_terminal_circuit_open`]
//! - `getTerminalCircuitState` → [`get_terminal_circuit_state`]
//! - `runHcAsync` → [`run_hc_async`]
//! - `safeGetAsync` / `safeGet` → [`safe_get_async`] / [`safe_get`]
//! - `checkHerdrAgentIdentity` → [`check_herdr_agent_identity`]
//! - `isConfirmedIdleStatus` → [`is_confirmed_idle_status`]
//! - `readWatchdogAnomaly` → [`read_watchdog_anomaly`]
//! - `isAllRotateSystemBatch` → [`is_all_rotate_system_batch`]
//! - `checkGate` → [`check_gate`]
//! - `detectLivePaneEngine` → [`detect_live_pane_engine`]

use crate::constants::{
    append_watchdog_event, leader_role_for, now_epoch_ms, pane_term, sanitize_reason_code,
    HC_CIRCUIT_COOLDOWN_MS, HC_CIRCUIT_FAILURE_THRESHOLD, SERVER_MAIL_HC_WRITE_TIMEOUT_MS,
};
use crate::hc::{self, parse_hc_terminal, HcResult, HcTerminal};
use crate::mail::{
    append_mail_log, enqueue_mail, kick_mail, list_queue, EnqueueMailRequest, LogFields,
};
use crate::steps::screen::{CircuitOpenFn, ScreenPair};
use codinghub_engines::load_raw_engines_json;
use codinghub_project::roster::{parse_roster, RosterMember};
use codinghub_project::rotate_overlimit::{
    is_rotate_passable_letter, is_seat_hold_active_for_rotate_with_env,
};
use codinghub_project::system_prompts::{render_system_prompt, RenderOptions};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1e";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/mail/steps/identity.mjs";

/// Default timeout (ms) when querying core seat state for mail gating.
pub const DEFAULT_MAIL_CORE_STATE_TIMEOUT_MS: u64 = 800;

/// Independent rollback switch: `CODINGHUB_STATE_FOR_MAIL=legacy` falls back
/// 100% to legacy herdr/channel paths; default is `"core"`.
pub fn mail_core_state_mode(env: &HashMap<String, String>) -> &'static str {
    let raw = env
        .get("CODINGHUB_STATE_FOR_MAIL")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if raw == "legacy" {
        "legacy"
    } else {
        "core"
    }
}

/// Core seat state snapshot returned by `get_seat_state` or core IPC.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreSeatState {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub probe_tier: Option<String>,
    #[serde(default)]
    pub terminal_live: Option<bool>,
    #[serde(default)]
    pub foreground_busy: Option<bool>,
    #[serde(default)]
    pub mail_deliverable: Option<bool>,
    #[serde(default)]
    pub unknown_reason: Option<String>,
}

/// Whether `seat_state` marks duplicate live terminals for the same seat
/// (`unknownReason` starting with `"duplicate_live_terminals"`).
pub fn is_duplicate_live_terminals_state(seat_state: Option<&CoreSeatState>) -> bool {
    seat_state
        .and_then(|st| st.unknown_reason.as_deref())
        .is_some_and(|r| r.starts_with("duplicate_live_terminals"))
}

/// Whether a core seat state record is authoritative for mail gating:
/// `probeTier == "degraded"` or `state == "unknown"` always falls back so
/// mail is never stuck.
pub fn is_authoritative_mail_seat_state(seat_state: Option<&CoreSeatState>) -> bool {
    let Some(st) = seat_state else {
        return false;
    };
    if st.probe_tier.as_deref() == Some("degraded") {
        return false;
    }
    if st.state == "unknown" || st.state.is_empty() {
        return false;
    }
    true
}

/// Callback type for injecting `hc` execution.
pub type HcExecFn = Arc<dyn Fn(&[String], u64) -> HcResult + Send + Sync>;
/// Callback type for clock injection.
pub type NowFn = Arc<dyn Fn() -> i64 + Send + Sync>;
/// Callback type for log line injection.
pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;
/// Callback type for core seat state query (`member -> Option<CoreSeatState>`).
pub type GetSeatStateFn = Arc<dyn Fn(&RosterMember) -> Option<CoreSeatState> + Send + Sync>;
/// Callback type for rotating-state lookup (`(root, role, labels) -> Option<String>`).
pub type RotatingStateLookupFn =
    Arc<dyn Fn(&Path, &str, &Map<String, Value>) -> Option<String> + Send + Sync>;
/// Callback type for paused lookup (`(root, member) -> bool`).
pub type MemberPausedFn = Arc<dyn Fn(&Path, &RosterMember) -> bool + Send + Sync>;
/// Callback type for screen-pair read (`(ctx, term, engine) -> ScreenPair`).
pub type GateReadScreenFn =
    Arc<dyn Fn(&IdentityCtx, &str, &str) -> ScreenPair + Send + Sync>;

/// Helper to detect whether an `HcResult` represents a real timeout.
pub fn is_hc_timeout(res: &HcResult) -> bool {
    res.status == 124
        || res
            .error
            .as_deref()
            .is_some_and(|e| e == "hc_timeout" || e.contains("超时"))
}

/// Default `hc` runner (delegates to `crate::hc::hc` with bounded timeout and
/// normalizes timeout outcomes to `status = 124`, `error = Some("hc_timeout")`
/// so circuit-breaker classification matches legacy `hcAsyncDefault`).
pub fn hc_async_default(args: &[String], timeout_ms: u64) -> HcResult {
    let ms = timeout_ms.max(50);
    let mut res = hc::hc(args, ms);
    if is_hc_timeout(&res) {
        res.status = 124;
        res.error = Some("hc_timeout".to_string());
    }
    res
}

// ---------- I-158 / G6: Per-terminal hc circuit breaker ----------

const HC_TERM_CMDS: &[&str] = &["get", "read", "keys", "label"];

fn is_hc_term_cmd(cmd: &str) -> bool {
    HC_TERM_CMDS.contains(&cmd)
}

fn matches_hc_get_not_found(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("no terminal")
        || lower.contains("not_found")
        || lower.contains("not-found")
        || lower.contains("not found")
        || msg.contains("不存在")
        || msg.contains("未找到终端")
}

/// Single terminal circuit breaker entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCircuitEntry {
    pub failures: usize,
    pub last_fail_kind: Option<String>,
    pub last_reason: Option<String>,
    pub open_until: i64,
    pub alerted: bool,
    pub half_open: bool,
    pub half_open_at: i64,
    pub recovered_at: i64,
    pub last_updated_at: i64,
}

impl TerminalCircuitEntry {
    fn new(now_ms: i64) -> Self {
        Self {
            failures: 0,
            last_fail_kind: None,
            last_reason: None,
            open_until: 0,
            alerted: false,
            half_open: false,
            half_open_at: 0,
            recovered_at: 0,
            last_updated_at: now_ms,
        }
    }
}

/// Per-project circuit breaker store (address-keyed, never seat-name-keyed).
#[derive(Debug, Default)]
pub struct TerminalBreakerStore {
    pub entries: HashMap<String, TerminalCircuitEntry>,
    pub last_addr_by_name: HashMap<String, String>,
    pub known_addresses: HashSet<String>,
    pub known_names: HashSet<String>,
}

static DEFAULT_TERMINAL_BREAKERS: OnceLock<Mutex<HashMap<String, Arc<Mutex<TerminalBreakerStore>>>>> =
    OnceLock::new();

fn default_breakers_map() -> &'static Mutex<HashMap<String, Arc<Mutex<TerminalBreakerStore>>>> {
    DEFAULT_TERMINAL_BREAKERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lexical_resolve(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn breaker_project_key(root: Option<&Path>) -> String {
    let Some(r) = root else {
        return "__default__".to_string();
    };
    let s = r.to_string_lossy();
    if s.trim().is_empty() {
        return "__default__".to_string();
    }
    fs::canonicalize(r)
        .unwrap_or_else(|_| lexical_resolve(r))
        .to_string_lossy()
        .into_owned()
}

/// Execution context for `identity` functions (subset of `CourierCtx`).
///
/// Intentionally implements NO `Default`: core gate dependencies (`get_seat_state`,
/// `rotating_state_safe`, `is_member_paused`, `read_screen_pair`) are required
/// and flow directly through `CourierCtx` / `IdentityCtx` rather than a
/// process-global `OnceLock` (`C1451` §二.1 / Contract Erratum 24).
#[derive(Clone)]
pub struct IdentityCtx {
    pub root: Option<PathBuf>,
    pub hc: Option<HcExecFn>,
    pub hc_timeout_ms: Option<u64>,
    pub hc_write_timeout_ms: Option<u64>,
    pub breaker: Option<Arc<Mutex<TerminalBreakerStore>>>,
    pub now: Option<NowFn>,
    pub log: Option<LogFn>,
    pub get_seat_state: GetSeatStateFn,
    pub rotating_state_safe: RotatingStateLookupFn,
    pub is_member_paused: MemberPausedFn,
    pub read_screen_pair: GateReadScreenFn,
    pub env: HashMap<String, String>,
}

impl IdentityCtx {
    pub fn now_ms(&self) -> i64 {
        self.now
            .as_ref()
            .map(|f| f())
            .unwrap_or_else(now_epoch_ms)
    }

    pub fn breaker_store(&self) -> Arc<Mutex<TerminalBreakerStore>> {
        if let Some(ref b) = self.breaker {
            return Arc::clone(b);
        }
        let key = breaker_project_key(self.root.as_deref());
        let mut guard = default_breakers_map().lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(key)
                .or_insert_with(|| Arc::new(Mutex::new(TerminalBreakerStore::default()))),
        )
    }
}

/// Resets per-project (or all) process-global terminal circuit breakers.
pub fn reset_terminal_circuit_breakers(root: Option<&Path>) {
    let mut guard = default_breakers_map().lock().unwrap_or_else(|e| e.into_inner());
    match root {
        None => guard.clear(),
        Some(r) => {
            guard.remove(&breaker_project_key(Some(r)));
        }
    }
}

fn refresh_circuit_half_open(entry: &mut TerminalCircuitEntry, now_ms: i64) -> bool {
    if entry.open_until <= 0 || now_ms < entry.open_until {
        return false;
    }
    entry.open_until = 0;
    entry.half_open = true;
    entry.half_open_at = now_ms;
    entry.failures = (HC_CIRCUIT_FAILURE_THRESHOLD.saturating_sub(1)).max(1);
    entry.alerted = false;
    true
}

/// Prunes expired breaker entries (called at end of tick/sync delivery).
pub fn prune_expired_breakers(ctx: &IdentityCtx, prune_half_open: bool) {
    let store = ctx.breaker_store();
    let now_ms = ctx.now_ms();
    let cooldown = HC_CIRCUIT_COOLDOWN_MS as i64;
    let mut g = store.lock().unwrap_or_else(|e| e.into_inner());
    g.entries.retain(|_, entry| {
        if entry.open_until > 0 && now_ms >= entry.open_until {
            return false;
        }
        if prune_half_open && entry.half_open {
            return false;
        }
        if entry.failures == 0
            && entry.recovered_at > 0
            && now_ms - entry.recovered_at >= cooldown
        {
            return false;
        }
        if entry.failures > 0
            && entry.open_until == 0
            && !entry.half_open
            && entry.last_updated_at > 0
            && now_ms - entry.last_updated_at >= cooldown
        {
            return false;
        }
        true
    });
}

/// Whether `term` is currently inside its 5-minute circuit-open cooldown window.
/// Automatically transitions to half-open when `now >= open_until`.
pub fn is_terminal_circuit_open(ctx: &IdentityCtx, term: &str) -> bool {
    let t = term.trim();
    if t.is_empty() {
        return false;
    }
    let store = ctx.breaker_store();
    let now_ms = ctx.now_ms();
    let mut g = store.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = g.entries.get_mut(t) else {
        return false;
    };
    if entry.open_until <= 0 {
        return false;
    }
    if refresh_circuit_half_open(entry, now_ms) {
        return false;
    }
    now_ms < entry.open_until
}

/// Builds a [`CircuitOpenFn`] closure backed by `ctx`'s real circuit breaker store,
/// for injection into `m1b` (`RealScreenTransport`), `m1c` (`claude_socket`),
/// and `m1d` (`MailRuntimeHooks`).
pub fn make_circuit_open_fn(ctx: &IdentityCtx) -> CircuitOpenFn {
    let cloned = ctx.clone();
    Arc::new(move |term: &str| is_terminal_circuit_open(&cloned, term))
}

/// Snapshot of a terminal's breaker entry (`None` if absent or expired).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCircuitState {
    pub term: String,
    pub failures: usize,
    pub last_fail_kind: Option<String>,
    pub last_reason: Option<String>,
    pub open_until: i64,
    pub alerted: bool,
    pub half_open: bool,
    pub half_open_at: i64,
    pub recovered_at: i64,
    pub last_updated_at: i64,
}

pub fn get_terminal_circuit_state(ctx: &IdentityCtx, term: &str) -> Option<TerminalCircuitState> {
    let t = term.trim();
    if t.is_empty() {
        return None;
    }
    let store = ctx.breaker_store();
    let now_ms = ctx.now_ms();
    let g = store.lock().unwrap_or_else(|e| e.into_inner());
    let entry = g.entries.get(t)?;
    if entry.open_until > 0 && now_ms >= entry.open_until {
        return None;
    }
    Some(TerminalCircuitState {
        term: t.to_string(),
        failures: entry.failures,
        last_fail_kind: entry.last_fail_kind.clone(),
        last_reason: entry.last_reason.clone(),
        open_until: entry.open_until,
        alerted: entry.alerted,
        half_open: entry.half_open,
        half_open_at: entry.half_open_at,
        recovered_at: entry.recovered_at,
        last_updated_at: entry.last_updated_at,
    })
}

fn resolve_role_for_breaker_term(
    root: Option<&Path>,
    last_addr_by_name: &HashMap<String, String>,
    address: &str,
) -> Option<String> {
    let root = root?;
    let target = address.trim();
    if target.is_empty() {
        return None;
    }
    let roster = parse_roster(root).ok()?;
    for m in &roster.members {
        let mt = m.hc_term.as_deref().unwrap_or("").trim();
        if mt.is_empty() || mt == "—" {
            continue;
        }
        if mt == target {
            return Some(m.role.clone());
        }
        if last_addr_by_name.get(mt).map(String::as_str) == Some(target) {
            return Some(m.role.clone());
        }
    }
    None
}

fn notify_circuit_opened(
    ctx: &IdentityCtx,
    canonical_term: &str,
    reason_code: &str,
    failures: usize,
    last_addr_by_name: &HashMap<String, String>,
) {
    let now_ms = ctx.now_ms();
    let target_role =
        resolve_role_for_breaker_term(ctx.root.as_deref(), last_addr_by_name, canonical_term);
    let log_line = format!(
        "[courier] circuit_open term={} role={} reason={} failures={} cooldownMs={}",
        canonical_term,
        target_role.as_deref().unwrap_or("-"),
        reason_code,
        failures,
        HC_CIRCUIT_COOLDOWN_MS
    );
    if let Some(ref log_fn) = ctx.log {
        log_fn(&log_line);
    }
    let Some(root) = ctx.root.as_deref() else {
        return;
    };
    if let Some(ref role) = target_role {
        let reason = format!("{canonical_term}:{reason_code}");
        let _ = append_mail_log(
            root,
            role,
            "circuit_open",
            LogFields {
                from: "courier",
                to: role,
                id: "-",
                reason: &reason,
                now: Some(now_ms),
                extra: "",
            },
            None,
        );
    }
    let mode = parse_roster(root)
        .ok()
        .map(|r| if r.mode.as_deref() == Some("S") { "S" } else { "M" })
        .unwrap_or("M");
    let leader = leader_role_for(root);
    let role_label = target_role
        .as_deref()
        .map(|r| format!("（{r}）"))
        .unwrap_or_default();
    let mut vars = BTreeMap::new();
    vars.insert("term".to_string(), canonical_term.to_string());
    vars.insert(
        "seat".to_string(),
        target_role.clone().unwrap_or_default(),
    );
    vars.insert("seat_note".to_string(), role_label);
    vars.insert("failures".to_string(), failures.to_string());
    vars.insert("reason".to_string(), reason_code.to_string());
    let rendered = render_system_prompt("mail_circuit_open", &vars, &RenderOptions::default())
        .unwrap_or_else(|_| {
            format!(
                "[投递熔断] 终端 {canonical_term} 连续 {failures} 次失败（{reason_code}），暂停投递 5 分钟"
            )
        });
    let summary = rendered
        .strip_prefix("[投递熔断]")
        .map(str::trim_start)
        .unwrap_or(&rendered);
    if mode == "M"
        && let Some(ref ldr) = leader
        && target_role.as_deref() != Some(ldr.as_str())
    {
        let signed = format!("[from: courier] {rendered}");
        let req = EnqueueMailRequest {
            from: "courier".to_string(),
            to: ldr.clone(),
            msg_type: Some("mail_circuit_open".to_string()),
            system: true,
            signed,
            now: Some(now_ms),
            ..Default::default()
        };
        if enqueue_mail(root, &req).is_ok() {
            let _ = kick_mail(root, ldr);
        }
    } else {
        let _ = append_watchdog_event(root, "mail_circuit_open", summary);
    }
}

struct ClassifiedHc {
    ok: bool,
    circuit_already_open: bool,
    kind: &'static str,
    failure_code: String,
    not_found: bool,
    name: Option<String>,
    address: Option<String>,
}

fn classify_hc_outcome(cmd: &str, res: &HcResult, circuit_open: bool) -> ClassifiedHc {
    if circuit_open {
        return ClassifiedHc {
            ok: false,
            circuit_already_open: true,
            kind: "other",
            failure_code: "circuit_open".to_string(),
            not_found: false,
            name: None,
            address: None,
        };
    }
    let timed_out = is_hc_timeout(res);
    if timed_out {
        return ClassifiedHc {
            ok: false,
            circuit_already_open: false,
            kind: match cmd {
                "read" => "read",
                "get" => "get",
                _ => "other",
            },
            failure_code: if cmd == "read" {
                "read_timeout".to_string()
            } else {
                "hc_timeout".to_string()
            },
            not_found: false,
            name: None,
            address: None,
        };
    }
    if cmd == "get" {
        if res.error.is_none() && res.status == 0 {
            match serde_json::from_str::<Value>(&res.out) {
                Ok(j) => {
                    if let Some(err) = j.get("error").filter(|v| !v.is_null()) {
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .or_else(|| err.as_str())
                            .unwrap_or("");
                        if matches_hc_get_not_found(msg) {
                            return ClassifiedHc {
                                ok: true,
                                circuit_already_open: false,
                                kind: "get",
                                failure_code: String::new(),
                                not_found: true,
                                name: None,
                                address: None,
                            };
                        }
                        return ClassifiedHc {
                            ok: false,
                            circuit_already_open: false,
                            kind: "get",
                            failure_code: "get_failed".to_string(),
                            not_found: false,
                            name: None,
                            address: None,
                        };
                    }
                    let name = j
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let address = j
                        .get("address")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    return ClassifiedHc {
                        ok: true,
                        circuit_already_open: false,
                        kind: "get",
                        failure_code: String::new(),
                        not_found: false,
                        name,
                        address,
                    };
                }
                Err(_) => {
                    return ClassifiedHc {
                        ok: false,
                        circuit_already_open: false,
                        kind: "get",
                        failure_code: "get_bad_json".to_string(),
                        not_found: false,
                        name: None,
                        address: None,
                    };
                }
            }
        }
        let combined = format!("{}\n{}", res.err, res.out);
        if res.error.is_none() && matches_hc_get_not_found(&combined) {
            return ClassifiedHc {
                ok: true,
                circuit_already_open: false,
                kind: "get",
                failure_code: String::new(),
                not_found: true,
                name: None,
                address: None,
            };
        }
        let code = res
            .error
            .as_deref()
            .map(sanitize_reason_code)
            .unwrap_or_else(|| "get_failed".to_string());
        return ClassifiedHc {
            ok: false,
            circuit_already_open: false,
            kind: "get",
            failure_code: code,
            not_found: false,
            name: None,
            address: None,
        };
    }
    if cmd == "read" {
        if res.error.is_some() || res.status != 0 {
            let code = res
                .error
                .as_deref()
                .map(sanitize_reason_code)
                .unwrap_or_else(|| "read_failed".to_string());
            return ClassifiedHc {
                ok: false,
                circuit_already_open: false,
                kind: "read",
                failure_code: code,
                not_found: false,
                name: None,
                address: None,
            };
        }
        if res.out.trim_start().starts_with('{')
            && let Ok(j) = serde_json::from_str::<Value>(&res.out)
            && let Some(err) = j.get("error").filter(|v| !v.is_null())
        {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| err.as_str())
                .unwrap_or("read_failed");
            return ClassifiedHc {
                ok: false,
                circuit_already_open: false,
                kind: "read",
                failure_code: sanitize_reason_code(msg),
                not_found: false,
                name: None,
                address: None,
            };
        }
        return ClassifiedHc {
            ok: true,
            circuit_already_open: false,
            kind: "read",
            failure_code: String::new(),
            not_found: false,
            name: None,
            address: None,
        };
    }
    if cmd == "keys" || cmd == "label" {
        if res.error.is_some() || res.status != 0 {
            let code = res
                .error
                .as_deref()
                .map(sanitize_reason_code)
                .unwrap_or_else(|| format!("{cmd}_failed"));
            return ClassifiedHc {
                ok: false,
                circuit_already_open: false,
                kind: "other",
                failure_code: code,
                not_found: false,
                name: None,
                address: None,
            };
        }
        return ClassifiedHc {
            ok: true,
            circuit_already_open: false,
            kind: "other",
            failure_code: String::new(),
            not_found: false,
            name: None,
            address: None,
        };
    }
    ClassifiedHc {
        ok: true,
        circuit_already_open: false,
        kind: "other",
        failure_code: String::new(),
        not_found: false,
        name: None,
        address: None,
    }
}

fn record_hc_outcome(
    ctx: &IdentityCtx,
    cmd: &str,
    raw_term: &str,
    res: &HcResult,
    circuit_open: bool,
) {
    if !is_hc_term_cmd(cmd) {
        return;
    }
    let term = raw_term.trim();
    if term.is_empty() {
        return;
    }
    let outcome = classify_hc_outcome(cmd, res, circuit_open);
    if outcome.circuit_already_open {
        return;
    }
    let now_ms = ctx.now_ms();
    let store = ctx.breaker_store();
    let mut alert_info: Option<(String, String, usize, HashMap<String, String>)> = None;

    {
        let mut g = store.lock().unwrap_or_else(|e| e.into_inner());
        if cmd == "get" {
            if outcome.ok {
                if outcome.not_found {
                    return;
                }
                let Some(addr) = outcome.address.as_deref() else {
                    return;
                };
                g.known_addresses.insert(addr.to_string());
                if let Some(name) = outcome.name.as_deref()
                    && name != addr
                {
                    g.known_names.insert(name.to_string());
                    g.last_addr_by_name
                        .insert(name.to_string(), addr.to_string());
                }
                if term != addr {
                    g.known_names.insert(term.to_string());
                    g.last_addr_by_name
                        .insert(term.to_string(), addr.to_string());
                }
                let Some(entry) = g.entries.get_mut(addr) else {
                    return;
                };
                refresh_circuit_half_open(entry, now_ms);
                // I-158: `hc get` succeeding must not wipe `read` failure counts or half-open probes.
                if entry.last_fail_kind.as_deref() == Some("read")
                    || entry.half_open
                    || entry.open_until > 0
                {
                    return;
                }
                entry.failures = 0;
                entry.last_fail_kind = None;
                entry.last_reason = None;
                entry.open_until = 0;
                entry.half_open = false;
                entry.half_open_at = 0;
                entry.alerted = false;
                entry.recovered_at = now_ms;
                entry.last_updated_at = now_ms;
                return;
            }
            // Never record seat names into breaker entries when `hc get` fails without an address.
            if !g.known_addresses.contains(term) || g.known_names.contains(term) {
                return;
            }
        }

        if outcome.ok {
            let Some(entry) = g.entries.get_mut(term) else {
                return;
            };
            refresh_circuit_half_open(entry, now_ms);
            if outcome.kind == "other" && entry.last_fail_kind.as_deref() != Some("other") {
                return;
            }
            entry.failures = 0;
            entry.last_fail_kind = None;
            entry.last_reason = None;
            entry.open_until = 0;
            entry.half_open = false;
            entry.half_open_at = 0;
            entry.alerted = false;
            entry.recovered_at = now_ms;
            entry.last_updated_at = now_ms;
            return;
        }

        let entry = g
            .entries
            .entry(term.to_string())
            .or_insert_with(|| TerminalCircuitEntry::new(now_ms));
        refresh_circuit_half_open(entry, now_ms);
        entry.failures += 1;
        entry.last_fail_kind = Some(outcome.kind.to_string());
        entry.last_reason = Some(outcome.failure_code.clone());
        entry.recovered_at = 0;
        entry.last_updated_at = now_ms;
        if entry.failures >= HC_CIRCUIT_FAILURE_THRESHOLD && entry.open_until == 0 {
            entry.open_until = now_ms + HC_CIRCUIT_COOLDOWN_MS as i64;
            entry.half_open = false;
            entry.half_open_at = 0;
            if !entry.alerted {
                entry.alerted = true;
                alert_info = Some((
                    term.to_string(),
                    outcome.failure_code,
                    entry.failures,
                    g.last_addr_by_name.clone(),
                ));
            }
        }
    }

    if let Some((canonical_term, reason_code, failures, last_addr_by_name)) = alert_info {
        notify_circuit_opened(ctx, &canonical_term, &reason_code, failures, &last_addr_by_name);
    }
}

/// Extended `hc` result carrying circuit-breaker and timeout metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHcOutcome {
    pub result: HcResult,
    pub circuit_open: bool,
    pub timed_out: bool,
}

/// Unified courier `hc` entry: circuit-breaker short-circuit, read/write timeout
/// capping (`hc_timeout_ms` / `hc_write_timeout_ms`), and failure accounting.
pub fn run_hc_async(ctx: &IdentityCtx, args: &[String], timeout_ms: u64) -> RunHcOutcome {
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let raw_term = if is_hc_term_cmd(cmd) {
        args.get(1).map(|s| s.trim()).unwrap_or("")
    } else {
        ""
    };
    if !raw_term.is_empty() && is_terminal_circuit_open(ctx, raw_term) {
        return RunHcOutcome {
            result: HcResult {
                status: 1,
                out: String::new(),
                err: "circuit_open".to_string(),
                error: Some("circuit_open".to_string()),
            },
            circuit_open: true,
            timed_out: false,
        };
    }
    let base_ms = timeout_ms.max(50);
    let eff_ms = if let Some(cap) = ctx.hc_timeout_ms.filter(|&c| c > 0) {
        if cmd == "keys" {
            let write_cap = ctx
                .hc_write_timeout_ms
                .filter(|&c| c > 0)
                .unwrap_or(SERVER_MAIL_HC_WRITE_TIMEOUT_MS);
            base_ms.min(write_cap)
        } else {
            base_ms.min(cap)
        }
    } else {
        base_ms
    };
    let mut res = if let Some(ref f) = ctx.hc {
        f(args, eff_ms)
    } else {
        hc_async_default(args, eff_ms)
    };
    let timed_out = is_hc_timeout(&res);
    if timed_out {
        res.status = 124;
        res.error = Some("hc_timeout".to_string());
    }
    record_hc_outcome(ctx, cmd, raw_term, &res, false);
    RunHcOutcome {
        result: res,
        circuit_open: false,
        timed_out,
    }
}

/// Parsed terminal with preserved raw `agent` and `foreground` fields (I-191).
#[derive(Debug, Clone, PartialEq)]
pub struct SafeGetTerminal {
    pub terminal: HcTerminal,
    pub agent: Option<String>,
    pub foreground: Option<Value>,
}

/// Result of [`safe_get_async`] / [`safe_get`].
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum SafeGetResult {
    Ok(SafeGetTerminal),
    Err { error: String, circuit_open: bool },
}

impl SafeGetResult {
    pub fn as_ok(&self) -> Option<&SafeGetTerminal> {
        match self {
            Self::Ok(t) => Some(t),
            Self::Err { .. } => None,
        }
    }

    pub fn is_circuit_open(&self) -> bool {
        matches!(
            self,
            Self::Err {
                circuit_open: true,
                ..
            }
        )
    }
}

fn parse_safe_get_json(raw_out: &str) -> SafeGetResult {
    let j: Value = match serde_json::from_str(raw_out) {
        Ok(v) => v,
        Err(e) => {
            return SafeGetResult::Err {
                error: e.to_string(),
                circuit_open: false,
            };
        }
    };
    if let Some(err) = j.get("error").filter(|v| !v.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("hc get 错误");
        return SafeGetResult::Err {
            error: msg.to_string(),
            circuit_open: false,
        };
    }
    let terminal = parse_hc_terminal(&j);
    let agent = j.get("agent").and_then(Value::as_str).map(str::to_string);
    let foreground = j.get("foreground").filter(|v| v.is_object()).cloned();
    SafeGetResult::Ok(SafeGetTerminal {
        terminal,
        agent,
        foreground,
    })
}

/// Async-path `hc get` wrapper (goes through `run_hc_async` + circuit breaker).
pub fn safe_get_async(ctx: &IdentityCtx, term: &str) -> SafeGetResult {
    let args = vec!["get".to_string(), term.to_string()];
    let r = run_hc_async(ctx, &args, 15_000);
    if r.circuit_open {
        return SafeGetResult::Err {
            error: "circuit_open".to_string(),
            circuit_open: true,
        };
    }
    if r.result.error.is_some() || r.result.status != 0 {
        let msg = if !r.result.err.is_empty() {
            r.result.err
        } else {
            r.result.error.unwrap_or_else(|| "hc get 失败".to_string())
        };
        return SafeGetResult::Err {
            error: msg,
            circuit_open: false,
        };
    }
    parse_safe_get_json(&r.result.out)
}

/// Sync `hc get` wrapper (compat for `rotate` / sync callers).
pub fn safe_get(ctx: &IdentityCtx, term: &str) -> SafeGetResult {
    let args = vec!["get".to_string(), term.to_string()];
    let r = if let Some(ref f) = ctx.hc {
        f(&args, 15_000)
    } else {
        hc::hc(&args, 15_000)
    };
    if r.error.is_some() || r.status != 0 {
        let msg = if !r.err.is_empty() {
            r.err
        } else {
            r.error.unwrap_or_else(|| "hc get 失败".to_string())
        };
        return SafeGetResult::Err {
            error: msg,
            circuit_open: false,
        };
    }
    parse_safe_get_json(&r.out)
}

// ---------- Engine identity mapping (zero hardcoded engine names) ----------

struct EngineMatchEntry {
    id: String,
    kind: String,
    hc_agents: Vec<String>,
    pane_launcher: Option<String>,
    argv_re: Option<regex::Regex>,
}

fn load_engine_match_entries() -> Vec<EngineMatchEntry> {
    let Ok((raw, _)) = load_raw_engines_json(None, None, None) else {
        return Vec::new();
    };
    let Some(engines) = raw.get("engines").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (id, spec) in engines {
        let kind = spec
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let mut hc_agents = Vec::new();
        if let Some(a) = spec.get("hcAgent").and_then(Value::as_str)
            && !a.trim().is_empty()
        {
            hc_agents.push(a.trim().to_string());
        }
        if let Some(arr) = spec.get("hcAgents").and_then(Value::as_array) {
            for item in arr {
                if let Some(a) = item.as_str()
                    && !a.trim().is_empty()
                {
                    hc_agents.push(a.trim().to_string());
                }
            }
        }
        let pane_launcher = spec
            .get("paneLauncher")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let argv_re = spec
            .get("argvRe")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .and_then(|pat| regex::Regex::new(pat).ok());
        out.push(EngineMatchEntry {
            id: id.clone(),
            kind,
            hc_agents,
            pane_launcher,
            argv_re,
        });
    }
    out
}

fn map_herdr_identity_to_engine(label: &str) -> Option<String> {
    let raw = label.trim();
    if raw.is_empty() {
        return None;
    }
    let entries = load_engine_match_entries();
    let lower = raw.to_ascii_lowercase();
    for candidate in [raw, lower.as_str()] {
        for e in &entries {
            if e.hc_agents
                .iter()
                .any(|a| a == candidate || a.eq_ignore_ascii_case(candidate))
            {
                return Some(e.id.clone());
            }
        }
        if let Some(e) = entries.iter().find(|e| e.id == candidate) {
            return Some(e.id.clone());
        }
    }
    None
}

/// Identifies the live engine running in a pane from `hc get` data:
/// 1) `kind == "customShell"` engines take priority over standard engines (`argvRe`);
/// 2) `agent` identity mapping;
/// 3) foreground `fgArgv` / `fg_haystack` / terminal `argv` against `paneLauncher` / `argvRe`.
pub fn detect_live_pane_engine(raw: &SafeGetTerminal) -> Option<String> {
    if raw.terminal.state.as_deref() != Some("live") {
        return None;
    }
    let fg_argv = raw.terminal.fg_argv.trim();
    let fg_name = raw
        .foreground
        .as_ref()
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let fg_haystack = [fg_argv, fg_name]
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    let term_argv = raw.terminal.argv.trim();
    let entries = load_engine_match_entries();

    // Pass 1: prioritize `kind == "customShell"` engines (mirrors JS `matchCustomShellEngine`).
    for e in entries.iter().filter(|e| e.kind == "customShell") {
        if let Some(ref re) = e.argv_re
            && ((!fg_argv.is_empty() && re.is_match(fg_argv))
                || (!fg_haystack.is_empty() && re.is_match(&fg_haystack))
                || (!term_argv.is_empty() && re.is_match(term_argv)))
        {
            return Some(e.id.clone());
        }
    }

    if let Some(agent) = raw.agent.as_deref().map(str::trim).filter(|s| !s.is_empty())
        && let Some(mapped) = map_herdr_identity_to_engine(agent)
    {
        return Some(mapped);
    }

    let match_haystack = |haystack: &str| -> Option<String> {
        for e in entries.iter().filter(|e| e.kind != "customShell") {
            if let Some(ref launcher) = e.pane_launcher {
                let stem = launcher
                    .rsplit_once('.')
                    .map(|(s, _)| s)
                    .unwrap_or(launcher.as_str());
                if haystack.contains(launcher.as_str())
                    || (!stem.is_empty() && haystack.contains(stem))
                {
                    return Some(e.id.clone());
                }
            }
            if let Some(ref re) = e.argv_re
                && re.is_match(haystack)
            {
                return Some(e.id.clone());
            }
        }
        None
    };
    if !fg_argv.is_empty()
        && let Some(hit) = match_haystack(fg_argv)
    {
        return Some(hit);
    }
    if !fg_haystack.is_empty()
        && fg_haystack != fg_argv
        && let Some(hit) = match_haystack(&fg_haystack)
    {
        return Some(hit);
    }
    if !term_argv.is_empty()
        && let Some(hit) = match_haystack(term_argv)
    {
        return Some(hit);
    }
    None
}

/// Result of I-191 pre-delivery herdr agent identity check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HerdrIdentityCheck {
    pub ok: bool,
    pub hold: Option<String>,
    pub reason: Option<String>,
    pub mapped: Option<String>,
    pub reported: String,
    pub detected: Option<String>,
}

/// I-191 pre-delivery herdr agent identity check (pure, never panics).
pub fn check_herdr_agent_identity(
    raw_get: Option<&SafeGetTerminal>,
    expected_engine: &str,
) -> HerdrIdentityCheck {
    let expected = expected_engine.trim().to_ascii_lowercase();
    let Some(g) = raw_get.filter(|g| g.terminal.state.as_deref() == Some("live")) else {
        return HerdrIdentityCheck {
            ok: true,
            hold: None,
            reason: None,
            mapped: None,
            reported: String::new(),
            detected: None,
        };
    };
    let raw_agent = g.agent.as_deref().map(str::trim).unwrap_or("");
    let status_app = g
        .terminal
        .status
        .as_ref()
        .and_then(|s| s.get("app"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let reported = if !raw_agent.is_empty() {
        raw_agent
    } else {
        status_app
    };
    if !reported.is_empty() {
        let mapped = map_herdr_identity_to_engine(reported);
        let Some(mapped_id) = mapped else {
            return HerdrIdentityCheck {
                ok: false,
                hold: Some("agent_absent".to_string()),
                reason: Some(format!("herdr_agent_not_registered:{reported}")),
                mapped: None,
                reported: reported.to_string(),
                detected: detect_live_pane_engine(g),
            };
        };
        if !expected.is_empty() && mapped_id != expected {
            return HerdrIdentityCheck {
                ok: false,
                hold: Some("agent_mismatch".to_string()),
                reason: Some(format!(
                    "herdr_agent_mismatch:{reported}->{mapped_id}!={expected}"
                )),
                mapped: Some(mapped_id.clone()),
                reported: reported.to_string(),
                detected: Some(mapped_id),
            };
        }
        return HerdrIdentityCheck {
            ok: true,
            hold: None,
            reason: None,
            mapped: Some(mapped_id.clone()),
            reported: reported.to_string(),
            detected: Some(mapped_id),
        };
    }
    let detected = detect_live_pane_engine(g);
    let Some(det) = detected else {
        if g.terminal.status.is_none() {
            return HerdrIdentityCheck {
                ok: false,
                hold: Some("agent_absent".to_string()),
                reason: Some("herdr_agent_absent".to_string()),
                mapped: None,
                reported: String::new(),
                detected: None,
            };
        }
        return HerdrIdentityCheck {
            ok: true,
            hold: None,
            reason: None,
            mapped: None,
            reported: String::new(),
            detected: None,
        };
    };
    if !expected.is_empty() && det != expected {
        return HerdrIdentityCheck {
            ok: false,
            hold: Some("agent_mismatch".to_string()),
            reason: Some(format!("detected_engine_mismatch:{det}!={expected}")),
            mapped: Some(det.clone()),
            reported: String::new(),
            detected: Some(det),
        };
    }
    HerdrIdentityCheck {
        ok: true,
        hold: None,
        reason: None,
        mapped: Some(det.clone()),
        reported: String::new(),
        detected: Some(det),
    }
}

/// G1: confirmed idle only when herdr explicitly reports `idle` or `done`.
pub fn is_confirmed_idle_status(g: Option<&SafeGetTerminal>) -> bool {
    let Some(t) = g else {
        return false;
    };
    let st = t
        .terminal
        .status
        .as_ref()
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    matches!(st, "idle" | "done")
}

/// Parses the watchdog ledger machine JSON block written by
/// `codinghub-lifecycle` `save_ledger`: the real on-disk layout is
/// `<!-- machine\n{…}\n-->` (lifecycle `parse_machine_block` mirror).
/// The legacy ```` ```json ```` fenced spelling is still accepted as a
/// fallback so stale ledgers keep reading.
fn parse_watchdog_machine_block(text: &str) -> Option<Value> {
    if let Some(start) = text.find("<!-- machine\n") {
        let rest = &text[start + "<!-- machine\n".len()..];
        let end = rest.find("\n-->")?;
        return serde_json::from_str(rest[..end].trim()).ok();
    }
    let fence_start = text.find("```json")? + "```json".len();
    let after_fence = &text[fence_start..];
    let fence_end = after_fence.find("```")?;
    serde_json::from_str(after_fence[..fence_end].trim()).ok()
}

/// Reads watchdog anomaly (`broken | survivor | down | rss | false_idle`) for `role`
/// from `work/status/watchdog.md`'s `<!-- machine … -->` JSON block.
pub fn read_watchdog_anomaly(root: &Path, role: &str) -> Option<&'static str> {
    let text = fs::read_to_string(root.join("work").join("status").join("watchdog.md")).ok()?;
    let machine = parse_watchdog_machine_block(&text)?;
    let st = machine.get("members")?.get(role)?.as_object()?;
    match st.get("st").and_then(Value::as_str) {
        Some("broken") => return Some("broken"),
        Some("survivor") => return Some("survivor"),
        Some("down") => return Some("down"),
        _ => {}
    }
    if st
        .get("healFailures")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0
    {
        return Some("down");
    }
    if st.get("rssWarned").and_then(Value::as_bool) == Some(true) {
        return Some("rss");
    }
    if st
        .get("falseIdleMtimeMs")
        .is_some_and(|v| !v.is_null())
    {
        return Some("false_idle");
    }
    None
}

/// Rotate-passable system letter (`from == "rotate" && system == true`).
pub fn is_rotate_system_letter(letter: &Value) -> bool {
    letter.get("from").and_then(Value::as_str) == Some("rotate")
        && letter.get("system").and_then(Value::as_bool) == Some(true)
}

/// Non-empty batch where every letter is a rotate system letter.
pub fn is_all_rotate_system_batch(letters: &[Value]) -> bool {
    !letters.is_empty() && letters.iter().all(is_rotate_system_letter)
}

/// Resolves core seat state for `member` (`CODINGHUB_STATE_FOR_MAIL=legacy` -> `None`).
pub fn resolve_mail_core_seat_state(
    ctx: &IdentityCtx,
    member: &RosterMember,
) -> Option<CoreSeatState> {
    if mail_core_state_mode(&ctx.env) == "legacy" {
        return None;
    }
    (ctx.get_seat_state)(member)
}

/// Options for [`check_gate`].
#[derive(Debug, Clone)]
pub struct CheckGateOpts<'a> {
    pub system_only: bool,
    pub letters: Option<&'a [Value]>,
    pub require_screen: bool,
}

impl Default for CheckGateOpts<'_> {
    fn default() -> Self {
        Self {
            system_only: false,
            letters: None,
            require_screen: true,
        }
    }
}

/// Result of the D2 delivery gate ([`check_gate`]).
#[derive(Debug, Clone, Default)]
pub struct GateOutcome {
    pub pass: bool,
    pub dead: Option<String>,
    pub hold: Option<String>,
    pub rotating: bool,
    pub awaiting_rotate: bool,
    pub status: Option<Value>,
    pub recognition_state: Option<String>,
    pub term: Option<String>,
    pub engine: String,
    pub identity_reason: Option<String>,
    pub core_seat_state: Option<CoreSeatState>,
}

/// Rejects engines marked `seat = false` (e.g. `kimi` per D-141) as formal seats.
pub fn check_formal_seat_engine(engine: Option<&str>) -> Result<(), String> {
    let Some(eng) = engine.map(str::trim).filter(|s| !s.is_empty() && *s != "—") else {
        return Ok(());
    };
    let catalog = codinghub_engines::load_engine_capabilities(None);
    if let Some(cap) = codinghub_engines::find_engine_capability(eng, &catalog) && !cap.seat {
        return Err(format!("引擎 \"{}\" 不能作为正式席位投信（缺少专属投递通道，按 D-141 拒绝）", cap.id));
    }
    Ok(())
}

/// D2 delivery gate: evaluates route, circuit breaker, live terminal, I-191
/// agent identity, pause, watchdog anomaly, rotating, awaiting_rotate, core
/// seat state, blocked status, and (when `require_screen`) screen recognition.
/// Pure read-only check; never mutates letter state.
pub fn check_gate(
    ctx: &IdentityCtx,
    member: Option<&RosterMember>,
    opts: &CheckGateOpts<'_>,
) -> GateOutcome {
    let mut out = GateOutcome::default();
    let Some(member) = member else {
        out.dead = Some("no_route".to_string());
        return out;
    };
    if member.role.trim().is_empty() {
        out.dead = Some("no_route".to_string());
        return out;
    }
    let term = member.hc_term.as_deref().unwrap_or("").trim();
    out.engine = member.engine.clone().unwrap_or_default();
    if let Err(reason) = check_formal_seat_engine(Some(&out.engine)) {
        out.dead = Some("unsupported_seat_engine".to_string());
        out.identity_reason = Some(reason);
        return out;
    }
    if term.is_empty() || term == "—" {
        out.dead = Some("no_route".to_string());
        return out;
    }
    out.term = Some(term.to_string());
    if is_terminal_circuit_open(ctx, term) {
        out.hold = Some("circuit_open".to_string());
        return out;
    }
    let g_res = safe_get_async(ctx, term);
    if g_res.is_circuit_open() || is_terminal_circuit_open(ctx, term) {
        out.hold = Some("circuit_open".to_string());
        return out;
    }
    let Some(g) = g_res.as_ok() else {
        out.hold = Some("terminal_absent".to_string());
        return out;
    };
    if g.terminal.state.as_deref() != Some("live") {
        out.hold = Some("terminal_absent".to_string());
        return out;
    }
    let resolved_term = pane_term(
        g.terminal.address.as_deref(),
        g.terminal.name.as_deref(),
        term,
    );
    out.term = Some(resolved_term.clone());
    out.status = g.terminal.status.clone();

    // I-191 agent identity check before reading screen.
    let identity = check_herdr_agent_identity(Some(g), &out.engine);
    if !identity.ok {
        out.hold = identity.hold;
        out.identity_reason = identity.reason;
        return out;
    }

    let root = ctx.root.as_deref();
    let owned_queue;
    let queued: &[Value] = if let Some(l) = opts.letters {
        l
    } else if let Some(r) = root {
        owned_queue = list_queue(r, &member.role);
        &owned_queue
    } else {
        &[]
    };

    let rotating = root
        .and_then(|r| (ctx.rotating_state_safe)(r, &member.role, &g.terminal.labels))
        .is_some();
    out.rotating = rotating;
    let all_rotate_system = is_all_rotate_system_batch(queued);
    if !(all_rotate_system && rotating)
        && let Some(r) = root
    {
        if (ctx.is_member_paused)(r, member) {
            out.hold = Some("paused".to_string());
            return out;
        }
        if let Some(wd) = read_watchdog_anomaly(r, &member.role) {
            let all_knock = !queued.is_empty()
                && queued.iter().all(|l| {
                    l.get("from").and_then(Value::as_str) == Some("watchdog")
                        && l.get("type").and_then(Value::as_str) == Some("watchdog_inquiry")
                });
            if !all_knock {
                out.hold = Some(format!("watchdog_{wd}"));
                return out;
            }
        }
    }

    if rotating && !opts.system_only {
        out.hold = Some("rotating".to_string());
        return out;
    }

    let awaiting_rotate = !rotating
        && root.is_some_and(|r| {
            is_seat_hold_active_for_rotate_with_env(
                r,
                &member.role,
                member.native_id.as_deref(),
                &ctx.env,
                true,
            )
        });
    out.awaiting_rotate = awaiting_rotate;
    if awaiting_rotate && !opts.system_only {
        let all_passable = !queued.is_empty() && queued.iter().all(is_rotate_passable_letter);
        if !all_passable {
            out.hold = Some("awaiting_rotate".to_string());
            return out;
        }
    }

    let mut core_member = member.clone();
    core_member.hc_term = Some(resolved_term.clone());
    let core_state = resolve_mail_core_seat_state(ctx, &core_member);
    let rotate_handoff_passable =
        (all_rotate_system && rotating) || (awaiting_rotate && !queued.is_empty() && queued.iter().all(is_rotate_passable_letter));
    if is_duplicate_live_terminals_state(core_state.as_ref())
        && !opts.system_only
        && !rotate_handoff_passable
    {
        out.core_seat_state = core_state;
        out.hold = Some("duplicate_live_terminals".to_string());
        return out;
    }
    if is_authoritative_mail_seat_state(core_state.as_ref())
        && let Some(cs) = core_state
    {
        out.core_seat_state = Some(cs.clone());
        if cs.state == "offline" || cs.terminal_live == Some(false) {
            out.hold = Some("terminal_absent".to_string());
            return out;
        }
        if cs.state == "blocked" {
            out.hold = Some("blocked".to_string());
            return out;
        }
        if cs.state == "working" && cs.foreground_busy == Some(true) && opts.require_screen {
            out.hold = Some("foreground_working".to_string());
            return out;
        }
    }

    if out
        .status
        .as_ref()
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        == Some("blocked")
    {
        out.hold = Some("blocked".to_string());
        return out;
    }
    if is_terminal_circuit_open(ctx, &resolved_term) {
        out.hold = Some("circuit_open".to_string());
        return out;
    }
    if !opts.require_screen {
        out.pass = true;
        return out;
    }
    let scr = (ctx.read_screen_pair)(ctx, &resolved_term, &out.engine);
    if scr.error.as_deref() == Some("circuit_open")
        || is_terminal_circuit_open(ctx, &resolved_term)
    {
        out.hold = Some("circuit_open".to_string());
        return out;
    }
    let rec_state = scr.rec.state.as_str();
    if scr.error.is_none() && rec_state == "busy" {
        out.recognition_state = Some("busy".to_string());
        out.hold = Some("temporarily_busy".to_string());
        return out;
    }
    if scr.error.is_some() || !matches!(rec_state, "ready" | "draft" | "placeholder") {
        out.hold = Some("no_input_box".to_string());
        return out;
    }
    out.recognition_state = Some(rec_state.to_string());
    out.pass = true;
    out
}
