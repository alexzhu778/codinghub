//! Neutral watchdog plugin-takeover hook — 1:1 port of
//! `scripts/plugin-watchdog-hook.mjs` (209 lines).
//!
//! Only recognises `plugin-api-v1` + `plugins.conf` +
//! `overrides.watchdog`. Shared by the watchdog CLI entry points
//! (`watchdog` tick / `watchdog-start` / `watchdog-stop` in JS).
//!
//! JS → Rust mapping:
//! - `resolvePluginsDir(env)` → [`resolve_plugins_dir`] (thin shell,
//!   `None` = process env) / [`resolve_plugins_dir_with_env`]
//! - `resolvePluginsConfPath(env)` → [`resolve_plugins_conf_path`] /
//!   [`resolve_plugins_conf_path_with_env`]
//! - `parseEnabledPluginSwitches(confText)` →
//!   [`parse_enabled_plugin_switches`] (returns a `HashSet`, JS `Set`)
//! - `resolveWatchdogOverride(env)` → [`resolve_watchdog_override`] /
//!   [`resolve_watchdog_override_with_env`]
//! - `delegateWatchdogIfOverridden(subcommand, args, opts)` →
//!   [`delegate_watchdog_if_overridden`]
//! - `isLocalSeatInRoster(root, member)` →
//!   [`is_local_seat_in_roster`] (typed roster member) and
//!   [`is_local_seat_in_roster_value`] (raw JS-shaped member object,
//!   including the `member.runtime == undefined/null` roster-file
//!   fallback with the exact header/cell scan)

use crate::traits::resolve_absolute;
use codinghub_project::roster as roster_mod;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// JS `PLUGIN_API_VERSION`.
pub const PLUGIN_API_VERSION: &str = "plugin-api-v1";

fn env_value(env: &HashMap<String, String>, key: &str) -> String {
    env.get(key).cloned().unwrap_or_default()
}

fn effective_env(env: Option<&HashMap<String, String>>) -> HashMap<String, String> {
    match env {
        Some(map) => map.clone(),
        None => codinghub_project::test_guard::process_env(),
    }
}

/// Explicit-env core: JS `resolvePluginsDir(env)` against the given map
/// only. `CODINGHUB_PLUGINS_DIR` (trimmed non-empty, resolved) wins;
/// else `<XDG_CONFIG_HOME or ~/.config>/codinghub/plugins`.
pub fn resolve_plugins_dir_with_env(env: &HashMap<String, String>) -> PathBuf {
    let explicit = env_value(env, "CODINGHUB_PLUGINS_DIR").trim().to_string();
    if !explicit.is_empty() {
        return resolve_absolute(Path::new(&explicit));
    }
    let xdg = env_value(env, "XDG_CONFIG_HOME").trim().to_string();
    let base = if !xdg.is_empty() {
        resolve_absolute(Path::new(&xdg))
    } else {
        codinghub_project::test_guard::home_dir_path(Some(env)).join(".config")
    };
    base.join("codinghub").join("plugins")
}

/// JS `resolvePluginsDir(env = process.env)` (thin shell; `None` reads
/// the process environment).
pub fn resolve_plugins_dir(env: Option<&HashMap<String, String>>) -> PathBuf {
    match env {
        Some(map) => resolve_plugins_dir_with_env(map),
        None => resolve_plugins_dir_with_env(&codinghub_project::test_guard::process_env()),
    }
}

/// Explicit-env core: JS `resolvePluginsConfPath(env)`.
pub fn resolve_plugins_conf_path_with_env(env: &HashMap<String, String>) -> PathBuf {
    let explicit = env_value(env, "CODINGHUB_PLUGINS_CONF").trim().to_string();
    if !explicit.is_empty() {
        return resolve_absolute(Path::new(&explicit));
    }
    resolve_plugins_dir_with_env(env).join("plugins.conf")
}

/// JS `resolvePluginsConfPath(env = process.env)` (thin shell).
pub fn resolve_plugins_conf_path(env: Option<&HashMap<String, String>>) -> PathBuf {
    match env {
        Some(map) => resolve_plugins_conf_path_with_env(map),
        None => resolve_plugins_conf_path_with_env(&codinghub_project::test_guard::process_env()),
    }
}

