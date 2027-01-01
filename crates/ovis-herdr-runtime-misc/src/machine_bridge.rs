//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/machine-bridge.ts`.
//!
//! Lists non-temporary remote machines from `machine.list` (attaching [`LogoutWarning`] when the
//! remote core is `>= 0.1.21`), builds the isolated child environment and entry command for a
//! per-machine bridge server, and orchestrates bridge startup/shutdown through an injectable
//! launcher trait.

use std::path::Path;

use indexmap::IndexMap;
use ovis_agent_rules::entries::{entry_command, EntryName};
use ovis_approvals_ext::types::meets_min_version;
use ovis_herdr_adapter_core::HcError;
use ovis_herdr_core_proto::{logout_warning, LogoutWarning, Platform};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::RuntimeMiscError;

/// Minimum remote `herdr-core` version that reports `keeps_running_after_logout`.
pub const LOGOUT_WARNING_MIN_VERSION: &str = "0.1.21";

/// Maximum time to wait for a machine bridge child to announce readiness (30 seconds).
pub const READY_MS: u64 = 30_000;

/// Maximum time to wait after closing stdin before force-killing a machine bridge (3 seconds).
pub const STOP_MS: u64 = 3_000;

/// Another machine reached by this PC's `herdr-core` (`hc machine add`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HcMachine {
    /// Permanent core ID of the remote machine (preserved across renames).
    pub id: String,
    /// Human-readable machine name (`<name>/t3`).
    pub name: String,
    /// Whether `state == "connected"`.
    pub connected: bool,
    /// Reason when not connected (or explicit `why` from `machine.list`).
    pub why: Option<String>,
    /// Logout linger warning when remote `version >= 0.1.21` and `keeps_running_after_logout` is `false`.
    #[serde(rename = "logoutWarning", skip_serializing_if = "Option::is_none")]
    pub logout_warning: Option<LogoutWarning>,
}

/// RPC client abstraction for [`list_hc_machines`].
pub trait MachineListClient {
    /// Calls `machine.list` and returns the raw JSON result (`{ "machines": [...] }`).
    fn machine_list(&self) -> Result<Value, HcError>;
}

/// Parses a `machine.list` JSON result into [`HcMachine`] entries (`listHcMachines`).
///
/// Temporary machines (`temporary === true`) are omitted.
#[must_use]
pub fn parse_hc_machines(listed: &Value) -> Vec<HcMachine> {
    let Some(machines) = listed.get("machines").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in machines {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("temporary").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let state = obj.get("state").and_then(Value::as_str).unwrap_or("");
        let version = obj.get("version").and_then(Value::as_str).unwrap_or("");
        let connected = state == "connected";
        let why = match obj.get("why").and_then(Value::as_str) {
            Some(reason) => Some(reason.to_owned()),
            None => {
                if connected {
                    None
                } else {
                    Some(state.to_owned())
                }
            }
        };
        let warning = if meets_min_version(version, LOGOUT_WARNING_MIN_VERSION) {
            logout_warning(obj)
        } else {
            None
        };
        out.push(HcMachine {
            id,
            name,
            connected,
            why,
            logout_warning: warning,
        });
    }
    out
}

/// Calls `machine.list` on `hc` and converts the result into [`HcMachine`] entries.
pub fn list_hc_machines(hc: &dyn MachineListClient) -> Result<Vec<HcMachine>, HcError> {
    let listed = hc.machine_list()?;
    Ok(parse_hc_machines(&listed))
}

/// Loopback HTTP endpoint exposed by a running machine bridge server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineBridgeEndpoint {
    pub url: String,
    pub token: String,
}

/// Launch specification passed to [`MachineBridgeLauncher::spawn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineBridgeLaunchSpec {
    pub argv: [String; 2],
    pub cwd: String,
    pub env: IndexMap<String, String>,
    pub state_dir: String,
    pub home_dir: String,
    pub ready_timeout_ms: u64,
    pub stop_timeout_ms: u64,
}

/// Outcome returned by [`MachineBridgeLauncher::spawn`] once the child signals readiness or fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineBridgeSpawnOutcome {
    /// Child sent `{ type: "ready", port, token }`.
    Ready { port: u16, token: String },
    /// Child exited before announcing readiness.
    ExitedBeforeReady { code: Option<i32> },
    /// Child did not announce readiness within `READY_MS`.
    TimedOut,
    /// Caller aborted startup before the child answered.
    Aborted,
}

/// Injectable process launcher for [`start_machine_bridge`].
pub trait MachineBridgeLauncher {
    /// Spawns the machine bridge process using `spec`.
    fn spawn(
        &mut self,
        spec: &MachineBridgeLaunchSpec,
    ) -> Result<MachineBridgeSpawnOutcome, RuntimeMiscError>;

    /// Requests graceful shutdown (closing stdin, killing after `STOP_MS`).
    fn stop(&mut self) -> Result<(), RuntimeMiscError>;

    /// Immediately force-kills the child (used when startup fails/aborts).
    fn force_kill(&mut self) -> Result<(), RuntimeMiscError>;
}

/// Running machine bridge handle returned by [`start_machine_bridge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineBridge {
    pub endpoint: MachineBridgeEndpoint,
    pub spec: MachineBridgeLaunchSpec,
}

fn is_core_env_key(key: &str) -> bool {
    key.starts_with("HC_")
        || matches!(
            key,
            "HOME"
                | "USERPROFILE"
                | "APPDATA"
                | "LOCALAPPDATA"
                | "XDG_RUNTIME_DIR"
                | "XDG_CONFIG_HOME"
                | "XDG_STATE_HOME"
        )
}

