//! Watchdog start/stop — 1:1 port of `scripts/watchdog-start.mjs`
//! (52 lines) and `scripts/watchdog-stop.mjs` (63 lines), plus the
//! project registry (`scripts/registry.mjs`) those scripts drive.
//!
//! C1440 §4.1 sizing decision: after final assembly the core
//! `LifecycleLoopSwitches`-gated loop replaces any independent
//! daemon process, so this module deliberately carries NO pid-file
//! daemon start/stop/status surface — start/stop are registry-only
//! (`watchdog_start` register + initial tick, `watchdog_stop`
//! unregister + ledger mark), exactly like the JS scripts. The only
//! lock retained is the registry file lock ([`with_registry_lock`]).
//!
//! JS → Rust mapping:
//! - `watchdog-start.mjs` → [`watchdog_start`] (delegate first, then
//!   resolve root, parse roster with `defaultMode: 'M'`, register in
//!   the watchdog registry, run the initial tick unless
//!   `WATCHDOG_START_NO_INITIAL_TICK=1`)
//! - `watchdog-stop.mjs` → [`watchdog_stop`] (delegate first, then
//!   unregister, clean legacy per-project systemd user timers, mark
//!   `work/status/watchdog.md` / `work/runtime/watchdog.md` ledgers
//!   `state: stopped`)
//! - `registry.mjs` `getRegistryPath` / `readRegistry` /
//!   `registerProject` / `unregisterProject` /
//!   `assertValidProjectDir` / `withRegistryLock` →
//!   [`get_registry_path_with_env`], [`read_registry`],
//!   [`register_project`], [`unregister_project`],
//!   [`assert_valid_project_dir`], [`with_registry_lock`]
//!
//! Registry file format is byte-compatible with the JS one:
//! `{version: 2, projects: [{dir, mode, time, registeredAt, updatedAt}]}`
//! written atomically (same-dir tmp + rename, `0600`) under a
//! `${path}.lock` file lock (5s timeout, 15s stale takeover).

#[path = "stuck_reminder.rs"]
pub mod stuck_reminder;

use crate::error::{invalid_params, make_error};
use crate::plugin_watchdog_hook::{delegate_watchdog_if_overridden, DelegateOptions};
use crate::traits::{atomic_write_0600, millis_to_iso, resolve_absolute};
use codinghub_project::roster as roster_mod;
use codinghub_rpc_types::WatchdogLifecycleResult;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::{Path, PathBuf}, process::Command};

/// JS `REGISTRY_VERSION`.
pub const REGISTRY_VERSION: u32 = 2;
const LOCK_TIMEOUT_MS: i64 = 5_000;
const LOCK_STALE_MS: i64 = 15_000;

/// One normalised registry entry (JS `normalizeEntry`; unknown keys are
/// dropped on write, exactly like the JS).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegistryEntry {
    /// Project root directory (absolute, resolved).
    pub dir: String,
    /// `S`/`M` or `null`.
    pub mode: Option<String>,
    /// Display time (`YYYY-MM-DD HH:MM:SS`, UTC).
    pub time: String,
    /// First registration ISO time.
    #[serde(rename = "registeredAt")]
    pub registered_at: String,
    /// Last update ISO time.
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
}

/// Registry file shape (`{version: 2, projects: [...]}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegistryData {
    /// Schema version (always 2 on write).
    pub version: u32,
    /// Normalised project entries (deduplicated by dir).
    pub projects: Vec<RegistryEntry>,
}

impl Default for RegistryData {
    fn default() -> Self {
        Self {
            version: REGISTRY_VERSION,
            projects: Vec::new(),
        }
    }
}

/// JS `registerProject` return (`{...entry, count, registryPath}`).
#[derive(Debug, Clone, PartialEq)]
pub struct RegisterProjectOutcome {
    /// Stored entry.
    pub entry: RegistryEntry,
    /// Project count after the write.
    pub count: usize,
    /// Registry path written.
    pub registry_path: PathBuf,
}

