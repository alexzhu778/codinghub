//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/runtime-choice.ts`.
//!
//! Detects installed/running `herdr` TUI and `herdr-core` traces from the filesystem without
//! spawning any core, selects the active runtime (`choose_runtime`), computes switch locks
//! (`runtime_lock`), and exposes the Settings runtime-switching service (`RuntimeService`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use indexmap::IndexSet;
use ovis_herdr_core_proto::{core_socket, CoreSocketOptions, Platform};
use ovis_herdr_env::discovery::{FoundHc, HerdrCoreFacts};
use ovis_workspace_readers::shell_agent::which_in_path;
use serde::{Deserialize, Serialize};

use crate::error::RuntimeMiscError;
use crate::runtime_file::{
    read_saved_runtime, runtime_file, save_runtime, RuntimeName, SavedRuntime,
};
use crate::terminal_env::{current_platform, EnvMap};

/// Origin of the active runtime selection (`RuntimeSource`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSource {
    Env,
    Saved,
    Detected,
}

/// Reason why Settings cannot switch runtimes (`RuntimeLock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeLock {
    Desktop,
    Env,
    Unmanaged,
    Platform,
}

/// Filesystem traces of `herdr` TUI and `herdr-core` on the host (`RuntimeTraces`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeTraces {
    #[serde(rename = "tuiInstalled")]
    pub tui_installed: bool,
    #[serde(rename = "tuiRunning")]
    pub tui_running: bool,
    #[serde(rename = "appInstalled")]
    pub app_installed: bool,
    #[serde(rename = "coreRunning")]
    pub core_running: bool,
}

/// Options for [`runtime_traces`].
#[derive(Debug, Clone)]
pub struct TraceOptions {
    pub env: EnvMap,
    pub home: String,
    pub platform: Platform,
    /// Optional explicit Node platform string (e.g. `"freebsd"`) for unsupported-OS checks.
    pub platform_name: Option<String>,
    pub system_app_dirs: Option<Vec<String>>,
}

impl Default for TraceOptions {
    fn default() -> Self {
        Self {
            env: EnvMap::new(),
            home: String::new(),
            platform: current_platform(),
            platform_name: None,
            system_app_dirs: None,
        }
    }
}

