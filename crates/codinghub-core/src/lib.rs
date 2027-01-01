pub mod claude_statusline;
pub mod courier_loop;
pub mod gate;
pub mod herdr_adapter;
pub mod ledger_read;
pub mod lifecycle_adapters;
pub mod registry;
pub mod resolver;
pub mod rpc_server;
pub mod seat_state;
pub mod who;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const CORE_PROTOCOL_VERSION: u32 = 1;
pub const CORE_VERSION_TAG: &str = "1B";

/// Active core RPC methods (Stage 185 complete surface: exact 1:1 parity
/// with `codinghub_rpc_types::CORE_RPC_METHODS`, 69 methods).
pub const CORE_RPC_METHODS: &[&str] = &[
    "core.health",
    "hc.list",
    "hc.get",
    "project.resolve",
    "who.list",
    "mail.read",
    "coord.nextId",
    "mail.send",
    "mail.inbox",
    "mail.state",
    "mail.systemNow",
    "mail.admin.list",
    "mail.admin.recall",
    "mail.admin.retry",
    "mail.admin.requeue",
    "mail.admin.dead",
    "mail.admin.clearStash",
    "mail.admin.manualSend",
    "mail.admin.copied",
    "gate.list",
    "gate.events.subscribe",
    "gate.reportHumanInput",
    "ledger.read",
    "ops.exec",
    "schedule.list",
    "schedule.upsert",
    "schedule.delete",
    "schedule.toggle",
    "schedule.runNow",
    "watchdog.status",
    "watchdog.tick",
    "watchdog.start",
    "watchdog.stop",
    "watchdog.alerts",
    "seat.revive",
    "seat.env",
    "rotate.capabilities",
    "rotate.settingsGet",
    "rotate.settingsSave",
    "rotate.settingsReset",
    "rotate.active",
    "rotate.search",
    "rotate.prepare",
    "rotate.exec",
    "rotate.complete",
    "rotate.cancel",
    "rotate.force",
    "rotate.adopt",
    "seat.state.list",
    "seat.state.get",
    "seat.events.subscribe",
    "decision.nextId",
    "decision.append",
    "decision.amend",
    "subcli.spawn",
    "subcli.run",
    "subcli.status",
    "subcli.resume",
    "subcli.cancel",
    "subcli.merge",
    "subcli.discard",
    "subcli.rollback",
    "subcli.reap",
    "subcli.kickoff",
    "subcli.adopt",
    "subcli.worktree",
    "subcli.worktrees",
    "subcli.attachInfo",
    "subcli.gc",
];