fn plugin_name_matches(name: &str) -> bool {
    // JS PLUGIN_NAME_RE = /^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$/
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    let total = name.chars().count();
    total <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

fn plugin_switch_key_matches(key: &str) -> bool {
    // JS PLUGIN_SWITCH_KEY_RE = /^plugin_[A-Za-z0-9][A-Za-z0-9_-]*$/
    let Some(rest) = key.strip_prefix("plugin_") else {
        return false;
    };
    let mut chars = rest.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    rest.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// JS `parseEnabledPluginSwitches(confText)`: line-by-line
/// `key=value` scan; `#` comments and malformed lines skipped;
/// `1`/`true` (case-insensitive) enables, `0`/`false` disables
/// (removing an earlier enable), other values are ignored.
pub fn parse_enabled_plugin_switches(conf_text: Option<&str>) -> HashSet<String> {
    let mut enabled: HashSet<String> = HashSet::new();
    for raw_line in conf_text.unwrap_or_default().split('\n') {
        // JS splits on /\r?\n/ and trims each line.
        let line = raw_line.trim().trim_end_matches('\r');
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(eq) = line.find('=') else {
            continue;
        };
        if eq == 0 {
            continue;
        }
        let key = line[..eq].trim();
        let val = line[eq + 1..].trim();
        if !plugin_switch_key_matches(key) {
            continue;
        }
        if val == "1" || val.eq_ignore_ascii_case("true") {
            enabled.insert(key.to_string());
        } else if val == "0" || val.eq_ignore_ascii_case("false") {
            enabled.remove(key);
        }
    }
    enabled
}

/// JS `resolveWatchdogOverride` hit (`{pluginName, pluginDir, scriptPath}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchdogOverride {
    /// Plugin name (manifest `name` when valid, else directory name).
    pub plugin_name: String,
    /// Real plugin root directory.
    pub plugin_dir: PathBuf,
    /// Real target script path.
    pub script_path: PathBuf,
}

/// Explicit-env core: JS `resolveWatchdogOverride(env)` against the
/// given map only. Scans enabled `plugin-api-v1` plugins for an
/// `overrides.watchdog` target, with the target realpath strictly
/// inside the plugin real directory (path-traversal guard).
pub fn resolve_watchdog_override_with_env(
    env: &HashMap<String, String>,
) -> Option<WatchdogOverride> {
    if env_value(env, "CODINGHUB_BYPASS_PLUGIN_OVERRIDE") == "1" {
        return None;
    }
    let plugins_dir = resolve_plugins_dir_with_env(env);
    let conf_path = resolve_plugins_conf_path_with_env(env);
    let conf_text = std::fs::read_to_string(&conf_path).ok()?;
    let enabled_switches = parse_enabled_plugin_switches(Some(&conf_text));
    if enabled_switches.is_empty() {
        return None;
    }
    let entries = std::fs::read_dir(&plugins_dir).ok()?;
    let mut sorted_names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() || ft.is_symlink() {
            sorted_names.push(entry.file_name().to_string_lossy().to_string());
        }
    }
    sorted_names.sort();

    for dir_name in &sorted_names {
        if !plugin_name_matches(dir_name) {
            continue;
        }
        let config_dir = plugins_dir.join(dir_name);
        let manifest_path = config_dir.join("plugin.json");
        if !manifest_path.exists() {
            continue;
        }
        let manifest_real = match std::fs::canonicalize(&manifest_path) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let manifest_text = match std::fs::read_to_string(&manifest_real) {
            Ok(t) => t,
            Err(_) => continue,
        };
        let manifest: Value = match serde_json::from_str(&manifest_text) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(obj) = manifest.as_object() else {
            continue;
        };
        if obj.get("apiVersion").and_then(Value::as_str) != Some(PLUGIN_API_VERSION) {
            continue;
        }
        let plugin_name = match obj.get("name").and_then(Value::as_str) {
            Some(raw) if plugin_name_matches(raw.trim()) => raw.trim().to_string(),
            _ => dir_name.clone(),
        };
        let switch_key = obj
            .get("switchKey")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let is_enabled = if !switch_key.is_empty() {
            plugin_switch_key_matches(&switch_key) && enabled_switches.contains(&switch_key)
        } else {
            enabled_switches.contains(&format!("plugin_{dir_name}"))
                || enabled_switches.contains(&format!("plugin_{plugin_name}"))
        };
        if !is_enabled {
            continue;
        }
        let overrides = obj.get("overrides").filter(|v| v.is_object());
        let raw_target = overrides
            .and_then(|o| o.get("watchdog"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if raw_target.is_empty() {
            continue;
        }
        // pluginRoot = realpath(join(manifestReal, '..'))
        let Some(plugin_root_parent) = manifest_real.parent() else {
            continue;
        };
        let plugin_root = match std::fs::canonicalize(plugin_root_parent) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let candidate = if Path::new(&raw_target).is_absolute() {
            resolve_absolute(Path::new(&raw_target))
        } else {
            resolve_absolute(&plugin_root.join(&raw_target))
        };
        if !candidate.exists() {
            continue;
        }
        let real_target = match std::fs::canonicalize(&candidate) {
            Ok(p) => p,
            Err(_) => continue,
        };
        // JS: rel = relative(pluginRoot, realTarget); skip when empty,
        // absolute, or containing a '..' segment.
        let Ok(rel) = real_target.strip_prefix(&plugin_root) else {
            continue;
        };
        if rel.as_os_str().is_empty()
            || rel
                .components()
                .any(|c| c.as_os_str().to_string_lossy() == "..")
        {
            continue;
        }
        return Some(WatchdogOverride {
            plugin_name,
            plugin_dir: plugin_root,
            script_path: real_target,
        });
    }
    None
}

/// JS `resolveWatchdogOverride(env = process.env)` (thin shell;
/// `None` reads the process environment, `Some(map)` uses that map only).
pub fn resolve_watchdog_override(env: Option<&HashMap<String, String>>) -> Option<WatchdogOverride> {
    match env {
        Some(map) => resolve_watchdog_override_with_env(map),
        None => {
            resolve_watchdog_override_with_env(&codinghub_project::test_guard::process_env())
        }
    }
}

/// Options for [`delegate_watchdog_if_overridden`] (JS `opts`).
#[derive(Debug, Clone, Default)]
pub struct DelegateOptions {
    /// Environment map for override resolution and the child process.
    /// `None` reads the process environment.
    pub env: Option<HashMap<String, String>>,
    /// Child working directory (JS default: process cwd).
    pub cwd: Option<PathBuf>,
}

/// JS `delegateWatchdogIfOverridden` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateWatchdogResult {
    /// Always `true` when a delegation happened.
    pub delegated: bool,
    /// Plugin name that took over.
    pub plugin_name: String,
    /// Delegated script path.
    pub script_path: PathBuf,
    /// Child exit status (1 when the child produced no numeric status).
    pub status: i32,
    /// Terminating signal name, when the child was signalled.
    pub signal: Option<String>,
    /// Captured stdout (JS `encoding` default when no `stdio:'inherit'`
    /// override is in play; this port captures).
    pub stdout: Option<String>,
    /// Captured stderr.
    pub stderr: Option<String>,
}

pub fn delegate_watchdog_if_overridden(
    subcommand: Option<&str>,
    args: &[String],
    opts: &DelegateOptions,
) -> Option<DelegateWatchdogResult> {
    let env = effective_env(opts.env.as_ref());
    let hit = resolve_watchdog_override_with_env(&env)?;
    let ext = hit.script_path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if matches!(ext.as_str(), "mjs" | "js" | "cjs") {
        return Some(DelegateWatchdogResult {
            delegated: true,
            plugin_name: hit.plugin_name,
            script_path: hit.script_path,
            status: 2,
            signal: None,
            stdout: None,
            stderr: Some(format!("unsupported Node watchdog override (.{ext})")),
        });
    }
    let mut command = Command::new(&hit.script_path);
    if let Some(sub) = subcommand
        && !sub.is_empty()
    {
        command.arg(sub);
    }
    for arg in args {
        command.arg(arg);
    }
    if let Some(cwd) = &opts.cwd {
        command.current_dir(cwd);
    }
    // JS spawnSync `env` semantics: the given map replaces the child
    // environment wholesale (never merged with the parent's), so no
    // parent-process variable can leak into the plugin child.
    command.env_clear();
    command.envs(env.iter());
    let output = command.output().ok();
    let (status, signal, stdout, stderr) = match &output {
        Some(out) => {
            let (status, signal) = match out.status.code() {
                Some(code) => (code, None),
                None => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::process::ExitStatusExt;
                        match out.status.signal() {
                            Some(sig) => (
                                1,
                                Some(signal_name(sig).to_string()),
                            ),
                            None => (1, None),
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        (1, None)
                    }
                }
            };
            (
                status,
                signal,
                Some(String::from_utf8_lossy(&out.stdout).to_string()),
                Some(String::from_utf8_lossy(&out.stderr).to_string()),
            )
        }
        None => (1, None, None, None),
    };
    Some(DelegateWatchdogResult {
        delegated: true,
        plugin_name: hit.plugin_name,
        script_path: hit.script_path,
        status,
        signal,
        stdout,
        stderr,
    })
}