/// JS `unregisterProject` return (`{dir, removed, count, registryPath}`).
#[derive(Debug, Clone, PartialEq)]
pub struct UnregisterProjectOutcome {
    /// Normalised project dir.
    pub dir: String,
    /// Whether an entry was removed.
    pub removed: bool,
    /// Remaining project count.
    pub count: usize,
    /// Registry path consulted.
    pub registry_path: PathBuf,
}

/// JS `getRegistryPath()` against an explicit env map:
/// `CODINGHUB_PROJECTS_FILE`, else `MULTI_CLI_PROJECTS_FILE`, else
/// `~/.config/codinghub/projects.json` (legacy seeding side effect is
/// carried by `codinghub-project`'s registry-path resolution).
pub fn get_registry_path_with_env(env: &HashMap<String, String>) -> PathBuf {
    roster_mod::get_registry_path_with_env(env)
}

/// JS `getRegistryPath()` (process env).
pub fn get_registry_path() -> PathBuf {
    roster_mod::get_registry_path()
}

fn now_time_str(now_ms: i64) -> String {
    // JS nowTimeStr: ISO with 'T' replaced by ' ', first 19 chars.
    millis_to_iso(now_ms).replacen('T', " ", 1)[..19].to_string()
}

/// JS `assertValidProjectDir(dir, opName)` (I-218): fail-closed
/// pre-lock validation — non-empty absolute string without NUL or
/// `[object ` fragments. Message text mirrors the JS TypeError.
pub fn assert_valid_project_dir(
    dir: &str,
    op_name: Option<&str>,
) -> Result<(), codinghub_rpc_types::CoreRpcError> {
    let op = op_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("registry");
    if dir.trim().is_empty() {
        // JS distinguishes non-string vs empty; a &str is always a string.
        return Err(invalid_params(format!("{op}: 项目目录不得为空")));
    }
    if dir.contains('\0') || dir.contains("[object ") {
        let shown: String = dir.chars().take(80).collect();
        return Err(invalid_params(format!(
            "{op}: 项目目录含非法片段: {shown}"
        )));
    }
    if !Path::new(dir.trim()).is_absolute() {
        let shown: String = dir.trim().chars().take(80).collect();
        return Err(invalid_params(format!(
            "{op}: 项目目录必须是绝对路径（收到 {shown}）"
        )));
    }
    Ok(())
}

