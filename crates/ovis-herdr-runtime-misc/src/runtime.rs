//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/runtime.ts`.
//!
//! Orchestrates runtime selection, verified `hc` binary tracking and moved-binary recovery
//! (`HC_MOVED`), state directory ownership/permission hardening, core socket probing,
//! login-shell terminal environment loading and running-core `server.restart` repair,
//! `herdr-core` adapter startup/teardown, `SeenMarker` / `ResumeReports` wiring, and
//! `restore_screen` persistence.
//!
//! Pruned to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`,
//! `opencode`, `pi`, `zcode`); `letta-store` (`processEnvironment`) is excluded.

use std::collections::BTreeMap;
use std::path::Path;

use ovis_agent_rules::capabilities::{herdr_core_capabilities, RuntimeCapabilities, RuntimeState};
use ovis_herdr_adapter_core::{AdapterOptions, SeenMarker, StopOptions};
use ovis_herdr_adapter_events::{start_herdr_core_adapter, HerdrCoreAdapterFacade, SocketProbe};
use ovis_herdr_client::herdr_socket_path;
use ovis_herdr_core_proto::{
    adapter_address, core_socket, hc_config_path, restore_screen_supported, write_restore_screen,
    CoreSocketOptions, Platform,
};
use ovis_herdr_env::discovery::{FoundHc, BUNDLED_PROBE_TIMEOUT_MS};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::RuntimeMiscError;
use crate::resume_report::{platform_processes, PlatformProcessesKind, ResumeReports};
use crate::runtime_file::RuntimeName;
use crate::terminal_env::{
    core_start_env, fix_core_environment, EnvMap, TerminalEnvHcClient, UserTerminalEnvCache,
};

/// Minimum interval between failed moved-`hc` recovery searches (10 seconds).
pub const RECOVERY_GAP_MS: u64 = 10_000;

/// Sentinel path returned by [`HerdrCoreRuntime::hc_bin`] while a moved `hc` binary is being
/// re-verified: `/dev/null` is not a directory, so no spawn can execute an unverified file.
pub const HC_MOVED: &str = "/dev/null/herdr-core-moved";

/// Timeout waiting for `server.status` to report the core's PID at startup (5 seconds).
pub const REACHED_TIMEOUT_MS: u64 = 5_000;

/// Default RPC timeout for remote-machine `MachineScopedConnection` (30 seconds).
pub const REMOTE_HC_TIMEOUT_MS: u64 = 30_000;

/// Remote machine identity parsed from `OVIS_HC_MACHINE` and `OVIS_HC_MACHINE_ID`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HcMachineConfig {
    pub name: String,
    pub id: String,
}

/// Core identity fixed at startup (`coreIdentity`): socket path and core PID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreIdentity {
    pub socket: String,
    pub pid: u64,
}

/// Host filesystem ownership and mode abstraction for [`HerdrCoreRuntime::start_runtime`].
pub trait RuntimeFs {
    /// Ensures `dir` exists with mode `0o700` (on Unix).
    fn mkdir_700(&self, dir: &Path) -> Result<(), std::io::Error>;

    /// Returns `(dir_uid, current_euid)` on Unix; `None` on Windows.
    fn ownership(&self, dir: &Path) -> Result<Option<(u32, u32)>, std::io::Error>;

    /// Sets POSIX mode bits on `path` (no-op on Windows).
    fn chmod(&self, path: &Path, mode: u32) -> Result<(), std::io::Error>;

    /// Returns whether `path` currently exists.
    fn exists(&self, path: &str) -> bool;

    /// Canonicalizes `path` (used on Windows for junction / 8.3 normalization).
    fn canonicalize_str(&self, path: &str) -> String {
        std::fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_owned())
    }
}

/// Real local filesystem implementation of [`RuntimeFs`].
#[derive(Debug, Default, Clone, Copy)]
pub struct RealRuntimeFs;

