//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/terminal-env.ts`.
//!
//! Constructs terminal environments from login-shell probes, merges `PATH` and `NO_COLOR`
//! against a running or starting `herdr-core`, injects the `ovis` CLI command and zsh/bash
//! startup hooks, parses macOS `ps -wwE` environment blocks, and computes `server.restart`
//! environment fixes.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use indexmap::IndexMap;
use ovis_herdr_adapter_core::{HcError, MachineExecResult};
use ovis_herdr_core_proto::{HelloInfo, Platform};
use ovis_herdr_layout::layout_ops::TERMINAL_COLOUR;
use ovis_workspace_readers::shell_agent::login_shell;
use serde_json::{json, Value};

use crate::error::RuntimeMiscError;

/// Environment map with deterministic key order.
pub type EnvMap = IndexMap<String, String>;

/// `hello` feature indicating `server.restart` accepts an `environment` map (hc 0.1.20+).
pub const RESTART_ENVIRONMENT: &str = "restart_environment";

/// Second line of `install.sh`'s `~/.local/bin/ovis` launcher script.
pub const INSTALLER_MARK: &str = "# ovis launcher, written by install.sh";

/// `PROMPT_COMMAND` snippet injected into bash panes to restore `OVIS_CLI`'s directory onto `PATH`
/// while preserving `$?`.
pub const BASH_HOOK: &str = r#"__ovis_status=$?; case ":$PATH:" in *":${OVIS_CLI%/*}:"*) ;; *) [ -n "$OVIS_CLI" ] && PATH="$PATH:${OVIS_CLI%/*}" ;; esac; (exit $__ovis_status)"#;

/// `.zshenv` written into the state shell-hook directory for zsh panes.
pub const ZSH_HOOK: &str = concat!(
    "# Written by Ovis (server/herdr-core/terminal-env.ts withShellHook): zsh in a terminal Ovis opens reads this first,\n",
    "# then the person's own startup files as always; before the first prompt the ovis command's folder is put back on PATH.\n",
    "if [[ -n \"${OVIS_ZDOTDIR+x}\" ]]; then ZDOTDIR=$OVIS_ZDOTDIR; unset OVIS_ZDOTDIR; else unset ZDOTDIR; fi\n",
    "[[ -r \"${ZDOTDIR:-$HOME}/.zshenv\" ]] && builtin source \"${ZDOTDIR:-$HOME}/.zshenv\"\n",
    "if [[ -o interactive ]]; then\n",
    "  _ovis_cli_path() {\n",
    "    precmd_functions=(${precmd_functions:#_ovis_cli_path})\n",
    "    [[ -n \"$OVIS_CLI\" && \":$PATH:\" != *\":${OVIS_CLI:h}:\"* ]] && PATH=\"$PATH:${OVIS_CLI:h}\"\n",
    "    unfunction _ovis_cli_path\n",
    "  }\n",
    "  typeset -ga precmd_functions\n",
    "  precmd_functions+=(_ovis_cli_path)\n",
    "fi\n",
);

/// Default timeout for login-shell environment probing (3 seconds).
pub const DEFAULT_LOGIN_PROBE_TIMEOUT_MS: u64 = 3_000;

/// Returns `true` when `name` matches `SERVER_ENV` (`hc-connect.ts`), the server-private
/// environment variables excluded from spawned panes.
#[must_use]
pub fn is_server_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("OVIS_")
        || upper.starts_with("HERDR_WEB_")
        || upper.starts_with("HERDR_PLUGIN_")
        || matches!(
            upper.as_str(),
            "PORT"
                | "HOST"
                | "HERDR_ENV"
                | "HERDR_PANE_ID"
                | "HERDR_TAB_ID"
                | "HERDR_WORKSPACE_ID"
                | "HERDR_SOCKET_PATH"
                | "HERDR_AGENT"
                | "HERDR_BIN_PATH"
        )
}