fn normalize_entry(raw: &Value, now_ms: i64) -> Option<RegistryEntry> {
    let obj = raw.as_object()?;
    let dir_raw = obj.get("dir").and_then(Value::as_str)?;
    let dir_trim = dir_raw.trim();
    if dir_trim.is_empty()
        || dir_trim.contains('\0')
        || dir_trim.contains("[object ")
        || !Path::new(dir_trim).is_absolute()
    {
        return None;
    }
    let dir = resolve_absolute(Path::new(dir_trim))
        .to_string_lossy()
        .to_string();
    let mode = match obj.get("mode").and_then(Value::as_str) {
        Some("S") => Some("S".to_string()),
        Some("M") => Some("M".to_string()),
        _ => None,
    };
    let time = obj
        .get("time")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| now_time_str(now_ms));
    let registered_at = obj
        .get("registeredAt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| millis_to_iso(now_ms));
    let updated_at = obj
        .get("updatedAt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| registered_at.clone());
    Some(RegistryEntry {
        dir,
        mode,
        time,
        registered_at,
        updated_at,
    })
}

/// JS `readRegistry(registryPath)`: missing/corrupt files degrade to
/// an empty v2 registry; entries are normalised and deduplicated by
/// dir (later duplicates win, JS `Map.set` semantics).
pub fn read_registry(registry_path: &Path) -> RegistryData {
    read_registry_at(registry_path, crate::traits::now_ms())
}

/// [`read_registry`] with an explicit clock (JS `Date.now()`).
pub fn read_registry_at(registry_path: &Path, now_ms: i64) -> RegistryData {
    let Ok(text) = std::fs::read_to_string(registry_path) else {
        return RegistryData::default();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return RegistryData::default();
    };
    let mut by_dir: Vec<RegistryEntry> = Vec::new();
    if let Some(list) = value.get("projects").and_then(Value::as_array) {
        for item in list {
            if let Some(entry) = normalize_entry(item, now_ms) {
                if let Some(slot) = by_dir.iter_mut().find(|e| e.dir == entry.dir) {
                    *slot = entry;
                } else {
                    by_dir.push(entry);
                }
            }
        }
    }
    RegistryData {
        version: REGISTRY_VERSION,
        projects: by_dir,
    }
}

fn write_registry_atomic(
    registry_path: &Path,
    data: &RegistryData,
    env: &HashMap<String, String>,
) -> Result<(), codinghub_rpc_types::CoreRpcError> {
    codinghub_project::test_guard::assert_writable_registry(
        registry_path,
        "registry.writeRegistryAtomic",
        Some(env),
    )?;
    let normalized: Vec<Value> = data
        .projects
        .iter()
        .filter_map(|e| serde_json::to_value(e).ok())
        .collect();
    let payload = Value::Object(Map::from_iter([
        ("version".to_string(), Value::from(REGISTRY_VERSION)),
        ("projects".to_string(), Value::Array(normalized)),
    ]));
    let json = serde_json::to_string_pretty(&payload).map_err(|e| {
        crate::error::internal(format!("failed to serialize watchdog registry: {e}"))
    })?;
    atomic_write_0600(registry_path, &format!("{json}\n"))
}

/// Registry-lock holder liveness probe (kill(pid, 0); EPERM counts
/// as alive). Private: only used for stale registry-lock takeover.
fn lock_holder_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    unsafe {
        if libc::kill(pid as libc::pid_t, 0) == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

struct RegistryLockGuard {
    path: PathBuf,
}

impl Drop for RegistryLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn acquire_registry_lock(
    lock_path: &Path,
) -> Result<RegistryLockGuard, codinghub_rpc_types::CoreRpcError> {
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            crate::error::internal(format!(
                "failed to create registry lock directory {}: {e}",
                parent.display()
            ))
        })?;
    }
    let deadline = crate::traits::now_ms() + LOCK_TIMEOUT_MS;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(mut file) => {
                use std::io::Write;
                let _ = writeln!(file, "{}", std::process::id());
                let _ = writeln!(file, "{}", crate::traits::now_ms());
                return Ok(RegistryLockGuard {
                    path: lock_path.to_path_buf(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = (|| -> bool {
                    let Ok(meta) = std::fs::metadata(lock_path) else {
                        return true;
                    };
                    let content =
                        std::fs::read_to_string(lock_path).unwrap_or_default();
                    let holder_pid: i64 = content
                        .lines()
                        .next()
                        .and_then(|l| l.trim().parse().ok())
                        .unwrap_or(0);
                    let age_ms = meta
                        .modified()
                        .ok()
                        .and_then(|m| m.elapsed().ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    (holder_pid > 0 && !lock_holder_alive(holder_pid))
                        || age_ms > LOCK_STALE_MS
                })();
                if stale {
                    let _ = std::fs::remove_file(lock_path);
                    continue;
                }
                if crate::traits::now_ms() >= deadline {
                    return Err(crate::error::internal(format!(
                        "获取注册表锁超时: {}",
                        lock_path.display()
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => {
                return Err(crate::error::internal(format!(
                    "failed to acquire registry lock {}: {e}",
                    lock_path.display()
                )));
            }
        }
    }
}

/// JS `withRegistryLock(fn, registryPath)`.
pub fn with_registry_lock<R, F>(
    registry_path: &Path,
    env: &HashMap<String, String>,
    f: F,
) -> Result<R, codinghub_rpc_types::CoreRpcError>
where
    F: FnOnce(&Path) -> Result<R, codinghub_rpc_types::CoreRpcError>,
{
    codinghub_project::test_guard::assert_writable_registry(
        registry_path,
        "registry.withRegistryLock",
        Some(env),
    )?;
    let lock_path = PathBuf::from(format!("{}.lock", registry_path.display()));
    let _guard = acquire_registry_lock(&lock_path)?;
    f(registry_path)
}

/// JS `registerProject(dir, {mode})`: atomically insert/update one
/// project entry under the registry lock (I-218 validation first).
pub fn register_project(
    dir: &str,
    mode: Option<&str>,
    registry_path: &Path,
    env: &HashMap<String, String>,
    now_ms: i64,
) -> Result<RegisterProjectOutcome, codinghub_rpc_types::CoreRpcError> {
    assert_valid_project_dir(dir, Some("registerProject"))?;
    codinghub_project::test_guard::assert_writable_registry(
        registry_path,
        "registry.registerProject",
        Some(env),
    )?;
    let abs_dir = resolve_absolute(Path::new(dir.trim()));
    let abs_string = abs_dir.to_string_lossy().to_string();
    let mode_sanitized: Option<String> = match mode {
        Some("S") => Some("S".to_string()),
        Some("M") => Some("M".to_string()),
        _ => None,
    };
    let now_iso = millis_to_iso(now_ms);
    let time_value = now_time_str(now_ms);
    with_registry_lock(registry_path, env, |p| {
        let mut data = read_registry_at(p, now_ms);
        let idx = data
            .projects
            .iter()
            .position(|x| resolve_absolute(Path::new(&x.dir)) == abs_dir);
        let existing = idx.map(|i| data.projects[i].clone());
        let entry = RegistryEntry {
            dir: abs_string.clone(),
            mode: mode_sanitized
                .clone()
                .or_else(|| existing.as_ref().and_then(|e| e.mode.clone())),
            time: time_value.clone(),
            registered_at: existing
                .as_ref()
                .map(|e| e.registered_at.clone())
                .unwrap_or_else(|| now_iso.clone()),
            updated_at: now_iso.clone(),
        };
        match idx {
            Some(i) => data.projects[i] = entry.clone(),
            None => data.projects.push(entry.clone()),
        }
        let count = data.projects.len();
        write_registry_atomic(p, &data, env)?;
        Ok(RegisterProjectOutcome {
            entry,
            count,
            registry_path: p.to_path_buf(),
        })
    })
}

/// JS `unregisterProject(dir)`: atomically remove one project entry.
pub fn unregister_project(
    dir: &str,
    registry_path: &Path,
    env: &HashMap<String, String>,
    now_ms: i64,
) -> Result<UnregisterProjectOutcome, codinghub_rpc_types::CoreRpcError> {
    assert_valid_project_dir(dir, Some("unregisterProject"))?;
    codinghub_project::test_guard::assert_writable_registry(
        registry_path,
        "registry.unregisterProject",
        Some(env),
    )?;
    let abs_dir = resolve_absolute(Path::new(dir.trim()));
    let abs_string = abs_dir.to_string_lossy().to_string();
    with_registry_lock(registry_path, env, |p| {
        let mut data = read_registry_at(p, now_ms);
        let before = data.projects.len();
        data.projects
            .retain(|x| resolve_absolute(Path::new(&x.dir)) != abs_dir);
        let removed = data.projects.len() != before;
        let count = data.projects.len();
        if removed || p.exists() {
            write_registry_atomic(p, &data, env)?;
        }
        Ok(UnregisterProjectOutcome {
            dir: abs_string,
            removed,
            count,
            registry_path: p.to_path_buf(),
        })
    })
}

fn missing_root_error() -> codinghub_rpc_types::CoreRpcError {
    // JS watchdog-start/stop print this and exit(3).
    make_error(
        "INVALID_PARAMS",
        "未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）",
        3,
    )
}

fn realpath_or_resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| resolve_absolute(path))
}

fn delegated_lifecycle_result(
    hit: &crate::plugin_watchdog_hook::DelegateWatchdogResult,
    dir: Option<String>,
) -> WatchdogLifecycleResult {
    let mut extra = codinghub_rpc_types::ExtraFields::default();
    extra.insert("delegated".to_string(), Value::Bool(hit.delegated));
    extra.insert("pluginName".to_string(), Value::from(hit.plugin_name.clone()));
    extra.insert(
        "scriptPath".to_string(),
        Value::from(hit.script_path.to_string_lossy().to_string()),
    );
    extra.insert("status".to_string(), Value::from(hit.status));
    if let Some(signal) = &hit.signal {
        extra.insert("signal".to_string(), Value::from(signal.clone()));
    }
    // C1464 §12: plugin-takeover child output surfaces through the
    // formal RPC result, never swallowed.
    if let Some(stdout) = &hit.stdout {
        extra.insert("stdout".to_string(), Value::String(stdout.clone()));
    }
    if let Some(stderr) = &hit.stderr {
        extra.insert("stderr".to_string(), Value::String(stderr.clone()));
    }
    WatchdogLifecycleResult {
        ok: hit.status == 0,
        dir,
        message: Some(format!(
            "watchdog delegated to plugin {}: {}",
            hit.plugin_name,
            hit.script_path.display()
        )),
        extra,
        ..Default::default()
    }
}

fn parse_roster_mode_m(
    root: &Path,
    env: &HashMap<String, String>,
) -> Result<String, codinghub_rpc_types::CoreRpcError> {
    let opts = roster_mod::ParseRosterOptions {
        default_mode: Some("M".to_string()),
        ..Default::default()
    };
    let roster = roster_mod::parse_roster_with_options_with_env(root, &opts, env)
        .map_err(|e| crate::error::internal(format!("parseRoster 失败: {e}")))?;
    let mode = roster.mode_or("M");
    if mode != "M" && mode != "S" {
        return Err(make_error(
            "INVALID_PARAMS",
            format!("不支持的项目模式：{mode}"),
            3,
        ));
    }
    Ok(mode)
}

/// JS `watchdog-start.mjs` core (without the CLI `assertNotInSubcli`
/// pre-check, which the RPC gate enforces): delegate first, resolve +
/// realpath the root, register with the roster mode, run the initial
/// tick unless suppressed. `tick_fn` receives the resolved root and
/// reports whether the initial tick was attempted (the JS
/// `spawnSync(... --tick ...)` result is ignored there too).
pub fn watchdog_start(
    raw_root: Option<&Path>,
    registry_path: &Path,
    env: &HashMap<String, String>,
    now_ms: i64,
    tick_fn: Option<&dyn Fn(&Path) -> bool>,
) -> Result<WatchdogLifecycleResult, codinghub_rpc_types::CoreRpcError> {
    let delegate_args: Vec<String> = match raw_root {
        Some(r) => vec!["--project-root".to_string(), r.to_string_lossy().to_string()],
        None => Vec::new(),
    };
    if let Some(hit) = delegate_watchdog_if_overridden(
        Some("start"),
        &delegate_args,
        &DelegateOptions {
            env: Some(env.clone()),
            cwd: None,
        },
    ) {
        return Ok(delegated_lifecycle_result(
            &hit,
            raw_root.map(|r| r.to_string_lossy().to_string()),
        ));
    }
    let Some(raw_root) = raw_root.filter(|r| r.exists()) else {
        return Err(missing_root_error());
    };
    let root = realpath_or_resolved(raw_root);
    let mode = parse_roster_mode_m(&root, env)?;
    let root_string = root.to_string_lossy().to_string();
    let existed = read_registry_at(registry_path, now_ms)
        .projects
        .iter()
        .any(|p| p.dir == root_string);
    let outcome = register_project(&root_string, Some(&mode), registry_path, env, now_ms)?;
    let entry = &outcome.entry;
    let no_initial_tick = env
        .get("WATCHDOG_START_NO_INITIAL_TICK")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    let mut initial_tick_ran = false;
    if !no_initial_tick && let Some(tick) = tick_fn {
        initial_tick_ran = tick(&root);
    }
    let entry_mode = entry.mode.clone().unwrap_or_else(|| mode.clone());
    let message = if !existed {
        format!(
            "✓ watchdog（mode={entry_mode}）已写入总台记录表并完成首轮巡检：{}（time={}）",
            entry.dir, entry.time
        )
    } else {
        format!(
            "✓ {}（mode={entry_mode}）已在总台记录表中（登记于 {}）——已刷新即时巡检",
            entry.dir, entry.time
        )
    };
    Ok(WatchdogLifecycleResult {
        ok: true,
        dir: Some(entry.dir.clone()),
        mode: Some(entry_mode),
        existed: Some(existed),
        time: Some(entry.time.clone()),
        initial_tick_ran: Some(initial_tick_ran),
        message: Some(message),
        ..Default::default()
    })
}

fn cleanup_legacy_systemd_timers(root: &Path, env: &HashMap<String, String>) {
    // JS兼容清理旧版可能残留的 per-project systemd user timer.
    let hash_input = root.to_string_lossy().to_string();
    let mut hasher = Sha256::new();
    hasher.update(hash_input.as_bytes());
    let digest = hasher.finalize();
    let hash: String = digest[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        .chars()
        .take(8)
        .collect();
    let home = codinghub_project::test_guard::home_dir_path(Some(env));
    let udir = home.join(".config").join("systemd").join("user");
    for prefix in ["codinghub-watchdog", "multi-cli-watchdog"] {
        let name = format!("{prefix}-{hash}");
        let unit_paths = [
            udir.join(format!("{name}.service")),
            udir.join(format!("{name}.timer")),
        ];
        if unit_paths.iter().any(|p| p.exists()) {
            let _ = Command::new("systemctl")
                .args(["--user", "disable", "--now", &format!("{name}.timer")])
                .output();
            for p in &unit_paths {
                let _ = std::fs::remove_file(p);
            }
            let _ = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .output();
        }
    }
}

fn mark_ledger_stopped(root: &Path) {
    // JS将 M（work/status/watchdog.md）与 S（work/runtime/watchdog.md）
    // 账本标记为 state: stopped（tmp + rename，失败忽略）。
    use regex::Regex;
    let re = Regex::new(r"(?m)^state:\s*\w+").expect("static pattern");
    for rel in ["work/status/watchdog.md", "work/runtime/watchdog.md"] {
        let path = root.join(rel);
        if !path.exists() {
            continue;
        }
        let Ok(original) = std::fs::read_to_string(&path) else {
            continue;
        };
        let txt = re.replace(&original, "state: stopped").to_string();
        let tmp = PathBuf::from(format!(
            "{}.tmp-{}",
            path.display(),
            std::process::id()
        ));
        if std::fs::write(&tmp, &txt).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// JS `watchdog-stop.mjs` core: delegate first, unregister from the
/// registry, clean legacy systemd timers, mark both ledger locations
/// `state: stopped`. Idempotent.
pub fn watchdog_stop(
    raw_root: Option<&Path>,
    registry_path: &Path,
    env: &HashMap<String, String>,
    now_ms: i64,
) -> Result<WatchdogLifecycleResult, codinghub_rpc_types::CoreRpcError> {
    let delegate_args: Vec<String> = match raw_root {
        Some(r) => vec!["--project-root".to_string(), r.to_string_lossy().to_string()],
        None => Vec::new(),
    };
    if let Some(hit) = delegate_watchdog_if_overridden(
        Some("stop"),
        &delegate_args,
        &DelegateOptions {
            env: Some(env.clone()),
            cwd: None,
        },
    ) {
        return Ok(delegated_lifecycle_result(
            &hit,
            raw_root.map(|r| r.to_string_lossy().to_string()),
        ));
    }
    let Some(raw_root) = raw_root.filter(|r| r.exists()) else {
        return Err(missing_root_error());
    };
    let root = realpath_or_resolved(raw_root);
    let root_string = root.to_string_lossy().to_string();
    let reg = unregister_project(&root_string, registry_path, env, now_ms)?;
    cleanup_legacy_systemd_timers(&root, env);
    mark_ledger_stopped(&root);
    let message = if reg.removed {
        format!(
            "✓ 已关闭 watchdog 并从总台记录表删除条目：{root_string}（剩余在管项目 {} 个；watchdog.md 已标 state: stopped）",
            reg.count
        )
    } else {
        format!(
            "✓ {root_string} 已不在总台记录表中（幂等确认，剩余在管项目 {} 个；watchdog.md 已标 state: stopped）",
            reg.count
        )
    };
    Ok(WatchdogLifecycleResult {
        ok: true,
        dir: Some(root_string),
        removed: Some(reg.removed),
        count: Some(reg.count as i64),
        message: Some(message),
        ..Default::default()
    })
}