impl RuntimeFs for RealRuntimeFs {
    fn mkdir_700(&self, dir: &Path) -> Result<(), std::io::Error> {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    fn ownership(&self, dir: &Path) -> Result<Option<(u32, u32)>, std::io::Error> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(dir)?;
            let dir_uid = meta.uid();
            let euid = current_euid_from_proc().unwrap_or(dir_uid);
            Ok(Some((dir_uid, euid)))
        }
        #[cfg(not(unix))]
        {
            let _ = dir;
            Ok(None)
        }
    }

    fn chmod(&self, path: &Path, mode: u32) -> Result<(), std::io::Error> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        {
            let _ = (path, mode);
        }
        Ok(())
    }

    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }
}

/// Reads effective UID from `/proc/self/status` (`Uid:\t<real>\t<eff>\t...`) with zero `unsafe`.
#[cfg(unix)]
fn current_euid_from_proc() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut parts = rest.split_ascii_whitespace();
            let _real = parts.next()?;
            let eff = parts.next()?;
            return eff.parse::<u32>().ok();
        }
    }
    None
}

/// Started runtime handle returned by [`HerdrCoreRuntime::start_runtime`].
pub struct StartedRuntime {
    pub adapter: HerdrCoreAdapterFacade,
    pub resumes: Option<ResumeReports>,
    pub processes_kind: Option<PlatformProcessesKind>,
    pub connect_env: EnvMap,
    pub core_runs: bool,
    pub core_restarted: bool,
}

impl StartedRuntime {
    /// Returns the adapter socket path (or Windows named pipe).
    #[must_use]
    pub fn socket_path(&self) -> &str {
        use ovis_herdr_adapter_core::HerdrCoreAdapter;
        self.adapter.socket_path()
    }
}

/// Encapsulates all runtime lifecycle state from `server/herdr-core/runtime.ts`.
pub struct HerdrCoreRuntime {
    chosen: Option<RuntimeName>,
    found: Option<String>,
    has_search: bool,
    lost: bool,
    searched_at_ms: u64,
    herdr_socket_before: Option<Option<String>>,
    adapter_socket: Option<String>,
    reached: Option<CoreIdentity>,
    terminal_environment: EnvMap,
    core_environment_fixed: bool,
    runtime_state: RuntimeState,
    seen_marker: Option<SeenMarker>,
    warnings: Vec<String>,
    logs: Vec<String>,
}