/// Reads host traces of `herdr` TUI and `herdr-core` purely from filesystem checks
/// (`runtimeTraces`).
#[must_use]
pub fn runtime_traces(options: &TraceOptions) -> RuntimeTraces {
    let env = &options.env;
    let platform = options.platform;
    let home = &options.home;
    let exe = if platform == Platform::Win32 {
        ".exe"
    } else {
        ""
    };

    let config = env
        .get("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| join_p(home, &[".config"]));
    let app_data = env
        .get("APPDATA")
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| join_p(home, &["AppData", "Roaming"]));

    let config_herdr_dir = herdr_config_dir(env, platform, home);
    let default_herdr_dir = if platform == Platform::Win32 {
        join_p(&app_data, &["herdr"])
    } else {
        join_p(home, &[".config", "herdr"])
    };
    let mut herdr_dirs = IndexSet::new();
    herdr_dirs.insert(config_herdr_dir);
    herdr_dirs.insert(default_herdr_dir);

    let install_dir = if platform == Platform::Win32 {
        let local_app = env
            .get("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| join_p(home, &["AppData", "Local"]));
        join_p(&local_app, &["Programs", "Herdr", "bin"])
    } else {
        join_p(home, &[".local", "bin"])
    };

    let path_str = if platform == Platform::Win32 {
        let mut keys: Vec<&String> = env.keys().collect();
        keys.sort();
        keys.into_iter()
            .find(|k| k.eq_ignore_ascii_case("path"))
            .and_then(|k| env.get(k))
            .map(String::as_str)
            .unwrap_or("")
    } else {
        env.get("PATH").map(String::as_str).unwrap_or("")
    };

    let delim = if platform == Platform::Win32 {
        ';'
    } else {
        ':'
    };
    let herdr_bin = format!("herdr{exe}");
    let herdr_on_path = path_str
        .split(delim)
        .filter(|dir| !dir.is_empty())
        .any(|dir| is_file(&join_p(dir, &[&herdr_bin])));

    let named_found = env
        .get("OVIS_HERDR_BIN")
        .filter(|s| !s.is_empty())
        .is_some_and(|named| {
            if named.contains('/') || named.contains('\\') {
                is_file(named)
            } else {
                let plat_str = match platform {
                    Platform::Win32 => "win32",
                    Platform::Darwin => "darwin",
                    _ => "linux",
                };
                which_in_path(named, plat_str, path_str).is_some()
            }
        });

    let config_path_found = env
        .get("HERDR_CONFIG_PATH")
        .filter(|s| !s.is_empty())
        .is_some_and(|p| is_file(p));

    let tui_installed = herdr_on_path
        || named_found
        || is_file(&join_p(&install_dir, &[&herdr_bin]))
        || herdr_dirs
            .iter()
            .any(|dir| is_file(&join_p(dir, &["config.toml"])))
        || config_path_found;

    let mut socket_candidates: Vec<String> = Vec::new();
    if let Some(s) = env.get("HERDR_SOCKET").filter(|s| !s.is_empty()) {
        socket_candidates.push(s.clone());
    }
    for dir in &herdr_dirs {
        socket_candidates.push(join_p(dir, &["herdr.sock"]));
    }
    let tui_running = socket_candidates.iter().any(|s| path_exists(s));

    let system_apps: Vec<String> = match &options.system_app_dirs {
        Some(dirs) => dirs.clone(),
        None if platform == Platform::Darwin => vec!["/Applications".to_owned()],
        None => Vec::new(),
    };
    let mut app_candidates: Vec<String> = if platform == Platform::Win32 {
        let local_app = env
            .get("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| join_p(home, &["AppData", "Local"]));
        vec![join_p(&local_app, &["Programs", "herdr-app"])]
    } else {
        let mut v = vec![
            join_p(home, &[".local", "share", "herdr-app"]),
            join_p(home, &["Applications", "Herdr.app"]),
        ];
        for dir in system_apps {
            v.push(join_p(&dir, &["Herdr.app"]));
        }
        v
    };
    app_candidates.push(join_p(&config, &["herdr-app"]));
    let app_installed = app_candidates.iter().any(|p| path_exists(p));

    let btree_env: BTreeMap<String, String> =
        env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let core_running = core_socket(&CoreSocketOptions {
        env: btree_env,
        home: Some(home.clone()),
        platform: Some(platform),
        ..CoreSocketOptions::default()
    })
    .running;

    RuntimeTraces {
        tui_installed,
        tui_running,
        app_installed,
        core_running,
    }
}

fn herdr_config_dir(env: &EnvMap, platform: Platform, home: &str) -> String {
    if let Some(xdg) = env.get("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return join_p(xdg, &["herdr"]);
    }
    if platform == Platform::Win32 {
        let app_data = env
            .get("APPDATA")
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| join_p(home, &["AppData", "Roaming"]));
        return join_p(&app_data, &["herdr"]);
    }
    join_p(home, &[".config", "herdr"])
}

fn join_p(base: &str, parts: &[&str]) -> String {
    let mut pb = PathBuf::from(base);
    for p in parts {
        pb.push(p);
    }
    pb.to_string_lossy().into_owned()
}

fn is_file(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn path_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok()
}

/// Parses `OVIS_RUNTIME` from `env` (`environmentRuntime`).
pub fn environment_runtime(env: &EnvMap) -> Result<Option<RuntimeName>, RuntimeMiscError> {
    let Some(value) = env.get("OVIS_RUNTIME") else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    RuntimeName::parse(value)
        .map(Some)
        .ok_or_else(|| RuntimeMiscError::UnknownRuntime {
            value: value.clone(),
        })
}

/// Returns `true` on platforms where `herdr-core` is served (`linux`, `darwin`, `win32`).
#[must_use]
pub fn serves_core(platform: &str) -> bool {
    matches!(platform, "linux" | "darwin" | "win32")
}

/// Selected runtime, its source, and human-readable reason (`RuntimeChoice`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeChoice {
    pub runtime: RuntimeName,
    pub source: RuntimeSource,
    pub reason: String,
}

/// Options for [`choose_runtime`].
#[derive(Debug, Clone)]
pub struct ChooseOptions {
    pub state_dir: PathBuf,
    pub port: u16,
    pub trace: TraceOptions,
}