#[cfg(unix)]
fn signal_name(sig: i32) -> &'static str {
    match sig {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        15 => "SIGTERM",
        _ => "SIGUNKNOWN",
    }
}

/// JS `readSeatRuntimeFromRosterFile(root, seatName)`: scan
/// `<root>/ledger/roster.md` for the first `运行归属`/`runtime` column
/// header paired with a `名字`/`职位` column, then return the matching
/// row's runtime cell (empty reads as `"local"`). `None` when the file
/// or header/row is absent.
pub fn read_seat_runtime_from_roster_file(root: &Path, seat_name: &str) -> Option<String> {
    if root.as_os_str().is_empty() || seat_name.is_empty() {
        return None;
    }
    let roster_path = root.join("ledger").join("roster.md");
    let text = std::fs::read_to_string(roster_path).ok()?;
    let mut name_idx: Option<usize> = None;
    let mut runtime_idx: Option<usize> = None;
    for raw_line in text.split('\n') {
        let line = raw_line.trim().trim_end_matches('\r').trim();
        if !line.starts_with('|') {
            continue;
        }
        let inner = line.strip_prefix('|').unwrap_or(line);
        let stripped = inner.strip_suffix('|').unwrap_or(inner);
        let cells: Vec<String> = stripped
            .split('|')
            .map(|c| c.trim().to_string())
            .collect();
        if cells.is_empty()
            || cells
                .iter()
                .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-') || c.is_empty())
        {
            continue;
        }
        if name_idx.is_none() && runtime_idx.is_none() {
            let r_idx = cells
                .iter()
                .position(|c| c == "运行归属" || c.eq_ignore_ascii_case("runtime"));
            let n_idx = cells.iter().position(|c| c == "名字" || c == "职位");
            if let (Some(n), Some(r)) = (n_idx, r_idx) {
                name_idx = Some(n);
                runtime_idx = Some(r);
            }
            continue;
        }
        let (Some(n_idx), Some(r_idx)) = (name_idx, runtime_idx) else {
            continue;
        };
        if cells.get(n_idx).map(String::as_str) == Some(seat_name) {
            let val = cells.get(r_idx).map(|s| s.trim().to_string()).unwrap_or_default();
            return Some(if val.is_empty() { "local".to_string() } else { val });
        }
    }
    None
}