fn is_session_env(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("LC_") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_uppercase() || b == b'_');
    }
    matches!(
        name,
        "HOME"
            | "USER"
            | "LOGNAME"
            | "SHELL"
            | "PATH"
            | "LANG"
            | "TZ"
            | "TMPDIR"
            | "XDG_RUNTIME_DIR"
            | "DBUS_SESSION_BUS_ADDRESS"
            | "SSH_AUTH_SOCK"
            | "DISPLAY"
            | "WAYLAND_DISPLAY"
            | "XAUTHORITY"
            | "ZDOTDIR"
            | "XDG_CONFIG_HOME"
    )
}

fn is_not_settings(name: &str) -> bool {
    name.starts_with("HC_")
        || name.starts_with("HERDR_")
        || matches!(
            name,
            "PWD" | "OLDPWD" | "SHLVL" | "_" | "TERM" | "COLORTERM" | "BUN_BE_BUN"
        )
}

fn is_session_bound(name: &str) -> bool {
    name.starts_with("XDG_SESSION_")
        || matches!(
            name,
            "SSH_AUTH_SOCK"
                | "SSH_AGENT_PID"
                | "SSH_TTY"
                | "SSH_CONNECTION"
                | "SSH_CLIENT"
                | "GPG_TTY"
                | "GPG_AGENT_INFO"
                | "TTY"
                | "DBUS_SESSION_BUS_ADDRESS"
                | "DISPLAY"
                | "WAYLAND_DISPLAY"
                | "XAUTHORITY"
                | "XDG_RUNTIME_DIR"
                | "XDG_VTNR"
                | "TMUX"
                | "TMUX_PANE"
                | "STY"
                | "WINDOWID"
        )
}

fn is_core_place(name: &str) -> bool {
    name == "HOME" || name.starts_with("HC_") || name.starts_with("XDG_")
}

/// Returns Ovis's 24-bit colour terminal variables (`TERMINAL_COLOUR`).
#[must_use]
pub fn terminal_colour_env() -> EnvMap {
    let mut env = EnvMap::new();
    for (k, v) in TERMINAL_COLOUR {
        env.insert(k.to_owned(), v.to_owned());
    }
    env
}

/// Result of running a login-shell environment probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginEnvProbeResult {
    pub value: Option<EnvMap>,
    pub reason: Option<String>,
}

/// Injectable login-shell environment probe (`loginEnvProbe`).
pub trait LoginEnvProbe {
    fn probe(&self, shell: &str, env: &EnvMap, cwd: &str, timeout_ms: u64) -> LoginEnvProbeResult;
}

/// Options for [`read_terminal_env`] / [`login_terminal_env`].
#[derive(Debug, Clone)]
pub struct TerminalEnvOptions {
    pub env: EnvMap,
    /// `None` means auto-detect via `login_shell`; `Some(None)` explicitly disables shell probing.
    pub shell: Option<Option<String>>,
    pub timeout_ms: u64,
    pub platform: Platform,
    pub fallback_home: String,
}

impl Default for TerminalEnvOptions {
    fn default() -> Self {
        Self {
            env: EnvMap::new(),
            shell: None,
            timeout_ms: DEFAULT_LOGIN_PROBE_TIMEOUT_MS,
            platform: current_platform(),
            fallback_home: "/".to_owned(),
        }
    }
}

/// Output of [`read_terminal_env`], distinguishing answered probes from failed ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadTerminalEnvResult {
    pub env: EnvMap,
    pub answered: bool,
    pub warning: Option<String>,
}