fn is_program_env_key(key: &str) -> bool {
    key.starts_with("LC_")
        || matches!(
            key,
            "PATH"
                | "PATHEXT"
                | "LANG"
                | "TMPDIR"
                | "TEMP"
                | "TMP"
                | "SystemRoot"
                | "SYSTEMROOT"
                | "WINDIR"
                | "ComSpec"
                | "COMSPEC"
        )
}

fn pick_env(
    host_env: &IndexMap<String, String>,
    predicate: fn(&str) -> bool,
) -> IndexMap<String, String> {
    let mut out = IndexMap::new();
    for (k, v) in host_env {
        if predicate(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// Builds the isolated environment for a remote machine's bridge server (`startMachineBridge`).
pub fn build_machine_bridge_env(
    machine_id: &str,
    machine_name: &str,
    state_dir: &str,
    hc_bin: &str,
    host_env: &IndexMap<String, String>,
    platform: Platform,
) -> Result<(String, String, IndexMap<String, String>), RuntimeMiscError> {
    let dir = join_path(state_dir, &["hc-machines", machine_id], platform);
    let home = join_path(&dir, &["home"], platform);
    let core_env = pick_env(host_env, is_core_env_key);
    let core_env_json = serde_json::to_string(&core_env)?;

    let mut env = pick_env(host_env, is_program_env_key);
    env.insert("HOME".to_owned(), home.clone());
    if platform == Platform::Win32 {
        env.insert("USERPROFILE".to_owned(), home.clone());
    }
    env.insert("OVIS_RUNTIME".to_owned(), "herdr-core".to_owned());
    env.insert("OVIS_HC_MACHINE".to_owned(), machine_name.to_owned());
    env.insert("OVIS_HC_MACHINE_ID".to_owned(), machine_id.to_owned());
    env.insert("OVIS_HC_MACHINE_STATE".to_owned(), dir.clone());
    env.insert("OVIS_HC_BIN".to_owned(), hc_bin.to_owned());
    env.insert("OVIS_HC_ENV".to_owned(), core_env_json);

    Ok((dir, home, env))
}

/// Builds the entry command `[exec_path, target]` for the `machine` entry point.
#[must_use]
pub fn build_machine_bridge_command(exec_path: &str, root: &str, compiled: bool) -> [String; 2] {
    entry_command(EntryName::Machine, exec_path, root, compiled)
}

/// Creates `<state_dir>/hc-machines/<machine.id>/home` (`0o700` on Unix) and launches the
/// machine bridge server via `launcher` (`startMachineBridge`).
#[allow(clippy::too_many_arguments)]
pub fn start_machine_bridge(
    machine_id: &str,
    machine_name: &str,
    state_dir: &str,
    hc_bin: &str,
    host_env: &IndexMap<String, String>,
    platform: Platform,
    exec_path: &str,
    root: &str,
    compiled: bool,
    aborted: bool,
    launcher: &mut dyn MachineBridgeLauncher,
) -> Result<MachineBridge, RuntimeMiscError> {
    let (dir, home, env) = build_machine_bridge_env(
        machine_id,
        machine_name,
        state_dir,
        hc_bin,
        host_env,
        platform,
    )?;
    create_dir_700(Path::new(&home))?;

    let spec = MachineBridgeLaunchSpec {
        argv: build_machine_bridge_command(exec_path, root, compiled),
        cwd: root.to_owned(),
        env,
        state_dir: dir,
        home_dir: home,
        ready_timeout_ms: READY_MS,
        stop_timeout_ms: STOP_MS,
    };

    if aborted {
        return Err(RuntimeMiscError::BridgeStartFailed(format!(
            "The server for {machine_name} was stopped before it answered"
        )));
    }

    match launcher.spawn(&spec)? {
        MachineBridgeSpawnOutcome::Ready { port, token } => Ok(MachineBridge {
            endpoint: MachineBridgeEndpoint {
                url: format!("http://127.0.0.1:{port}"),
                token,
            },
            spec,
        }),
        MachineBridgeSpawnOutcome::ExitedBeforeReady { code } => {
            let _ = launcher.force_kill();
            let code_str = code.map_or_else(|| "null".to_owned(), |c| c.to_string());
            Err(RuntimeMiscError::BridgeStartFailed(format!(
                "The server for {machine_name} stopped before it answered (exit {code_str})"
            )))
        }
        MachineBridgeSpawnOutcome::TimedOut => {
            let _ = launcher.force_kill();
            Err(RuntimeMiscError::BridgeStartFailed(format!(
                "The server for {machine_name} did not start within {}s",
                READY_MS / 1000
            )))
        }
        MachineBridgeSpawnOutcome::Aborted => {
            let _ = launcher.force_kill();
            Err(RuntimeMiscError::BridgeStartFailed(format!(
                "The server for {machine_name} was stopped before it answered"
            )))
        }
    }
}

fn join_path(base: &str, parts: &[&str], platform: Platform) -> String {
    let sep = if platform == Platform::Win32 {
        '\\'
    } else {
        '/'
    };
    let mut out = base.trim_end_matches(['/', '\\']).to_owned();
    for part in parts {
        if !out.is_empty() {
            out.push(sep);
        }
        out.push_str(part.trim_matches(['/', '\\']));
    }
    out
}

fn create_dir_700(path: &Path) -> Result<(), std::io::Error> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