impl Default for HerdrCoreRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl HerdrCoreRuntime {
    /// Creates a fresh runtime controller in its default (`herdr`) state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            chosen: None,
            found: None,
            has_search: false,
            lost: false,
            searched_at_ms: 0,
            herdr_socket_before: None,
            adapter_socket: None,
            reached: None,
            terminal_environment: EnvMap::new(),
            core_environment_fixed: false,
            runtime_state: RuntimeState::new(),
            seen_marker: None,
            warnings: Vec::new(),
            logs: Vec::new(),
        }
    }

    /// Explicitly overrides the runtime choice (`setRuntime`).
    pub fn set_runtime(&mut self, runtime: Option<RuntimeName>) {
        self.chosen = runtime;
    }

    /// Resolves the active runtime from explicit override or `OVIS_RUNTIME` (`runtime()`).
    pub fn runtime(&self, env: &EnvMap) -> Result<RuntimeName, RuntimeMiscError> {
        if let Some(chosen) = self.chosen {
            return Ok(chosen);
        }
        match env.get("OVIS_RUNTIME").map(String::as_str) {
            None | Some("") | Some("herdr") => Ok(RuntimeName::Herdr),
            Some("herdr-core") => Ok(RuntimeName::HerdrCore),
            Some("alt-runtime") => Ok(RuntimeName::AltRuntime),
            Some(other) => Err(RuntimeMiscError::UnknownRuntime {
                value: other.to_owned(),
            }),
        }
    }

    /// Returns the currently served [`RuntimeCapabilities`] (`capabilities()`).
    #[must_use]
    pub fn capabilities(&self) -> RuntimeCapabilities {
        self.runtime_state.capabilities()
    }

    /// Returns recorded warning messages.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Returns recorded informational log messages.
    #[must_use]
    pub fn logs(&self) -> &[String] {
        &self.logs
    }

    /// Returns the login-shell `PATH` if it differs from the server's (`terminalPath`).
    #[must_use]
    pub fn terminal_path(&self) -> Option<&str> {
        self.terminal_environment.get("PATH").map(String::as_str)
    }

    /// Returns the current terminal environment map.
    #[must_use]
    pub const fn terminal_environment(&self) -> &EnvMap {
        &self.terminal_environment
    }

    /// Returns `HERDR_SOCKET` as saved before the adapter took it over.
    #[must_use]
    pub fn herdr_socket_before(&self) -> Option<Option<&str>> {
        self.herdr_socket_before.as_ref().map(|opt| opt.as_deref())
    }

    /// Returns the active [`SeenMarker`], initializing it lazily if needed (`coreSeenMarker`).
    pub fn core_seen_marker(&mut self) -> &mut SeenMarker {
        self.seen_marker.get_or_insert_with(SeenMarker::new)
    }

    /// Returns the verified `hc` binary path (`hcBin`).
    ///
    /// If the previously verified binary vanished, marks it `lost`, runs `recovery_find` (at most
    /// once per [`RECOVERY_GAP_MS`]), and returns [`HC_MOVED`] until a freshly verified binary is
    /// found.
    pub fn hc_bin<E, R>(
        &mut self,
        env: &EnvMap,
        now_ms: u64,
        exists: E,
        mut recovery_find: Option<R>,
    ) -> String
    where
        E: Fn(&str) -> bool,
        R: FnMut() -> Option<FoundHc>,
    {
        if let Some(ref bin) = self.found {
            if self.has_search && !self.lost && !exists(bin) {
                self.lost = true;
            }
        }
        if self.lost
            && self.has_search
            && now_ms.saturating_sub(self.searched_at_ms) >= RECOVERY_GAP_MS
        {
            self.searched_at_ms = now_ms;
            if let Some(ref mut find) = recovery_find {
                if let Some(core) = find() {
                    self.found = Some(core.bin);
                    self.lost = false;
                }
            }
        }
        if self.lost {
            return HC_MOVED.to_owned();
        }
        if let Some(ref bin) = self.found {
            return bin.clone();
        }
        match env.get("OVIS_HC_BIN").filter(|s| !s.is_empty()) {
            Some(bin) => bin.clone(),
            None => "hc".to_owned(),
        }
    }

    /// Parses `OVIS_HC_MACHINE` and `OVIS_HC_MACHINE_ID` (`hcMachine`).
    #[must_use]
    pub fn hc_machine(env: &EnvMap) -> Option<HcMachineConfig> {
        let name = env.get("OVIS_HC_MACHINE").filter(|s| !s.is_empty())?;
        let id = env.get("OVIS_HC_MACHINE_ID").filter(|s| !s.is_empty())?;
        Some(HcMachineConfig {
            name: name.clone(),
            id: id.clone(),
        })
    }

    /// Parses `OVIS_HC_ENV` JSON overlaid onto `env` (`hcEnv`).
    pub fn hc_env(env: &EnvMap) -> Result<Option<EnvMap>, RuntimeMiscError> {
        let Some(kept) = env.get("OVIS_HC_ENV").filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let parsed: BTreeMap<String, String> = serde_json::from_str(kept)?;
        let mut merged = env.clone();
        for (k, v) in parsed {
            merged.insert(k, v);
        }
        Ok(Some(merged))
    }

    /// Resolves the `herdr-core` socket path (`coreSocketPath`).
    pub fn core_socket_path(env: &EnvMap, platform: Platform) -> Result<String, RuntimeMiscError> {
        let effective = Self::hc_env(env)?.unwrap_or_else(|| env.clone());
        let btree: BTreeMap<String, String> = effective.into_iter().collect();
        Ok(core_socket(&CoreSocketOptions {
            env: btree,
            platform: Some(platform),
            ..CoreSocketOptions::default()
        })
        .path)
    }

    /// Returns the fixed startup core identity (`coreIdentity`) iff `HERDR_SOCKET` still points
    /// at this runtime's adapter socket.
    #[must_use]
    pub fn core_identity(&self, env: &EnvMap, platform: Platform) -> Option<&CoreIdentity> {
        let reached = self.reached.as_ref()?;
        let adapter = self.adapter_socket.as_deref()?;
        let btree: BTreeMap<String, String> =
            env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        if herdr_socket_path(&btree, platform) == adapter {
            Some(reached)
        } else {
            None
        }
    }

    /// Computes the environment `hc connect` receives (`coreStartEnv` with `herdrSocketBefore`).
    pub fn connect_env(
        &self,
        env: &EnvMap,
        platform: Platform,
    ) -> Result<EnvMap, RuntimeMiscError> {
        let mut base = Self::hc_env(env)?.unwrap_or_else(|| env.clone());
        if let Some(ref before) = self.herdr_socket_before {
            match before {
                Some(val) => {
                    base.insert("HERDR_SOCKET".to_owned(), val.clone());
                }
                None => {
                    base.shift_remove("HERDR_SOCKET");
                }
            }
        }
        Ok(core_start_env(&base, &self.terminal_environment, platform))
    }

    /// Updates `hc`'s `restore_screen` setting on the local Linux/macOS core when supported
    /// (`coreRestoreScreen`).
    pub fn core_restore_screen(
        &self,
        on: bool,
        env: &EnvMap,
        platform: Platform,
        fallback_home: &str,
        connected_version: Option<&str>,
    ) -> Result<bool, RuntimeMiscError> {
        if self.runtime(env)? != RuntimeName::HerdrCore
            || Self::hc_machine(env).is_some()
            || !matches!(platform, Platform::Linux | Platform::Darwin)
        {
            return Ok(false);
        }
        let Some(version) = connected_version else {
            return Ok(false);
        };
        if !restore_screen_supported(version) {
            return Ok(false);
        }
        let effective = Self::hc_env(env)?.unwrap_or_else(|| env.clone());
        let btree: BTreeMap<String, String> = effective.into_iter().collect();
        let config_path = hc_config_path(&btree, fallback_home);
        write_restore_screen(Path::new(&config_path), on)?;
        Ok(true)
    }

    /// Starts the `herdr-core` runtime (`startRuntime`).
    ///
    /// - Returns `Err(NoAltRuntime)` for `alt-runtime`.
    /// - Returns `Ok(None)` for default `herdr`.
    /// - Validates platform (`linux`/`darwin`/`win32`), discovers `hc`, hardens `state_dir`,
    ///   probes whether a core is already listening, optionally fixes a running core's
    ///   environment, starts the adapter via `start_herdr_core_adapter`, records `HERDR_SOCKET`,
    ///   queries `reached_core` (`server.status` PID), and sets capabilities to `HERDR_CORE`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_runtime<F, T, P, Fs, H>(
        &mut self,
        state_dir: &Path,
        env: &mut EnvMap,
        platform: Platform,
        platform_name: Option<&str>,
        mut find: F,
        mut terminal_env_reader: T,
        core_probe: &P,
        adapter_probe: &P,
        fs: &Fs,
        hc: Option<&H>,
        cache: Option<&UserTerminalEnvCache>,
    ) -> Result<Option<StartedRuntime>, RuntimeMiscError>
    where
        F: FnMut(&mut dyn FnMut(&str, &str)) -> Result<Option<FoundHc>, RuntimeMiscError>,
        T: FnMut() -> Result<EnvMap, String>,
        P: SocketProbe + ?Sized,
        Fs: RuntimeFs + ?Sized,
        H: TerminalEnvHcClient,
    {
        match self.runtime(env)? {
            RuntimeName::AltRuntime => {
                return Err(RuntimeMiscError::NoAltRuntime(
                    "this Ovis cannot start alt-runtime yet".to_owned(),
                ));
            }
            RuntimeName::Herdr => return Ok(None),
            RuntimeName::HerdrCore => {}
        }

        if let Some(name) = platform_name {
            if !matches!(name, "linux" | "darwin" | "win32") {
                return Err(RuntimeMiscError::UnsupportedPlatform {
                    platform: name.to_owned(),
                });
            }
        }

        let unix = platform != Platform::Win32;
        let is_remote = Self::hc_machine(env).is_some();

        // Run discovery first; if discovery or state-dir setup fails, still drain terminal_env_reader
        // on local machines (matching `try { ... } catch (error) { await reading; throw error; }`).
        let mut refused: Vec<String> = Vec::new();
        let setup_result: Result<FoundHc, RuntimeMiscError> = (|| {
            let mut on_refused = |bin: &str, reason: &str| {
                refused.push(format!("{bin}: {reason}"));
            };
            let core = find(&mut on_refused)?;
            let Some(core) = core else {
                let passed_over = if refused.is_empty() {
                    String::new()
                } else {
                    let hint = if unix {
                        "Make the folder yours alone (`chmod g-w <folder>`)"
                    } else {
                        "Keep hc inside your profile folder"
                    };
                    format!(
                        " Passed over as another account could change them: {}. {hint} or set OVIS_HC_BIN to the hc you trust.",
                        refused.join("; ")
                    )
                };
                let named = env.get("OVIS_HC_BIN").filter(|s| !s.is_empty());
                if let Some(named) = named {
                    if env.get("OVIS_HC_BIN_BUNDLED").map(String::as_str) == Some("1") {
                        return Err(RuntimeMiscError::NoHerdrCore(format!(
                            "no herdr-core found: the app's own hc (OVIS_HC_BIN={named}) did not answer `--version` with `hc …` within {}s, nor did herdr-core or hc in ~/.local/bin, /opt/homebrew/bin, /usr/local/bin, mise, Nix, cargo, the PATH or the login shell's PATH. Reinstall the app, or install herdr-core (https://herdr.dev/core).{passed_over}",
                            BUNDLED_PROBE_TIMEOUT_MS / 1000
                        )));
                    }
                    return Err(RuntimeMiscError::NoHerdrCore(format!(
                        "no herdr-core found: OVIS_HC_BIN ({named}) did not answer `--version` with `hc …`, and no other hc is run while it is set. Fix OVIS_HC_BIN or unset it.{passed_over}"
                    )));
                }
                return Err(RuntimeMiscError::NoHerdrCore(format!(
                    "no herdr-core found: no OVIS_HC_BIN, nor herdr-core or hc in ~/.local/bin, /opt/homebrew/bin, /usr/local/bin, mise, Nix, cargo, the PATH or the login shell's PATH, answered `--version` with `hc …` (one in a folder another account can change is not run). Install herdr-core (https://herdr.dev/core) or set OVIS_HC_BIN to its full path.{passed_over}"
                )));
            };

            if let Some(ref instead_of) = core.instead_of {
                self.warnings.push(format!(
                    "[herdr-core] the app's own hc ({instead_of}) did not answer `--version` within {}s; using {} (hc {}) instead",
                    BUNDLED_PROBE_TIMEOUT_MS / 1000,
                    core.bin,
                    core.version
                ));
            }
            self.found = Some(core.bin.clone());
            self.has_search = true;
            self.lost = false;

            // Check ownership BEFORE tightening mode if state_dir already exists.
            if !state_dir.exists() {
                fs.mkdir_700(state_dir)?;
            }
            if unix {
                if let Some((dir_uid, euid)) = fs.ownership(state_dir)? {
                    if dir_uid != euid {
                        return Err(RuntimeMiscError::StateDirNotOwned);
                    }
                }
                fs.chmod(state_dir, 0o700)?;
            }
            Ok(core)
        })();

        let read_terminal_env = |reader: &mut T, warnings: &mut Vec<String>| -> EnvMap {
            if is_remote {
                return EnvMap::new();
            }
            match reader() {
                Ok(e) => e,
                Err(msg) => {
                    warnings.push(format!(
                        "[herdr-core] terminals start without the login shell's environment: {msg}"
                    ));
                    EnvMap::new()
                }
            }
        };

        if let Err(err) = setup_result {
            let _ = read_terminal_env(&mut terminal_env_reader, &mut self.warnings);
            self.found = None;
            self.has_search = false;
            return Err(err);
        }

        let core_sock = Self::core_socket_path(env, platform)?;
        let core_runs = core_probe.is_listening(&core_sock).unwrap_or(false);
        self.terminal_environment = read_terminal_env(&mut terminal_env_reader, &mut self.warnings);

        let mut core_restarted = false;
        if core_runs && unix && !is_remote && !self.core_environment_fixed {
            self.core_environment_fixed = true;
            if let (Some(hc_client), Some(env_cache)) = (hc, cache) {
                let source = Self::hc_env(env)?.unwrap_or_else(|| env.clone());
                if let Some(read_env) = env_cache.answered_terminal_env(&source) {
                    let mut login = EnvMap::new();
                    if let Some(path) = source.get("PATH").filter(|p| !p.is_empty()) {
                        login.insert("PATH".to_owned(), path.clone());
                    }
                    for (k, v) in read_env {
                        login.insert(k, v);
                    }
                    match fix_core_environment(hc_client, &login, |client| {
                        crate::terminal_env::core_environment(client, |_| None, platform)
                    }) {
                        Ok(true) => {
                            core_restarted = true;
                            self.logs.push(
                                "[herdr-core] restarted the running core with the login shell's PATH and colour; its programs kept running".to_owned(),
                            );
                        }
                        Ok(false) => {}
                        Err(err) => {
                            self.warnings.push(format!(
                                "[herdr-core] the running core's environment could not be fixed: {err}"
                            ));
                        }
                    }
                }
            }
        }

        let state_dir_str = state_dir.to_string_lossy().into_owned();
        let addr_base = if unix {
            state_dir_str
        } else {
            fs.canonicalize_str(&state_dir_str)
        };
        let sock_addr = adapter_address(&addr_base, platform);
        let adapter_opts = AdapterOptions {
            other_machine: is_remote,
            platform: match platform {
                Platform::Linux => "linux".to_owned(),
                Platform::Darwin => "darwin".to_owned(),
                Platform::Win32 => "win32".to_owned(),
            },
            ..AdapterOptions::default()
        };
        let adapter = start_herdr_core_adapter(&sock_addr, adapter_opts, adapter_probe)?;
        if unix && fs.exists(&sock_addr) {
            fs.chmod(Path::new(&sock_addr), 0o600)?;
        }

        let processes_kind = if is_remote {
            None
        } else {
            platform_processes(platform)
        };
        let resumes = processes_kind.map(|_| ResumeReports::new());

        if self.herdr_socket_before.is_none()
            || env.get("HERDR_SOCKET").map(String::as_str) != self.adapter_socket.as_deref()
        {
            self.herdr_socket_before = Some(env.get("HERDR_SOCKET").cloned());
        }
        self.adapter_socket = Some(sock_addr.clone());
        env.insert("HERDR_SOCKET".to_owned(), sock_addr);

        let connect_env = self.connect_env(env, platform)?;

        self.reached = if unix && !is_remote {
            match hc {
                Some(client) => self.reached_core(client, &core_sock),
                None => None,
            }
        } else {
            None
        };

        self.runtime_state
            .serve_runtime(Some(herdr_core_capabilities()));

        Ok(Some(StartedRuntime {
            adapter,
            resumes,
            processes_kind,
            connect_env,
            core_runs,
            core_restarted,
        }))
    }

    fn reached_core<H: TerminalEnvHcClient + ?Sized>(
        &mut self,
        hc: &H,
        core_sock: &str,
    ) -> Option<CoreIdentity> {
        match hc.server_status() {
            Ok(status) => {
                let pid = status.get("pid").and_then(Value::as_u64)?;
                Some(CoreIdentity {
                    socket: core_sock.to_owned(),
                    pid,
                })
            }
            Err(err) => {
                if err.is_reply() {
                    self.warnings.push(format!(
                        "[herdr-core] the core did not say its pid ({err}): drafts and views are kept for this server's run only"
                    ));
                }
                None
            }
        }
    }

    /// Stops a running [`StartedRuntime`], tearing down `ResumeReports`, the adapter, and
    /// resetting runtime state back to default `herdr` (`stop` + `finish`).
    pub fn stop_runtime(&mut self, started: &mut StartedRuntime, options: StopOptions) {
        if let Some(ref mut resumes) = started.resumes {
            resumes.stop();
        }
        use ovis_herdr_adapter_core::HerdrCoreAdapter;
        started.adapter.stop(options);
        self.finish();
    }

    fn finish(&mut self) {
        self.seen_marker = None;
        self.terminal_environment.clear();
        self.runtime_state.serve_runtime(None);
        self.reached = None;
        self.found = None;
        self.has_search = false;
        self.lost = false;
        self.searched_at_ms = 0;
    }
}