/// Reads the user's login-shell terminal environment (`readTerminalEnv`).
#[must_use]
pub fn read_terminal_env(
    options: &TerminalEnvOptions,
    probe: &dyn LoginEnvProbe,
) -> ReadTerminalEnvResult {
    if options.platform == Platform::Win32 {
        return ReadTerminalEnvResult {
            env: EnvMap::new(),
            answered: true,
            warning: None,
        };
    }

    let shell = match &options.shell {
        Some(explicit) => explicit.clone(),
        None => {
            let map: HashMap<String, String> = options
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            login_shell(&map)
        }
    };

    let colour = terminal_colour_env();
    let Some(shell) = shell else {
        return ReadTerminalEnvResult {
            env: colour,
            answered: true,
            warning: None,
        };
    };

    let mut base = EnvMap::new();
    for (k, v) in &options.env {
        if is_session_env(k) {
            base.insert(k.clone(), v.clone());
        }
    }

    let mut probe_env = base.clone();
    for (k, v) in &colour {
        probe_env.insert(k.clone(), v.clone());
    }
    let cwd = home_folder(base.get("HOME").map(String::as_str), &options.fallback_home);
    let login = probe.probe(&shell, &probe_env, &cwd, options.timeout_ms);

    let Some(login_values) = login.value else {
        let reason = login.reason.unwrap_or_else(|| "probe failed".to_owned());
        return ReadTerminalEnvResult {
            env: colour,
            answered: false,
            warning: Some(format!(
                "[herdr-core] terminals start without the login shell's environment: {reason}"
            )),
        };
    };

    let mut out = EnvMap::new();
    for (name, value) in login_values {
        if base.get(&name).map(String::as_str) != Some(value.as_str())
            && !is_not_settings(&name)
            && !is_session_bound(&name)
            && !is_server_env(&name)
        {
            out.insert(name, value);
        }
    }
    for (k, v) in colour {
        out.insert(k, v);
    }

    ReadTerminalEnvResult {
        env: out,
        answered: true,
        warning: None,
    }
}

/// Convenience wrapper returning only the resulting [`EnvMap`] (`loginTerminalEnv`).
#[must_use]
pub fn login_terminal_env(options: &TerminalEnvOptions, probe: &dyn LoginEnvProbe) -> EnvMap {
    read_terminal_env(options, probe).env
}

fn home_folder(home: Option<&str>, fallback: &str) -> String {
    if let Some(h) = home {
        if !h.is_empty() && Path::new(h).is_dir() {
            return h.to_owned();
        }
    }
    fallback.to_owned()
}

struct TerminalCommand {
    folder: String,
    name: &'static str,
    first: bool,
}

fn is_absolute_for_platform(path: &str, platform: Platform) -> bool {
    if platform == Platform::Win32 {
        let b = path.as_bytes();
        (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/'))
            || path.starts_with("\\\\")
            || path.starts_with('/')
    } else {
        path.starts_with('/')
    }
}

fn join_for_platform(parts: &[&str], platform: Platform) -> String {
    let sep = if platform == Platform::Win32 {
        '\\'
    } else {
        '/'
    };
    let mut out = String::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx == 0 {
            out.push_str(part.trim_end_matches(['/', '\\']));
            if out.is_empty() && part.starts_with('/') {
                out.push('/');
            }
        } else {
            let trimmed = part.trim_matches(['/', '\\']);
            if !out.ends_with(sep) && !out.is_empty() {
                out.push(sep);
            }
            out.push_str(trimmed);
        }
    }
    out
}

fn terminal_command(base: &EnvMap, platform: Platform) -> Option<TerminalCommand> {
    if let Some(app) = base.get("OVIS_TERMINAL_COMMAND_DIR") {
        if !app.is_empty() && is_absolute_for_platform(app, platform) {
            return Some(TerminalCommand {
                folder: app.clone(),
                name: if platform == Platform::Win32 {
                    "ovis.cmd"
                } else {
                    "ovis"
                },
                first: true,
            });
        }
    }
    if platform == Platform::Win32 {
        return None;
    }
    let home = base.get("HOME").filter(|h| !h.is_empty())?;
    let folder = join_for_platform(&[home, ".local", "bin"], platform);
    let file = join_for_platform(&[&folder, "ovis"], platform);
    let meta = std::fs::metadata(&file).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut handle = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(&file)
                .ok()?
        }
        #[cfg(not(unix))]
        {
            std::fs::File::open(&file).ok()?
        }
    };
    let mut head = [0u8; 256];
    let read_len = handle.read(&mut head).ok()?;
    let text = String::from_utf8_lossy(&head[..read_len]);
    if text.split('\n').nth(1) == Some(INSTALLER_MARK) {
        Some(TerminalCommand {
            folder,
            name: "ovis",
            first: false,
        })
    } else {
        None
    }
}