/// Chooses the runtime to start (`chooseRuntime`):
/// 1. `OVIS_RUNTIME` env var
/// 2. Platform support check
/// 3. Saved Settings choice (`runtime-<port>.json`)
/// 4. Windows default (`herdr`)
/// 5. Filesystem traces + verified `hc` discovery
pub fn choose_runtime<F>(
    options: &ChooseOptions,
    mut find: F,
) -> Result<RuntimeChoice, RuntimeMiscError>
where
    F: FnMut() -> Option<FoundHc>,
{
    if let Some(named) = environment_runtime(&options.trace.env)? {
        return Ok(RuntimeChoice {
            runtime: named,
            source: RuntimeSource::Env,
            reason: format!("OVIS_RUNTIME={named}"),
        });
    }
    let platform = options.trace.platform;
    let plat_name = options
        .trace
        .platform_name
        .as_deref()
        .unwrap_or_else(|| platform_label(platform));
    if !serves_core(plat_name) {
        return Ok(RuntimeChoice {
            runtime: RuntimeName::Herdr,
            source: RuntimeSource::Detected,
            reason: format!("herdr-core is not served on {plat_name}"),
        });
    }
    if let Some(saved) = read_saved_runtime(&options.state_dir, options.port) {
        return Ok(RuntimeChoice {
            runtime: saved.runtime,
            source: RuntimeSource::Saved,
            reason: format!("chosen in Settings ({})", runtime_file(options.port)),
        });
    }
    if platform == Platform::Win32 {
        return Ok(RuntimeChoice {
            runtime: RuntimeName::Herdr,
            source: RuntimeSource::Detected,
            reason: "herdr is the default on Windows; Settings switches to herdr-core".to_owned(),
        });
    }
    let traces = runtime_traces(&options.trace);
    if traces.tui_installed || traces.tui_running {
        return Ok(RuntimeChoice {
            runtime: RuntimeName::Herdr,
            source: RuntimeSource::Detected,
            reason: "herdr's TUI is on this PC".to_owned(),
        });
    }
    if !traces.app_installed && !traces.core_running {
        return Ok(RuntimeChoice {
            runtime: RuntimeName::Herdr,
            source: RuntimeSource::Detected,
            reason: "neither herdr's TUI nor the Herdr app is on this PC".to_owned(),
        });
    }
    let Some(core) = find() else {
        return Ok(RuntimeChoice {
            runtime: RuntimeName::Herdr,
            source: RuntimeSource::Detected,
            reason: "the Herdr app is on this PC, but no herdr-core answered --version".to_owned(),
        });
    };
    Ok(RuntimeChoice {
        runtime: RuntimeName::HerdrCore,
        source: RuntimeSource::Detected,
        reason: format!(
            "no herdr TUI on this PC, and the Herdr app's core (hc {}) is",
            core.version
        ),
    })
}

/// Determines whether Settings runtime switching is locked (`runtimeLock`).
pub fn runtime_lock(
    env: &EnvMap,
    platform: &str,
    managed: Option<bool>,
    ipc: bool,
) -> Result<Option<RuntimeLock>, RuntimeMiscError> {
    let managed = managed.unwrap_or_else(|| {
        env.get("OVIS_MANAGED").map(String::as_str) == Some("1")
            && env.get("OVIS_RUNTIME_SWITCH").map(String::as_str) == Some("1")
            && ipc
    });
    if env.get("OVIS_DESKTOP_APP").map(String::as_str) == Some("1") {
        return Ok(Some(RuntimeLock::Desktop));
    }
    if environment_runtime(env)?.is_some() {
        return Ok(Some(RuntimeLock::Env));
    }
    if !managed {
        return Ok(Some(RuntimeLock::Unmanaged));
    }
    if !serves_core(platform) {
        return Ok(Some(RuntimeLock::Platform));
    }
    Ok(None)
}

/// TUI status subset inside [`HerdrRuntimeFacts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiFacts {
    pub installed: bool,
    pub running: bool,
}

/// Fallback reason when the requested runtime could not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeFallback {
    NoHerdrCore,
    NoAltRuntime,
}

/// Settings view of the host's runtime facts (`HerdrRuntimeFacts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrRuntimeFacts {
    pub serving: RuntimeName,
    pub source: RuntimeSource,
    pub tui: TuiFacts,
    pub app_installed: bool,
    pub switch_to: Option<RuntimeName>,
    pub locked: Option<RuntimeLock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<RuntimeFallback>,
}

/// Response to a runtime switch request (`SwitchAnswer`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SwitchAnswer {
    Ok {
        ok: bool,
    },
    Err {
        ok: bool,
        status: u16,
        code: String,
        message: String,
    },
}

impl SwitchAnswer {
    #[must_use]
    pub const fn ok() -> Self {
        Self::Ok { ok: true }
    }