fn runtime_is_local(rt: &str) -> bool {
    let norm = rt.trim().to_lowercase();
    norm.is_empty() || norm == "—" || norm == "-" || norm == "local"
}

/// JS `isLocalSeatInRoster(root, member)` on a raw JS-shaped member
/// object: `member.runtime` undefined/null falls back to the roster
/// file's `运行归属` column; a missing runtime everywhere reads local;
/// empty/`—`/`-`/`local` (case-insensitive) is local, anything else is
/// not.
pub fn is_local_seat_in_roster_value(root: &Path, member: Option<&Value>) -> bool {
    let Some(member) = member else {
        return false;
    };
    let rt_value = member.get("runtime");
    let rt: Option<String> = match rt_value {
        None | Some(Value::Null) => {
            let seat_name = member
                .get("name")
                .or_else(|| member.get("role"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            read_seat_runtime_from_roster_file(root, &seat_name)
        }
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(crate::traits::js_to_string(other)),
    };
    match rt {
        None => true,
        Some(rt) => runtime_is_local(&rt),
    }
}

/// JS `isLocalSeatInRoster(root, member)` on a typed roster member
/// (from `codinghub_project::roster`). The project roster normalises
/// the runtime column to `"local"` for empty/`—`/`-` cells at parse
/// time, so the typed runtime drives the same verdict; an empty typed
/// runtime (synthetic members) reads local, exactly like the JS
/// defined-empty case.
pub fn is_local_seat_in_roster(
    _root: &Path,
    member: Option<&roster_mod::RosterMember>,
) -> bool {
    let Some(member) = member else {
        return false;
    };
    if member.runtime.is_empty() {
        return true;
    }
    runtime_is_local(&member.runtime)
}