/// Prepends (for desktop app) or appends (for `install.sh` launcher) the `ovis` CLI directory to
/// `PATH` and sets `OVIS_CLI` (`withTerminalCommand`).
#[must_use]
pub fn with_terminal_command(terminal: &EnvMap, base: &EnvMap, platform: Platform) -> EnvMap {
    let Some(command) = terminal_command(base, platform) else {
        return terminal.clone();
    };
    let delimiter = if platform == Platform::Win32 {
        ";"
    } else {
        ":"
    };
    let given = terminal
        .get("PATH")
        .or_else(|| base.get("PATH"))
        .map(String::as_str)
        .unwrap_or("");
    let folders: Vec<&str> = if given.is_empty() {
        Vec::new()
    } else {
        given.split(delimiter).collect()
    };
    let path_entries: Vec<&str> = if command.first {
        let mut v = vec![command.folder.as_str()];
        v.extend(folders.into_iter().filter(|&f| f != command.folder));
        v
    } else if folders.contains(&command.folder.as_str()) {
        folders
    } else {
        let mut v = folders;
        v.push(command.folder.as_str());
        v
    };
    let mut out = terminal.clone();
    out.insert("PATH".to_owned(), path_entries.join(delimiter));
    out.insert(
        "OVIS_CLI".to_owned(),
        join_for_platform(&[&command.folder, command.name], platform),
    );
    out
}

/// Fits a terminal environment to the core's environment (`forCore`):
/// - Clears `NO_COLOR` (`""`) only when `core` sets it and `terminal` does not.
/// - Appends non-empty `core["PATH"]` entries not already in `terminal["PATH"]`.
#[must_use]
pub fn for_core(terminal: &EnvMap, core: &EnvMap) -> EnvMap {
    let mut env = terminal.clone();
    if !terminal.contains_key("NO_COLOR") && core.contains_key("NO_COLOR") {
        env.insert("NO_COLOR".to_owned(), String::new());
    }
    if let (Some(term_path), Some(core_path)) = (terminal.get("PATH"), core.get("PATH")) {
        if !core_path.is_empty() {
            let mut named: HashSet<String> = term_path.split(':').map(str::to_owned).collect();
            let mut parts: Vec<String> = vec![term_path.clone()];
            for dir in core_path.split(':') {
                if !dir.is_empty() && named.insert(dir.to_owned()) {
                    parts.push(dir.to_owned());
                }
            }
            env.insert("PATH".to_owned(), parts.join(":"));
        }
    }
    env
}

/// RPC abstraction used by [`core_environment`] and [`fix_core_environment`].
pub trait TerminalEnvHcClient {
    fn hello(&self) -> Result<HelloInfo, HcError>;
    fn server_status(&self) -> Result<Value, HcError>;
    fn machine_exec(
        &self,
        argv: &[String],
        timeout_secs: u64,
    ) -> Result<MachineExecResult, HcError>;
    fn server_restart(&self, environment: &EnvMap) -> Result<Value, HcError>;
}

/// Parses NUL-separated `NAME=value` entries (`/proc/<pid>/environ`, `env -0`) (`envBlock`).
#[must_use]
pub fn env_block(text: &str) -> EnvMap {
    let mut out = EnvMap::new();
    for entry in text.split('\0') {
        if let Some(eq) = entry.find('=') {
            out.insert(entry[..eq].to_owned(), entry[eq + 1..].to_owned());
        }
    }
    out
}