    #[must_use]
    pub fn err(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Err {
            ok: false,
            status,
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Configuration for [`RuntimeService`].
#[derive(Debug, Clone)]
pub struct RuntimeServiceOptions {
    pub state_dir: PathBuf,
    pub port: u16,
    pub serving: RuntimeName,
    pub source: RuntimeSource,
    pub fallback: Option<RuntimeFallback>,
    pub trace: TraceOptions,
    pub managed: Option<bool>,
    pub ipc: bool,
}

static SWITCH_ID_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_switch_id() -> String {
    let n = SWITCH_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("switch-{n:08x}")
}

/// Settings runtime-switching state machine (`runtimeService`).
#[derive(Debug)]
pub struct RuntimeService {
    options: RuntimeServiceOptions,
    requested: bool,
}

impl RuntimeService {
    /// Creates a new [`RuntimeService`].
    #[must_use]
    pub const fn new(options: RuntimeServiceOptions) -> Self {
        Self {
            options,
            requested: false,
        }
    }

    /// Computes current [`HerdrRuntimeFacts`] given the latest `herdr-core` discovery facts.
    pub fn facts(
        &self,
        core: Option<&HerdrCoreFacts>,
    ) -> Result<HerdrRuntimeFacts, RuntimeMiscError> {
        let traces = runtime_traces(&self.options.trace);
        let plat_name = self
            .options
            .trace
            .platform_name
            .as_deref()
            .unwrap_or_else(|| platform_label(self.options.trace.platform));
        let locked = runtime_lock(
            &self.options.trace.env,
            plat_name,
            self.options.managed,
            self.options.ipc,
        )?;
        let other = if self.options.serving == RuntimeName::Herdr {
            RuntimeName::HerdrCore
        } else {
            RuntimeName::Herdr
        };
        let available = if other == RuntimeName::HerdrCore {
            core.and_then(|c| c.version.as_ref()).is_some()
        } else {
            traces.tui_installed || traces.tui_running
        };
        Ok(HerdrRuntimeFacts {
            serving: self.options.serving,
            source: self.options.source,
            tui: TuiFacts {
                installed: traces.tui_installed,
                running: traces.tui_running,
            },
            app_installed: traces.app_installed,
            switch_to: if locked.is_none() && available {
                Some(other)
            } else {
                None
            },
            locked,
            fallback: self.options.fallback,
        })
    }

    /// Returns whether a switch is already in progress or the launcher has not yet accepted the
    /// current start (`switching()`).
    #[must_use]
    pub fn switching(&self, accepted: Option<bool>) -> bool {
        self.requested || accepted == Some(false)
    }

    /// Handles a request to switch to `target`, saving the new runtime file and invoking `restart`
    /// with the generated switch ID on success (`request`).
    pub fn request<R>(
        &mut self,
        target: &str,
        core: Option<&HerdrCoreFacts>,
        accepted: Option<bool>,
        mut restart: R,
    ) -> Result<SwitchAnswer, RuntimeMiscError>
    where
        R: FnMut(&str),
    {
        let Some(target_rt) = RuntimeName::parse(target) else {
            return Ok(SwitchAnswer::err(
                400,
                "invalid_runtime",
                "runtime must be herdr, herdr-core or alt-runtime",
            ));
        };
        let now = self.facts(core)?;
        if let Some(lock) = now.locked {
            let msg = match lock {
                RuntimeLock::Desktop => {
                    "the desktop app always serves its own herdr-core".to_owned()
                }
                RuntimeLock::Env => {
                    "OVIS_RUNTIME in the server's environment decides the runtime".to_owned()
                }
                RuntimeLock::Unmanaged => {
                    "this server was not started by Ovis's launcher, so it cannot restart itself"
                        .to_owned()
                }
                RuntimeLock::Platform => format!(
                    "herdr-core is not served on {}",
                    self.options
                        .trace
                        .platform_name
                        .as_deref()
                        .unwrap_or_else(|| platform_label(self.options.trace.platform))
                ),
            };
            return Ok(SwitchAnswer::err(409, "runtime_locked", msg));
        }
        if self.switching(accepted) {
            let msg = if self.requested {
                "the server is already restarting on another runtime"
            } else {
                "the server is still starting; switch once it is up"
            };
            return Ok(SwitchAnswer::err(409, "runtime_switching", msg));
        }
        if now.switch_to != Some(target_rt) {
            let msg = if target_rt == now.serving {
                format!("this server already serves {target_rt}")
            } else {
                format!("{target_rt} is not on this PC")
            };
            return Ok(SwitchAnswer::err(409, "runtime_unavailable", msg));
        }
        let id = next_switch_id();
        let saved = SavedRuntime {
            runtime: target_rt,
            previous: Some(self.options.serving),
            id: Some(id.clone()),
            previous_detected: if self.options.source == RuntimeSource::Detected {
                Some(true)
            } else {
                None
            },
        };
        save_runtime(&self.options.state_dir, self.options.port, &saved)?;
        self.requested = true;
        restart(&id);
        Ok(SwitchAnswer::ok())
    }
}

pub fn platform_label(platform: Platform) -> &'static str {
    match platform {
        Platform::Linux => "linux",
        Platform::Darwin => "darwin",
        Platform::Win32 => "win32",
    }
}