pub const HIGH_PRIV_WRITE_METHODS: &[&str] = &[
    "coord.nextId",
    "mail.send",
    "mail.read",
    "mail.systemNow",
    "mail.admin.recall",
    "mail.admin.retry",
    "mail.admin.requeue",
    "mail.admin.dead",
    "mail.admin.clearStash",
    "mail.admin.manualSend",
    "mail.admin.copied",
    "gate.reportHumanInput",
    "ops.exec",
    "schedule.upsert",
    "schedule.delete",
    "schedule.toggle",
    "schedule.runNow",
    "watchdog.tick",
    "watchdog.start",
    "watchdog.stop",
    "seat.revive",
    "seat.env",
    "rotate.settingsSave",
    "rotate.settingsReset",
    "rotate.prepare",
    "rotate.exec",
    "rotate.complete",
    "rotate.cancel",
    "rotate.force",
    "rotate.adopt",
    "decision.nextId",
    "decision.append",
    "decision.amend",
    "subcli.spawn",
    "subcli.run",
    "subcli.resume",
    "subcli.cancel",
    "subcli.merge",
    "subcli.discard",
    "subcli.rollback",
    "subcli.reap",
    "subcli.kickoff",
    "subcli.adopt",
    "subcli.worktree",
    "subcli.gc",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreRpcError {
    pub code: String,
    pub message: String,
    #[serde(rename = "exitCode")]
    pub exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl CoreRpcError {
    pub fn new(code: impl Into<String>, message: impl Into<String>, exit_code: i32) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            exit_code,
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new("INVALID_PARAMS", message, 2)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("NOT_FOUND", message, 1)
    }

    pub fn no_match(message: impl Into<String>) -> Self {
        Self::new("NO_MATCH", message, 4)
    }

    pub fn core_unavailable(message: impl Into<String>) -> Self {
        Self::new("CORE_UNAVAILABLE", message, 3)
    }

    pub fn protocol_unsupported(message: impl Into<String>) -> Self {
        Self::new("PROTOCOL_UNSUPPORTED", message, 3)
    }

    pub fn caller_unverified(message: impl Into<String>) -> Self {
        Self::new("CALLER_UNVERIFIED", message, 4)
    }

    pub fn too_many_subscribers(message: impl Into<String>) -> Self {
        Self::new("TOO_MANY_SUBSCRIBERS", message, 3)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("INTERNAL_ERROR", message, 1)
    }
}

impl std::fmt::Display for CoreRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for CoreRpcError {}

pub fn is_test_mode(env: &HashMap<String, String>) -> bool {
    matches!(
        env.get("CODINGHUB_TEST").map(|s| s.trim()),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

/// Env var disabling the background delivery loop (`"1"`/`"true"` → off).
pub const LOOP_ENV_DELIVERY: &str = "CODINGHUB_DISABLE_DELIVERY";
/// Env var disabling the background schedule loop (`"1"`/`"true"` → off).
pub const LOOP_ENV_SCHEDULE: &str = "CODINGHUB_DISABLE_SCHEDULE";
/// Env var disabling the background watchdog loop (`"1"`/`"true"` → off).
pub const LOOP_ENV_WATCHDOG: &str = "CODINGHUB_DISABLE_WATCHDOG";

/// Enable flags for the three background loops, read from the server env.
///
/// Each `CODINGHUB_DISABLE_*` variable accepts (case-insensitive, trimmed):
/// `"1"` / `"true"` / `"yes"` → loop disabled (`false`), and
/// `"0"` / `"false"` / `"no"` → loop enabled (`true`). Empty or
/// unrecognized values fall back to the default: enabled (`true`) in
/// normal mode, disabled (`false`) when `CODINGHUB_TEST=1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreLoopFlags {
    pub delivery: bool,
    pub schedule: bool,
    pub watchdog: bool,
}

impl CoreLoopFlags {
    pub fn from_env(env: &HashMap<String, String>) -> Self {
        Self {
            delivery: loop_enabled(env, LOOP_ENV_DELIVERY),
            schedule: loop_enabled(env, LOOP_ENV_SCHEDULE),
            watchdog: loop_enabled(env, LOOP_ENV_WATCHDOG),
        }
    }

    /// `core.health` `loops` object (`{delivery, schedule, watchdog}`).
    pub fn loops_json(&self) -> Value {
        serde_json::json!({
            "delivery": self.delivery,
            "schedule": self.schedule,
            "watchdog": self.watchdog,
        })
    }

    /// `core.health` `loopEnv` object mapping each loop to its env var name.
    pub fn loop_env_json() -> Value {
        serde_json::json!({
            "delivery": LOOP_ENV_DELIVERY,
            "schedule": LOOP_ENV_SCHEDULE,
            "watchdog": LOOP_ENV_WATCHDOG,
        })
    }
}

fn loop_enabled(env: &HashMap<String, String>, disable_key: &str) -> bool {
    let default_enabled = !is_test_mode(env);
    match env.get(disable_key).map(|s| s.trim().to_ascii_lowercase()) {
        Some(v) if v == "1" || v == "true" || v == "yes" => false,
        Some(v) if v == "0" || v == "false" || v == "no" => true,
        _ => default_enabled,
    }
}

/// Live runtime status of the three background loops, exposed via `core.health`.
///
/// Separate from [`CoreLoopFlags`] (configured intent): `running` only turns
/// `true` once a loop task actually starts, and `last_run_ms` records its most
/// recent tick timestamp (`None` / JSON `null` until a tick runs).
#[derive(Debug, Default)]
pub struct LoopRuntimeState {
    delivery_running: std::sync::atomic::AtomicBool,
    schedule_running: std::sync::atomic::AtomicBool,
    watchdog_running: std::sync::atomic::AtomicBool,
    delivery_last_ms: std::sync::atomic::AtomicI64,
    schedule_last_ms: std::sync::atomic::AtomicI64,
    watchdog_last_ms: std::sync::atomic::AtomicI64,
    delivery_panics: std::sync::atomic::AtomicU64,
    schedule_panics: std::sync::atomic::AtomicU64,
    watchdog_panics: std::sync::atomic::AtomicU64,
    delivery_slow: std::sync::atomic::AtomicU64,
    schedule_slow: std::sync::atomic::AtomicU64,
    watchdog_slow: std::sync::atomic::AtomicU64,
    delivery_restarts: std::sync::atomic::AtomicU64,
    schedule_restarts: std::sync::atomic::AtomicU64,
    watchdog_restarts: std::sync::atomic::AtomicU64,
    delivery_last_by_project: std::sync::Mutex<HashMap<String, i64>>,
    schedule_last_by_project: std::sync::Mutex<HashMap<String, i64>>,
    watchdog_last_by_project: std::sync::Mutex<HashMap<String, i64>>,
    delivery_in_flight: std::sync::Mutex<HashMap<String, (i64, bool)>>,
    schedule_in_flight: std::sync::Mutex<HashMap<String, (i64, bool)>>,
    watchdog_in_flight: std::sync::Mutex<HashMap<String, (i64, bool)>>,
}

impl LoopRuntimeState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_running(&self, loop_name: &str, running: bool) {
        use std::sync::atomic::Ordering::Release;
        match loop_name {
            "delivery" => self.delivery_running.store(running, Release),
            "schedule" => self.schedule_running.store(running, Release),
            "watchdog" => self.watchdog_running.store(running, Release),
            _ => {}
        }
    }

    pub fn record_run_ms(&self, loop_name: &str, ts_ms: i64) {
        use std::sync::atomic::Ordering::Release;
        let v = ts_ms.max(0);
        match loop_name {
            "delivery" => self.delivery_last_ms.store(v, Release),
            "schedule" => self.schedule_last_ms.store(v, Release),
            "watchdog" => self.watchdog_last_ms.store(v, Release),
            _ => {}
        }
    }

    pub fn record_project_run_ms(&self, loop_name: &str, project_root: &Path, ts_ms: i64) {
        let map_ref = match loop_name {
            "delivery" => Some(&self.delivery_last_by_project),
            "schedule" => Some(&self.schedule_last_by_project),
            "watchdog" => Some(&self.watchdog_last_by_project),
            _ => None,
        };
        if let Some(m) = map_ref
            && let Ok(mut guard) = m.lock()
        {
            guard.insert(project_root.to_string_lossy().into_owned(), ts_ms.max(0));
        }
        self.record_run_ms(loop_name, ts_ms);
    }

    pub fn record_panic(&self, loop_name: &str) {
        use std::sync::atomic::Ordering::AcqRel;
        match loop_name {
            "delivery" => {
                self.delivery_panics.fetch_add(1, AcqRel);
            }
            "schedule" => {
                self.schedule_panics.fetch_add(1, AcqRel);
            }
            "watchdog" => {
                self.watchdog_panics.fetch_add(1, AcqRel);
            }
            _ => {}
        }
    }

    pub fn record_slow(&self, loop_name: &str) {
        use std::sync::atomic::Ordering::AcqRel;
        match loop_name {
            "delivery" => {
                self.delivery_slow.fetch_add(1, AcqRel);
            }
            "schedule" => {
                self.schedule_slow.fetch_add(1, AcqRel);
            }
            "watchdog" => {
                self.watchdog_slow.fetch_add(1, AcqRel);
            }
            _ => {}
        }
    }

    pub fn record_restart(&self, loop_name: &str) {
        use std::sync::atomic::Ordering::AcqRel;
        match loop_name {
            "delivery" => {
                self.delivery_restarts.fetch_add(1, AcqRel);
            }
            "schedule" => {
                self.schedule_restarts.fetch_add(1, AcqRel);
            }
            "watchdog" => {
                self.watchdog_restarts.fetch_add(1, AcqRel);
            }
            _ => {}
        }
    }

    fn in_flight_map(
        &self,
        loop_name: &str,
    ) -> Option<&std::sync::Mutex<HashMap<String, (i64, bool)>>> {
        match loop_name {
            "delivery" => Some(&self.delivery_in_flight),
            "schedule" => Some(&self.schedule_in_flight),
            "watchdog" => Some(&self.watchdog_in_flight),
            _ => None,
        }
    }

    /// Record that a project tick started (`C1483` §4.4 in-flight slow visibility).
    pub fn mark_project_started(&self, loop_name: &str, project_root: &Path, started_ms: i64) {
        if let Some(m) = self.in_flight_map(loop_name)
            && let Ok(mut guard) = m.lock()
        {
            guard.insert(project_root.to_string_lossy().into_owned(), (started_ms, false));
        }
    }

    /// Clear a project tick's in-flight entry once finished.
    pub fn mark_project_finished(&self, loop_name: &str, project_root: &Path) {
        if let Some(m) = self.in_flight_map(loop_name)
            && let Ok(mut guard) = m.lock()
        {
            guard.remove(&project_root.to_string_lossy().into_owned());
        }
    }

    /// Mark an in-flight round as having already logged its slow warning (warn once/round).
    pub fn mark_slow_warned_once(&self, loop_name: &str, project_root: &Path) -> bool {
        if let Some(m) = self.in_flight_map(loop_name)
            && let Ok(mut guard) = m.lock()
            && let Some(entry) = guard.get_mut(&project_root.to_string_lossy().into_owned())
            && !entry.1
        {
            entry.1 = true;
            return true;
        }
        false
    }

    /// Dynamically compute active in-flight ticks and elapsed durations for `core.health`.
    pub fn in_flight_json(&self) -> Value {
        let now = now_ms();
        let build = |m: &std::sync::Mutex<HashMap<String, (i64, bool)>>| -> Value {
            let obj: serde_json::Map<String, Value> = m
                .lock()
                .map(|g| {
                    g.iter()
                        .map(|(k, (start, _))| {
                            (
                                k.clone(),
                                serde_json::json!({
                                    "startedAtMs": start,
                                    "elapsedMs": (now - *start).max(0),
                                }),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            Value::Object(obj)
        };
        serde_json::json!({
            "delivery": build(&self.delivery_in_flight),
            "schedule": build(&self.schedule_in_flight),
            "watchdog": build(&self.watchdog_in_flight),
        })
    }

    /// Count active rounds currently exceeding their slow threshold that have NOT
    /// yet been recorded in `*_slow` (`C1486 §4`: prevents double-counting).
    pub fn active_slow_count(&self, loop_name: &str, threshold_ms: i64) -> u64 {
        let now = now_ms();
        let Some(m) = self.in_flight_map(loop_name) else {
            return 0;
        };
        m.lock()
            .map(|g| {
                g.values()
                    .filter(|(start, warned)| !*warned && now - *start >= threshold_ms)
                    .count() as u64
            })
            .unwrap_or(0)
    }

    fn map_json(m: &std::sync::Mutex<HashMap<String, i64>>) -> Value {
        let map: serde_json::Map<String, Value> = m
            .lock()
            .map(|g| g.iter().map(|(k, v)| (k.clone(), Value::from(*v))).collect())
            .unwrap_or_default();
        Value::Object(map)
    }

    pub fn delivery_last_by_project_json(&self) -> Value {
        Self::map_json(&self.delivery_last_by_project)
    }

    pub fn last_run_by_project_json(&self) -> Value {
        serde_json::json!({
            "delivery": Self::map_json(&self.delivery_last_by_project),
            "schedule": Self::map_json(&self.schedule_last_by_project),
            "watchdog": Self::map_json(&self.watchdog_last_by_project),
        })
    }

    pub fn delivery_panics(&self) -> u64 {
        use std::sync::atomic::Ordering::Acquire;
        self.delivery_panics.load(Acquire)
    }

    pub fn errors_json(&self) -> Value {
        use std::sync::atomic::Ordering::Acquire;
        serde_json::json!({
            "deliveryPanics": self.delivery_panics.load(Acquire),
            "schedulePanics": self.schedule_panics.load(Acquire),
            "watchdogPanics": self.watchdog_panics.load(Acquire),
            "deliverySlow": self.delivery_slow.load(Acquire) + self.active_slow_count("delivery", 120_000),
            "scheduleSlow": self.schedule_slow.load(Acquire) + self.active_slow_count("schedule", 120_000),
            "watchdogSlow": self.watchdog_slow.load(Acquire) + self.active_slow_count("watchdog", 600_000),
            "deliveryRestarts": self.delivery_restarts.load(Acquire),
            "scheduleRestarts": self.schedule_restarts.load(Acquire),
            "watchdogRestarts": self.watchdog_restarts.load(Acquire),
        })
    }

    pub fn running_json(&self) -> Value {
        use std::sync::atomic::Ordering::Acquire;
        serde_json::json!({
            "delivery": self.delivery_running.load(Acquire),
            "schedule": self.schedule_running.load(Acquire),
            "watchdog": self.watchdog_running.load(Acquire),
        })
    }

    pub fn last_run_ms_json(&self) -> Value {
        use std::sync::atomic::Ordering::Acquire;
        let opt = |v: i64| if v > 0 { Value::from(v) } else { Value::Null };
        serde_json::json!({
            "delivery": opt(self.delivery_last_ms.load(Acquire)),
            "schedule": opt(self.schedule_last_ms.load(Acquire)),
            "watchdog": opt(self.watchdog_last_ms.load(Acquire)),
        })
    }
}

pub fn current_uid() -> u32 {
    // SAFETY: getuid() is always safe and has no preconditions.
    unsafe { libc::getuid() }
}

pub fn real_os_home_dir() -> Option<PathBuf> {
    let uid = current_uid();
    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
        let uid_str = uid.to_string();
        for line in passwd.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 6 && parts[2] == uid_str && !parts[5].is_empty() {
                return Some(PathBuf::from(parts[5]));
            }
        }
    }
    std::env::var_os("HOME").map(PathBuf::from)
}

pub fn env_map_from_process() -> HashMap<String, String> {
    std::env::vars().collect()
}

pub fn is_seat_state_enabled(env: &HashMap<String, String>) -> bool {
    !matches!(
        env.get("CODINGHUB_CORE_SEAT_STATE").map(|s| s.trim()),
        Some("0" | "false" | "FALSE" | "no" | "NO")
    )
}

pub fn active_rpc_methods(seat_state_enabled: bool) -> Vec<&'static str> {
    if seat_state_enabled {
        CORE_RPC_METHODS.to_vec()
    } else {
        CORE_RPC_METHODS
            .iter()
            .copied()
            .filter(|m| !m.starts_with("seat.state.") && *m != "seat.events.subscribe")
            .collect()
    }
}

pub fn active_capabilities(seat_state_enabled: bool) -> Vec<&'static str> {
    if seat_state_enabled {
        codinghub_engines::CORE_CAPABILITIES.to_vec()
    } else {
        codinghub_engines::CORE_CAPABILITIES
            .iter()
            .copied()
            .filter(|c| !c.starts_with("seat."))
            .collect()
    }
}

/// Resolve the `codinghub-core.sock` UDS path with strict `C750`/`G-041` test isolation.
///
/// - If `CODINGHUB_CORE_SOCK` is explicitly set:
///   - In test mode (`CODINGHUB_TEST=1`), reject paths inside the real `/run/user/<uid>`
///     or real OS `HOME` (unless under `/tmp` or a `tmp` subdir) with `TEST_GUARD_BLOCKED`.
/// - If `CODINGHUB_CORE_SOCK` is unset:
///   - In test mode (`CODINGHUB_TEST=1`), hard-reject with `E_CORE_SOCK_TEST_UNSET` (exitCode 3).
///   - In production mode, default to `${XDG_RUNTIME_DIR:-/run/user/<uid>}/codinghub-core.sock`.
pub fn resolve_core_socket_path(env: &HashMap<String, String>) -> Result<PathBuf, CoreRpcError> {
    let test_mode = is_test_mode(env);
    let configured = env
        .get("CODINGHUB_CORE_SOCK")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    if let Some(raw) = configured {
        let p = PathBuf::from(raw);
        if test_mode {
            let uid = current_uid();
            let real_run_dir = PathBuf::from(format!("/run/user/{uid}"));
            if p.starts_with(&real_run_dir) {
                return Err(CoreRpcError::new(
                    "TEST_GUARD_BLOCKED",
                    format!(
                        "CODINGHUB_TEST=1 禁止使用真实运行时目录 socket: {}",
                        p.display()
                    ),
                    3,
                ));
            }
            if let Some(real_home) = real_os_home_dir() {
                let real_cfg = real_home.join(".config").join("codinghub");
                let real_share = real_home.join(".local").join("share").join("codinghub");
                if p.starts_with(&real_cfg) || p.starts_with(&real_share) {
                    return Err(CoreRpcError::new(
                        "TEST_GUARD_BLOCKED",
                        format!(
                            "CODINGHUB_TEST=1 禁止使用真实用户配置目录 socket: {}",
                            p.display()
                        ),
                        3,
                    ));
                }
            }
        }
        return Ok(p);
    }

    if test_mode {
        return Err(CoreRpcError::new(
            "E_CORE_SOCK_TEST_UNSET",
            "CODINGHUB_TEST=1 时必须显式设置 CODINGHUB_CORE_SOCK，禁止连接宿主机默认 socket",
            3,
        ));
    }

    let runtime_dir = env
        .get("XDG_RUNTIME_DIR")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", current_uid())));
    Ok(runtime_dir.join("codinghub-core.sock"))
}

/// Discover the CodingHub repository / installation root containing `scripts/` and `core/`.
pub fn resolve_repo_root(env: &HashMap<String, String>) -> PathBuf {
    for key in ["CODINGHUB_REPO_ROOT", "CODINGHUB_INSTALL_ROOT"] {
        if let Some(val) = env.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let p = PathBuf::from(val);
            if p.join("scripts").is_dir() {
                return p;
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cur: Option<&Path> = exe.parent();
        for _ in 0..5 {
            if let Some(dir) = cur {
                if dir.join("scripts").join("engines.json").is_file() {
                    return dir.to_path_buf();
                }
                cur = dir.parent();
            } else {
                break;
            }
        }
    }
    if let Some(home) = env
        .get("HOME")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(real_os_home_dir)
    {
        let installed = home.join(".local").join("share").join("codinghub");
        if installed.join("scripts").is_dir() {
            return installed;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn is_pid_alive(pid: u32, proc_root: &Path) -> bool {
    if pid == 0 {
        return false;
    }
    if proc_root != Path::new("/proc") {
        return proc_root.join(pid.to_string()).is_dir();
    }
    if proc_root.join(pid.to_string()).is_dir() {
        return true;
    }
    // SAFETY: kill(pid, 0) checks process existence without sending a signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_socket_blocks_unset_in_test_mode() {
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        let err = resolve_core_socket_path(&env).unwrap_err();
        assert_eq!(err.code, "E_CORE_SOCK_TEST_UNSET");
        assert_eq!(err.exit_code, 3);
    }

    #[test]
    fn resolve_socket_blocks_real_runtime_dir_in_test_mode() {
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert(
            "CODINGHUB_CORE_SOCK".to_string(),
            format!("/run/user/{}/codinghub-core.sock", current_uid()),
        );
        let err = resolve_core_socket_path(&env).unwrap_err();
        assert_eq!(err.code, "TEST_GUARD_BLOCKED");
        assert_eq!(err.exit_code, 3);
    }

    #[test]
    fn resolve_socket_allows_isolated_tmp_in_test_mode() {
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert(
            "CODINGHUB_CORE_SOCK".to_string(),
            "/tmp/codinghub-test-sock/core.sock".to_string(),
        );
        let p = resolve_core_socket_path(&env).unwrap();
        assert_eq!(p, PathBuf::from("/tmp/codinghub-test-sock/core.sock"));
    }

    #[test]
    fn active_methods_filters_seat_state_when_disabled() {
        let mut got = active_rpc_methods(true);
        let mut want = codinghub_rpc_types::CORE_RPC_METHODS.to_vec();
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want, "CORE_RPC_METHODS must match codinghub-rpc-types exactly (69/69)");
        assert_eq!(active_rpc_methods(true).len(), 69);
        assert_eq!(active_rpc_methods(false).len(), 66);
        assert!(!active_rpc_methods(false).iter().any(|m| m.starts_with("seat.state.")));
        assert!(!active_rpc_methods(false).contains(&"seat.events.subscribe"));
        assert!(active_rpc_methods(false).contains(&"seat.revive"));
        assert!(active_rpc_methods(false).contains(&"seat.env"));
        assert!(HIGH_PRIV_WRITE_METHODS.contains(&"mail.admin.dead"));
        assert!(HIGH_PRIV_WRITE_METHODS.contains(&"mail.admin.clearStash"));
        assert!(HIGH_PRIV_WRITE_METHODS.contains(&"subcli.spawn"));
        assert!(HIGH_PRIV_WRITE_METHODS.contains(&"subcli.run"));
        assert!(HIGH_PRIV_WRITE_METHODS.contains(&"subcli.merge"));
        assert!(!HIGH_PRIV_WRITE_METHODS.contains(&"subcli.status"));
        assert!(!HIGH_PRIV_WRITE_METHODS.contains(&"subcli.worktrees"));
        assert!(!HIGH_PRIV_WRITE_METHODS.contains(&"subcli.attachInfo"));
        assert!(!HIGH_PRIV_WRITE_METHODS.contains(&"rotate.trigger"));
        assert!(!HIGH_PRIV_WRITE_METHODS.contains(&"rotate.cancelHttp"));
    }

    #[test]
    fn loop_flags_default_on_in_production_off_in_test_mode() {
        let prod = CoreLoopFlags::from_env(&HashMap::new());
        assert_eq!(
            prod,
            CoreLoopFlags {
                delivery: true,
                schedule: true,
                watchdog: true
            }
        );
        let mut test_env = HashMap::new();
        test_env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        let test_flags = CoreLoopFlags::from_env(&test_env);
        assert_eq!(
            test_flags,
            CoreLoopFlags {
                delivery: false,
                schedule: false,
                watchdog: false
            }
        );
    }

    #[test]
    fn loop_flags_disable_and_force_enable_vars() {
        let mut env = HashMap::new();
        env.insert("CODINGHUB_DISABLE_DELIVERY".to_string(), "1".to_string());
        env.insert("CODINGHUB_DISABLE_SCHEDULE".to_string(), "true".to_string());
        env.insert("CODINGHUB_DISABLE_WATCHDOG".to_string(), "0".to_string());
        assert_eq!(
            CoreLoopFlags::from_env(&env),
            CoreLoopFlags {
                delivery: false,
                schedule: false,
                watchdog: true
            }
        );
        // Explicit "0" wins over the CODINGHUB_TEST=1 default-off.
        let mut test_env = HashMap::new();
        test_env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        test_env.insert(
            "CODINGHUB_DISABLE_DELIVERY".to_string(),
            "false".to_string(),
        );
        let flags = CoreLoopFlags::from_env(&test_env);
        assert!(flags.delivery);
        assert!(!flags.schedule);
        assert!(!flags.watchdog);
        assert_eq!(flags.loops_json()["delivery"], Value::Bool(true));
        assert_eq!(
            CoreLoopFlags::loop_env_json()["watchdog"],
            Value::String("CODINGHUB_DISABLE_WATCHDOG".to_string())
        );
    }
}