/// Parses macOS `ps -wwE` environment variables appended after `ps -ww`'s command line
/// (`envAfterCommand`). Returns `None` on prefix mismatch or duplicate variable names.
#[must_use]
pub fn env_after_command(command: &str, with_env: &str) -> Option<EnvMap> {
    let line = command.trim_end_matches('\n');
    let all = with_env.trim_end_matches('\n');
    if line.is_empty() || !all.starts_with(line) {
        return None;
    }
    let after = &all[line.len()..];
    let rest = after.strip_prefix(' ').unwrap_or(after);
    if rest.is_empty() {
        return Some(EnvMap::new());
    }

    let bytes = rest.as_bytes();
    let mut split_points = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b' ' && starts_with_env_assignment(&bytes[i + 1..]) {
            split_points.push(i);
        }
        i += 1;
    }

    let mut env = EnvMap::new();
    let mut start = 0usize;
    let mut count = 0usize;
    for end in split_points.into_iter().chain(std::iter::once(rest.len())) {
        let entry = &rest[start..end];
        let (key, val) = match entry.find('=') {
            Some(eq) => (entry[..eq].to_owned(), entry[eq + 1..].to_owned()),
            None => {
                // JS: `entry.slice(0, -1)` and `entry.slice(0)` when `indexOf("=") == -1`.
                let mut chars = entry.chars();
                chars.next_back();
                (chars.as_str().to_owned(), entry.to_owned())
            }
        };
        env.insert(key, val);
        count += 1;
        start = end + 1;
    }

    if env.len() == count {
        Some(env)
    } else {
        None
    }
}

fn starts_with_env_assignment(bytes: &[u8]) -> bool {
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    for &b in &bytes[1..] {
        if b == b'=' {
            return true;
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return false;
        }
    }
    false
}

/// Reads the environment a running core hands its terminals (`coreEnvironment`).
pub fn core_environment<F>(
    hc: &dyn TerminalEnvHcClient,
    mut read_proc_env: F,
    platform: Platform,
) -> Option<EnvMap>
where
    F: FnMut(i64) -> Option<EnvMap>,
{
    if platform != Platform::Win32 {
        let hello = hc.hello().ok()?;
        if hello.features.iter().any(|f| f == RESTART_ENVIRONMENT) {
            return core_exec_env(hc);
        }
    }
    let status = hc.server_status().ok()?;
    let holder_pid = status
        .get("holder")
        .and_then(|h| h.get("pid"))
        .and_then(Value::as_i64);
    let current_holder_pid = status
        .get("holders")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find_map(|h| {
                if h.get("current").and_then(Value::as_bool) == Some(true) {
                    h.get("pid").and_then(Value::as_i64)
                } else {
                    None
                }
            })
        });
    let fallback_pid = if platform == Platform::Darwin {
        None
    } else {
        status.get("pid").and_then(Value::as_i64)
    };
    let pid = holder_pid.or(current_holder_pid).or(fallback_pid);
    match pid {
        None => core_exec_env(hc),
        Some(p) => read_proc_env(p),
    }
}

fn core_exec_env(hc: &dyn TerminalEnvHcClient) -> Option<EnvMap> {
    let argv = vec!["/usr/bin/env".to_owned(), "-0".to_owned()];
    let ran = hc.machine_exec(&argv, 5).ok()?;
    if ran.code != 0 || ran.timed_out || ran.truncated {
        return None;
    }
    let bytes = BASE64.decode(ran.stdout.as_bytes()).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(env_block(&text))
}

/// Reads a Linux process's `/proc/<pid>/environ` directly (`processEnv` Linux path).
#[must_use]
pub fn read_linux_process_env(pid: i64, proc_root: &Path) -> Option<EnvMap> {
    if pid <= 0 {
        return None;
    }
    let path = proc_root.join(pid.to_string()).join("environ");
    let text = std::fs::read_to_string(path).ok()?;
    Some(env_block(&text))
}

/// Computes the environment to pass to `server.restart` when the running core has a `NO_COLOR`
/// that the user's login shell does not set (`coreEnvFix`).
#[must_use]
pub fn core_env_fix(core: &EnvMap, login: &EnvMap) -> Option<EnvMap> {
    if !core.contains_key("NO_COLOR") || login.contains_key("NO_COLOR") {
        return None;
    }
    let mut fixed = core.clone();
    fixed.shift_remove("NO_COLOR");
    if let Some(path) = for_core(login, core).get("PATH") {
        fixed.insert("PATH".to_owned(), path.clone());
    }
    fixed.retain(|name, _| !is_not_settings(name));
    if fixed.get("PATH").is_some_and(|p| !p.is_empty()) {
        Some(fixed)
    } else {
        None
    }
}

/// Restarts a running core with [`core_env_fix`] when it advertises `restart_environment`
/// (`fixCoreEnvironment`). Returns `Ok(true)` if restarted.
pub fn fix_core_environment<F>(
    hc: &dyn TerminalEnvHcClient,
    login: &EnvMap,
    mut read_core: F,
) -> Result<bool, HcError>
where
    F: FnMut(&dyn TerminalEnvHcClient) -> Option<EnvMap>,
{
    let hello = hc.hello()?;
    if !hello.features.iter().any(|f| f == RESTART_ENVIRONMENT) {
        return Ok(false);
    }
    let Some(core) = read_core(hc) else {
        return Ok(false);
    };
    let Some(environment) = core_env_fix(&core, login) else {
        return Ok(false);
    };
    let _ = hc.server_restart(&environment)?;
    Ok(true)
}

/// Adds zsh (`ZDOTDIR` / `OVIS_ZDOTDIR`) or bash (`PROMPT_COMMAND`) startup hooks so `OVIS_CLI`'s
/// folder survives shell rc files that reset `PATH` (`withShellHook`).
#[must_use]
pub fn with_shell_hook(
    terminal: &EnvMap,
    pane: &EnvMap,
    zsh_dir: &str,
    platform: Platform,
) -> EnvMap {
    if platform == Platform::Win32 || terminal.get("OVIS_CLI").is_none_or(String::is_empty) {
        return terminal.clone();
    }
    let pane_hash: HashMap<String, String> =
        pane.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let shell_path = terminal
        .get("SHELL")
        .or_else(|| pane.get("SHELL"))
        .cloned()
        .or_else(|| login_shell(&pane_hash))
        .unwrap_or_default();
    let shell = Path::new(&shell_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    let mut out = terminal.clone();
    if shell == "zsh" {
        let own = terminal
            .get("ZDOTDIR")
            .or_else(|| pane.get("ZDOTDIR"))
            .cloned();
        out.insert("ZDOTDIR".to_owned(), zsh_dir.to_owned());
        if let Some(z) = own {
            out.insert("OVIS_ZDOTDIR".to_owned(), z);
        }
        return out;
    }
    if shell == "bash" {
        let next = match terminal.get("PROMPT_COMMAND") {
            Some(existing) if !existing.is_empty() => format!("{BASH_HOOK}; {existing}"),
            _ => BASH_HOOK.to_owned(),
        };
        out.insert("PROMPT_COMMAND".to_owned(), next);
        return out;
    }
    out
}

/// Writes [`ZSH_HOOK`] to `<dir>/.zshenv` (`0o600` inside `0o700` dir on Unix) and returns `dir`
/// (`writeShellHooks`).
pub fn write_shell_hooks(dir: &str) -> Result<String, RuntimeMiscError> {
    let dir_path = Path::new(dir);
    std::fs::create_dir_all(dir_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir_path, std::fs::Permissions::from_mode(0o700))?;
    }
    let zshenv = dir_path.join(".zshenv");
    std::fs::write(&zshenv, ZSH_HOOK)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&zshenv, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(dir.to_owned())
}

/// Stateful provider matching `terminalEnvFor` in `terminal-env.ts` (writes shell hooks lazily on
/// the first terminal open).
#[derive(Debug, Clone)]
pub struct TerminalEnvProvider {
    starter: EnvMap,
    shell_hooks: Option<String>,
    written: Option<String>,
    platform: Platform,
}

impl TerminalEnvProvider {
    /// Creates a new provider (`terminalEnvFor`).
    #[must_use]
    pub fn new(starter: EnvMap, shell_hooks: Option<String>, platform: Platform) -> Self {
        Self {
            starter,
            shell_hooks,
            written: None,
            platform,
        }
    }

    /// Resolves the environment for one newly opened terminal.
    pub fn resolve<F>(
        &mut self,
        terminal: &EnvMap,
        mut read_core: F,
    ) -> Result<EnvMap, RuntimeMiscError>
    where
        F: FnMut() -> Option<EnvMap>,
    {
        let running = read_core().unwrap_or_else(|| self.starter.clone());
        let mut base_for_cmd = self.starter.clone();
        if let Some(p) = running.get("PATH").or_else(|| self.starter.get("PATH")) {
            base_for_cmd.insert("PATH".to_owned(), p.clone());
        }
        let env =
            with_terminal_command(&for_core(terminal, &running), &base_for_cmd, self.platform);
        let Some(hooks_dir) = self.shell_hooks.clone() else {
            return Ok(env);
        };
        if !env.contains_key("OVIS_CLI") {
            return Ok(env);
        }
        let written = match &self.written {
            Some(dir) => dir.clone(),
            None => {
                let dir = write_shell_hooks(&hooks_dir)?;
                self.written = Some(dir.clone());
                dir
            }
        };
        let mut pane = self.starter.clone();
        for (k, v) in &running {
            pane.insert(k.clone(), v.clone());
        }
        Ok(with_shell_hook(&env, &pane, &written, self.platform))
    }
}

/// Cache for `userTerminalEnv` / `answeredTerminalEnv`, keyed by `HOME\0SHELL`.
#[derive(Debug, Default, Clone)]
pub struct UserTerminalEnvCache {
    read: HashMap<String, EnvMap>,
}

impl UserTerminalEnvCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn login_key(env: &EnvMap) -> String {
        let home = env.get("HOME").map(String::as_str).unwrap_or("");
        let shell = env.get("SHELL").map(String::as_str).unwrap_or("");
        format!("{home}\0{shell}")
    }

    /// Returns the cached login environment for `options.env`, or probes and caches it when the
    /// login shell answers (`userTerminalEnv`).
    pub fn user_terminal_env(
        &mut self,
        options: &TerminalEnvOptions,
        probe: &dyn LoginEnvProbe,
    ) -> ReadTerminalEnvResult {
        let key = Self::login_key(&options.env);
        if let Some(kept) = self.read.get(&key) {
            return ReadTerminalEnvResult {
                env: kept.clone(),
                answered: true,
                warning: None,
            };
        }
        let found = read_terminal_env(options, probe);
        if found.answered {
            self.read.insert(key, found.env.clone());
        }
        found
    }

    /// Returns the cached environment if the login shell answered for `env`, else `None`
    /// (`answeredTerminalEnv`).
    #[must_use]
    pub fn answered_terminal_env(&self, env: &EnvMap) -> Option<EnvMap> {
        self.read.get(&Self::login_key(env)).cloned()
    }
}

/// Computes the environment `hc connect` runs in (`coreStartEnv`): `base` overlaid with
/// `with_terminal_command(for_core(terminal, base), base)` excluding `HOME`, `HC_*`, and `XDG_*`.
#[must_use]
pub fn core_start_env(base: &EnvMap, terminal: &EnvMap, platform: Platform) -> EnvMap {
    let fitted = with_terminal_command(&for_core(terminal, base), base, platform);
    let mut out = base.clone();
    for (name, value) in fitted {
        if !is_core_place(&name) {
            out.insert(name, value);
        }
    }
    out
}

/// Returns the current host [`Platform`].
#[must_use]
pub const fn current_platform() -> Platform {
    Platform::current()
}

/// Builds the JSON params `{ "environment": ... }` used for `server.restart`.
#[must_use]
pub fn server_restart_params(environment: &EnvMap) -> Value {
    json!({ "environment": environment })
}
