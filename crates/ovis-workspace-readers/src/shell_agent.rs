//! Shell-launched agent detection, login-shell PATH/alias/env probing,
//! cross-shell quoting (POSIX, PowerShell 5.1/7, cmd.exe), and pane launch orchestration.
//!
//! Direct port of `ovis/server/shell-agent.ts`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use js_blank::js_trim;
use ovis_file_reader::user_home::{EnvLookup, user_home};
use ovis_herdr_client::HerdrError;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ShellAgentError;
use crate::files::current_time_ms;

/// Names of shell-started agents not launched via `herdr agent start`.
pub const SHELL_AGENTS: &[&str] = &[];
const WINDOWS_SHELL_AGENTS: &[&str] = &[];

/// Environment marker set in every shell launched by [`agent_path_probe`].
pub const PATH_PROBE_MARKER: &str = "OVIS_PATH_PROBE";
/// Interactive login shell timeout in milliseconds (`10 s`).
pub const INTERACTIVE_TIMEOUT_MS: u64 = 10_000;
/// Minimum gap in milliseconds between interactive profile rereads (`5 s`).
pub const REREAD_GAP_MS: u64 = 5_000;

const LOGIN_PATH_START: &str = "__OVIS_LOGIN_PATH__";
const LOGIN_PATH_END: &str = "__OVIS_LOGIN_PATH_END__";
const LOGIN_PATH_SCRIPT: &str =
    "printf '\\n%s\\n' __OVIS_LOGIN_PATH__; printenv PATH; printf '%s\\n' __OVIS_LOGIN_PATH_END__";

const ALIASES_START: &str = "__OVIS_ALIASES__";
const ALIASES_END: &str = "__OVIS_ALIASES_END__";
const ALIAS_NAME: &str = "__OVIS_ALIAS__";

const LOGIN_ENV_START: &str = "__OVIS_LOGIN_ENV__";
const LOGIN_ENV_END: &str = "__OVIS_LOGIN_ENV_END__";

/// Retained agent binary names queried for shell aliases (single source of truth in `ovis-agent-rules`).
pub const CATALOG_NAMES: &[&str] = ovis_agent_rules::agent_identity::RETAINED_ENGINES;

/// Returns `true` if `kind` is one of [`SHELL_AGENTS`].
#[must_use]
pub fn is_shell_agent_kind(kind: &str) -> bool {
    SHELL_AGENTS.contains(&kind)
}

fn shell_agent_on_platform(kind: &str, platform: &str) -> bool {
    platform != "win32" || WINDOWS_SHELL_AGENTS.contains(&kind)
}

/// Dispatch process argv matching for a shell-started agent `kind`.
#[must_use]
pub fn is_shell_agent_process<S: AsRef<str>>(_kind: &str, _argv: &[S]) -> bool {
    false
}

/// Check whether `path` is a regular executable file on the local filesystem.
#[must_use]
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Search `path_env` (colon-separated on Unix, semicolon-separated on Windows) for `binary`.
#[must_use]
pub fn which_in_path(binary: &str, platform: &str, path_env: &str) -> Option<String> {
    if binary.is_empty() {
        return None;
    }
    let sep = if platform == "win32" { ';' } else { ':' };
    for dir in path_env.split(sep) {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
        if platform == "win32" {
            for ext in [".exe", ".cmd", ".bat"] {
                let with_ext = Path::new(dir).join(format!("{binary}{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

/// Locate a shell-started agent executable on `path` for `platform`.
#[must_use]
pub fn shell_agent_executable(kind: &str, platform: &str, path: &str) -> Option<String> {
    if !shell_agent_on_platform(kind, platform) {
        return None;
    }
    which_in_path(kind, platform, path)
}

/// Resolve the user's login shell from `env["SHELL"]` or optional account shell fallback.
#[must_use]
pub fn login_shell_with_account(
    env: &HashMap<String, String>,
    account_shell: Option<&str>,
) -> Option<String> {
    let candidates = [env.get("SHELL").map(String::as_str), account_shell];
    for shell in candidates.into_iter().flatten() {
        if !shell.is_empty()
            && Path::new(shell).is_absolute()
            && is_executable_file(Path::new(shell))
        {
            return Some(shell.to_owned());
        }
    }
    None
}

/// Resolve the user's login shell from `env["SHELL"]` (and `/etc/passwd` via `HOME`/`USER` if absent).
#[must_use]
pub fn login_shell(env: &HashMap<String, String>) -> Option<String> {
    login_shell_with_account(env, None)
}

/// Parse PATH printed between `__OVIS_LOGIN_PATH__` and `__OVIS_LOGIN_PATH_END__`.
#[must_use]
pub fn parse_login_path(output: &str) -> Option<String> {
    let lines: Vec<&str> = output
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let start = lines.iter().rposition(|&line| line == LOGIN_PATH_START)?;
    if lines.get(start + 2).copied() != Some(LOGIN_PATH_END) {
        return None;
    }
    let path = js_trim(lines.get(start + 1).copied()?);
    if path.is_empty() {
        None
    } else {
        Some(path.to_owned())
    }
}

/// Parse alias definitions printed between `__OVIS_ALIASES__` and `__OVIS_ALIASES_END__`.
#[must_use]
pub fn parse_login_aliases(output: &str, home: &str) -> IndexMap<String, String> {
    static SAFE_WORD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let safe_word = SAFE_WORD_RE.get_or_init(|| Regex::new(r"^~?/[\w./+@%,:-]*$").ok());

    let lines: Vec<&str> = output
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let Some(start) = lines.iter().rposition(|&l| l == ALIASES_START) else {
        return IndexMap::new();
    };
    let Some(end) = lines.iter().rposition(|&l| l == ALIASES_END) else {
        return IndexMap::new();
    };
    if end < start {
        return IndexMap::new();
    }
    let mut aliases = IndexMap::new();
    let mut current_name: Option<&str> = None;
    let prefix = format!("{ALIAS_NAME} ");
    for &line in &lines[start + 1..end] {
        if let Some(rest) = line.strip_prefix(&prefix) {
            current_name = Some(rest);
            continue;
        }
        let Some(name) = current_name else {
            continue;
        };
        if aliases.contains_key(name) {
            continue;
        }
        let body = line.strip_prefix("alias ").unwrap_or(line);
        let Some((lhs, rhs)) = body.split_once('=') else {
            continue;
        };
        if lhs != name {
            continue;
        }
        let word = if rhs.len() >= 2 && rhs.starts_with('\'') && rhs.ends_with('\'') {
            let inner = &rhs[1..rhs.len() - 1];
            if inner.contains('\'') { rhs } else { inner }
        } else {
            rhs
        };
        if !safe_word.as_ref().is_some_and(|re| re.is_match(word)) {
            continue;
        }
        if word.starts_with('/') {
            aliases.insert(name.to_owned(), word.to_owned());
        } else if let Some(rel) = word.strip_prefix("~/")
            && Path::new(home).is_absolute()
        {
            let joined = Path::new(home).join(rel).to_string_lossy().into_owned();
            aliases.insert(name.to_owned(), joined);
        }
    }
    aliases
}

/// Parse environment JSON printed between `\n__OVIS_LOGIN_ENV__\n` and `\n__OVIS_LOGIN_ENV_END__\n`.
#[must_use]
pub fn parse_login_env(output: &str) -> Option<IndexMap<String, String>> {
    let start_marker = format!("\n{LOGIN_ENV_START}\n");
    let end_marker = format!("\n{LOGIN_ENV_END}\n");
    let start = output.rfind(&start_marker)?;
    let end = output.rfind(&end_marker)?;
    if end < start {
        return None;
    }
    let json_slice = &output[start + start_marker.len()..end];
    let parsed: Value = serde_json::from_str(json_slice).ok()?;
    let obj = parsed.as_object()?;
    let mut env = IndexMap::new();
    for (k, v) in obj {
        if let Some(val_str) = v.as_str()
            && is_shell_var_name(k)
        {
            env.insert(k.clone(), val_str.to_owned());
        }
    }
    Some(env)
}

fn is_shell_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_safe_alias_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Build the zsh/bash alias probe snippet for validated binary names.
#[must_use]
pub fn alias_script(names: &[String]) -> String {
    let mut out = format!("printf '%s\\n' {ALIASES_START}; ");
    for name in names {
        out.push_str(&format!(
            "printf '%s\\n' '{ALIAS_NAME} {name}'; alias {name} || true; "
        ));
    }
    out.push_str(&format!("printf '%s\\n' {ALIASES_END}"));
    out
}

/// Build the login-env probe script using `runtime`.
#[must_use]
pub fn login_env_script(runtime: &str, compiled: bool) -> String {
    let prefix = if compiled { "env BUN_BE_BUN=1 " } else { "" };
    format!(
        "printf '\\n%s\\n' {LOGIN_ENV_START}; {prefix}'{runtime}' --no-env-file --config=/dev/null -e 'process.stdout.write(JSON.stringify(process.env))'; printf '\\n%s\\n' {LOGIN_ENV_END}"
    )
}

/// Result of a login-shell PATH probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LoginPathResult {
    Found {
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        aliases: Option<IndexMap<String, String>>,
    },
    Missed {
        path: Option<String>,
        reason: String,
    },
}

impl LoginPathResult {
    /// Construct a successful PATH result.
    #[must_use]
    pub fn found(path: String, aliases: Option<IndexMap<String, String>>) -> Self {
        let filtered = aliases.filter(|m| !m.is_empty());
        Self::Found {
            path,
            aliases: filtered,
        }
    }

    /// Construct a failed PATH result with `reason`.
    #[must_use]
    pub fn missed(reason: impl Into<String>) -> Self {
        Self::Missed {
            path: None,
            reason: reason.into(),
        }
    }

    /// Return the resolved PATH if found.
    #[must_use]
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Found { path, .. } => Some(path.as_str()),
            Self::Missed { .. } => None,
        }
    }

    /// Return the failure reason if missed.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Found { .. } => None,
            Self::Missed { reason, .. } => Some(reason.as_str()),
        }
    }

    /// Return aliases if found and non-empty.
    #[must_use]
    pub fn aliases(&self) -> Option<&IndexMap<String, String>> {
        match self {
            Self::Found { aliases, .. } => aliases.as_ref(),
            Self::Missed { .. } => None,
        }
    }
}

/// Result of [`login_env_probe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginEnvResult {
    Found(IndexMap<String, String>),
    Missed { reason: String },
}

/// Configuration for running a login shell probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginShellOptions {
    pub shell: String,
    pub env: HashMap<String, String>,
    pub cwd: Option<String>,
    pub timeout_ms: u64,
    pub max_bytes: usize,
    pub grace_ms: u64,
    pub interactive: bool,
}

impl LoginShellOptions {
    /// Create options with defaults matching `shell-agent.ts` (`timeout_ms = 2000`, `max_bytes = 64 KiB`, `grace_ms = 500`).
    #[must_use]
    pub fn new(shell: impl Into<String>) -> Self {
        Self {
            shell: shell.into(),
            env: std::env::vars().collect(),
            cwd: None,
            timeout_ms: 2_000,
            max_bytes: 64 * 1024,
            grace_ms: 500,
            interactive: false,
        }
    }
}

/// Raw outcome of invoking a login shell command via [`ShellProbeRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellProbeOutcome {
    Exited { code: Option<i32>, stdout: String },
    SpawnError { message: String },
    TimedOut { timeout_ms: u64 },
    OutputOverflow { max_bytes: usize },
    Aborted,
}

/// Injectable execution trait for running login-shell probe scripts without shell concatenation.
pub trait ShellProbeRunner: Send + Sync {
    /// Run `options.shell` with `["-l", "-c", script]` or `["-l", "-i", "-c", script]`.
    fn run_shell_probe(&self, options: &LoginShellOptions, script: &str) -> ShellProbeOutcome;
}

/// Default [`ShellProbeRunner`] spawning `options.shell` directly via [`std::process::Command`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemShellProbeRunner;

impl ShellProbeRunner for SystemShellProbeRunner {
    fn run_shell_probe(&self, options: &LoginShellOptions, script: &str) -> ShellProbeOutcome {
        let mut cmd = Command::new(&options.shell);
        if options.interactive {
            cmd.args(["-l", "-i", "-c", script]);
        } else {
            cmd.args(["-l", "-c", script]);
        }
        cmd.env_clear();
        cmd.envs(&options.env);
        if let Some(cwd) = &options.cwd {
            cmd.current_dir(cwd);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let code_str = err
                    .raw_os_error()
                    .map(|c| {
                        if c == libc::ENOENT {
                            "ENOENT".to_owned()
                        } else if c == libc::EACCES {
                            "EACCES".to_owned()
                        } else {
                            err.to_string()
                        }
                    })
                    .unwrap_or_else(|| err.to_string());
                return ShellProbeOutcome::SpawnError { message: code_str };
            }
        };

        let overflow = Arc::new(AtomicBool::new(false));
        let total_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_bytes = options.max_bytes;

        let stdout_handle = child.stdout.take().map(|mut reader| {
            let overflow = Arc::clone(&overflow);
            let total = Arc::clone(&total_bytes);
            thread::spawn(move || {
                let mut out = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let new_total = total.fetch_add(n, Ordering::SeqCst) + n;
                            if new_total > max_bytes {
                                overflow.store(true, Ordering::SeqCst);
                                break;
                            }
                            out.extend_from_slice(&buf[..n]);
                        }
                    }
                }
                out
            })
        });

        let stderr_handle = child.stderr.take().map(|mut reader| {
            let overflow = Arc::clone(&overflow);
            let total = Arc::clone(&total_bytes);
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let new_total = total.fetch_add(n, Ordering::SeqCst) + n;
                            if new_total > max_bytes {
                                overflow.store(true, Ordering::SeqCst);
                                break;
                            }
                        }
                    }
                }
            })
        });

        let deadline = Instant::now() + Duration::from_millis(options.timeout_ms);
        let mut timed_out = false;
        let exit_code = loop {
            if overflow.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            match child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break None,
            }
        };

        let stdout_bytes = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if let Some(h) = stderr_handle {
            let _ = h.join();
        }

        if overflow.load(Ordering::SeqCst) {
            return ShellProbeOutcome::OutputOverflow { max_bytes };
        }
        if timed_out {
            return ShellProbeOutcome::TimedOut {
                timeout_ms: options.timeout_ms,
            };
        }
        ShellProbeOutcome::Exited {
            code: exit_code,
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        }
    }
}

struct HashMapEnv<'a>(&'a HashMap<String, String>);

impl EnvLookup for HashMapEnv<'_> {
    fn get_var(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }
}

/// Return the profile files watched for revision changes for `shell` (`shellProfiles`).
#[must_use]
pub fn shell_profiles(shell: &str, env: &HashMap<String, String>) -> Vec<String> {
    let home = user_home(&HashMapEnv(env), "linux");
    let files = |dir: &str, names: &[&str]| -> Vec<String> {
        if !dir.is_empty() && Path::new(dir).is_absolute() {
            names
                .iter()
                .map(|n| Path::new(dir).join(n).to_string_lossy().into_owned())
                .collect()
        } else {
            Vec::new()
        }
    };
    let base = Path::new(shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    match base {
        "zsh" => {
            let dir = env
                .get("ZDOTDIR")
                .filter(|s| !s.is_empty())
                .map(String::as_str)
                .unwrap_or(&home);
            files(dir, &[".zshenv", ".zprofile", ".zshrc", ".zlogin"])
        }
        "bash" => files(
            &home,
            &[".bash_profile", ".bash_login", ".profile", ".bashrc"],
        ),
        "fish" => {
            let config_dir = match env.get("XDG_CONFIG_HOME") {
                Some(cfg) if !cfg.is_empty() && Path::new(cfg).is_absolute() => cfg.clone(),
                _ if Path::new(&home).is_absolute() => Path::new(&home)
                    .join(".config")
                    .to_string_lossy()
                    .into_owned(),
                _ => String::new(),
            };
            files(
                &config_dir,
                &["fish/config.fish", "fish/fish_variables", "fish/conf.d"],
            )
        }
        _ => files(&home, &[".profile"]),
    }
}

/// Trait implemented by login PATH probes (simple, interactive+login, or test doubles).
pub trait LoginPathProbe {
    /// Execute or return cached PATH probe result.
    fn probe(&mut self, profile_revision: Option<u64>) -> LoginPathResult;

    /// Check shell profile mtimes and return the current monotonic revision, if supported.
    fn profile_revision(&mut self) -> Option<u64> {
        None
    }

    /// Force the next probe to re-read interactive profiles.
    fn reread(&mut self) {}

    /// Last interactive shell failure reason, if any.
    fn problem(&self) -> Option<String> {
        None
    }
}

fn run_login_shell_probe<T, F>(
    options: &LoginShellOptions,
    script: &str,
    read: F,
    what: &str,
    runner: &dyn ShellProbeRunner,
) -> Result<T, String>
where
    F: FnOnce(&str) -> Option<T>,
{
    match runner.run_shell_probe(options, script) {
        ShellProbeOutcome::Aborted => Err(format!("{} -l was stopped", options.shell)),
        ShellProbeOutcome::SpawnError { message } => {
            Err(format!("{} could not run: {message}", options.shell))
        }
        ShellProbeOutcome::TimedOut { timeout_ms } => Err(format!(
            "{} -l timed out after {timeout_ms} ms",
            options.shell
        )),
        ShellProbeOutcome::OutputOverflow { max_bytes } => Err(format!(
            "{} -l printed over {max_bytes} bytes",
            options.shell
        )),
        ShellProbeOutcome::Exited { code, stdout } => {
            if code != Some(0) {
                let detail = match code {
                    Some(c) => format!("exit {c}"),
                    None => "SIGKILL".to_owned(),
                };
                return Err(format!("{} -l ended with {detail}", options.shell));
            }
            read(&stdout).ok_or_else(|| {
                format!("{} -l printed no {what} between its markers", options.shell)
            })
        }
    }
}

/// Single-shot login shell PATH (and optional alias) probe (`loginPathProbe`).
pub struct SimpleLoginPathProbe<R: ShellProbeRunner> {
    options: LoginShellOptions,
    aliases: Vec<String>,
    runner: R,
}

/// Construct a [`SimpleLoginPathProbe`].
#[must_use]
pub fn login_path_probe<R: ShellProbeRunner>(
    options: LoginShellOptions,
    aliases: Vec<String>,
    runner: R,
) -> SimpleLoginPathProbe<R> {
    SimpleLoginPathProbe {
        options,
        aliases,
        runner,
    }
}

impl<R: ShellProbeRunner> LoginPathProbe for SimpleLoginPathProbe<R> {
    fn probe(&mut self, _profile_revision: Option<u64>) -> LoginPathResult {
        let base = Path::new(&self.options.shell)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let names: Vec<String> = if matches!(base, "zsh" | "bash") {
            self.aliases
                .iter()
                .filter(|n| is_safe_alias_name(n))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let home = user_home(&HashMapEnv(&self.options.env), "linux");
        let script = if names.is_empty() {
            LOGIN_PATH_SCRIPT.to_owned()
        } else {
            format!("{LOGIN_PATH_SCRIPT}; {}", alias_script(&names))
        };
        match run_login_shell_probe(
            &self.options,
            &script,
            |output| {
                let path = parse_login_path(output)?;
                let aliases = parse_login_aliases(output, &home);
                Some((path, aliases))
            },
            "PATH",
            &self.runner,
        ) {
            Ok((path, aliases)) => LoginPathResult::found(path, Some(aliases)),
            Err(reason) => LoginPathResult::missed(reason),
        }
    }
}

/// Combined interactive + plain login shell PATH probe with profile mtime revision tracking (`agentPathProbe`).
pub struct AgentPathProbe<R: ShellProbeRunner + Clone> {
    interactive: SimpleLoginPathProbe<R>,
    login: SimpleLoginPathProbe<R>,
    gap_ms: u64,
    profiles: Vec<String>,
    mtimes: HashMap<String, Option<u128>>,
    revision: u64,
    kept: Option<LoginPathResult>,
    stale: bool,
    ended_at: Option<u64>,
    read_revision: Option<u64>,
}

/// Construct an [`AgentPathProbe`] with explicit options, reread gap, aliases, and runner.
#[must_use]
pub fn agent_path_probe<R: ShellProbeRunner + Clone>(
    options: LoginShellOptions,
    reread_gap_ms: Option<u64>,
    aliases: Option<Vec<String>>,
    runner: R,
) -> AgentPathProbe<R> {
    let mut env = options.env.clone();
    env.insert(PATH_PROBE_MARKER.to_owned(), "1".to_owned());
    let profiles = shell_profiles(&options.shell, &env);

    let mut interactive_opts = options.clone();
    interactive_opts.env = env.clone();
    interactive_opts.interactive = true;
    if interactive_opts.timeout_ms == 2_000 {
        interactive_opts.timeout_ms = INTERACTIVE_TIMEOUT_MS;
    }

    let mut login_opts = options;
    login_opts.env = env;
    login_opts.interactive = false;

    let alias_list =
        aliases.unwrap_or_else(|| CATALOG_NAMES.iter().map(|s| (*s).to_owned()).collect());
    AgentPathProbe {
        interactive: login_path_probe(interactive_opts, alias_list, runner.clone()),
        login: login_path_probe(login_opts, Vec::new(), runner),
        gap_ms: reread_gap_ms.unwrap_or(REREAD_GAP_MS),
        profiles,
        mtimes: HashMap::new(),
        revision: 0,
        kept: None,
        stale: false,
        ended_at: None,
        read_revision: None,
    }
}

/// Construct a default [`AgentPathProbe`] backed by [`SystemShellProbeRunner`].
#[must_use]
pub fn default_agent_path_probe(shell: &str) -> AgentPathProbe<SystemShellProbeRunner> {
    agent_path_probe(
        LoginShellOptions::new(shell),
        None,
        None,
        SystemShellProbeRunner,
    )
}

impl<R: ShellProbeRunner + Clone> AgentPathProbe<R> {
    fn check_profiles(&mut self) -> u64 {
        for file in &self.profiles {
            let mtime = match fs::metadata(file) {
                Ok(meta) => meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos()),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    None
                }
                Err(_) => continue,
            };
            if let Some(prev) = self.mtimes.get(file)
                && *prev != mtime
            {
                self.revision = self.revision.saturating_add(1);
            }
            self.mtimes.insert(file.clone(), mtime);
        }
        self.revision
    }

    fn run_interactive(&mut self) -> LoginPathResult {
        self.read_revision = Some(self.revision);
        let result = self.interactive.probe(None);
        self.ended_at = Some(current_time_ms());
        self.kept = Some(result.clone());
        result
    }
}

impl<R: ShellProbeRunner + Clone> LoginPathProbe for AgentPathProbe<R> {
    fn profile_revision(&mut self) -> Option<u64> {
        Some(self.check_profiles())
    }

    fn reread(&mut self) {
        self.stale = true;
    }

    fn problem(&self) -> Option<String> {
        self.kept
            .as_ref()
            .and_then(|res| res.reason().map(str::to_owned))
    }

    fn probe(&mut self, wanted: Option<u64>) -> LoginPathResult {
        let reread = wanted.is_some() && self.stale;
        if reread {
            self.stale = false;
        }
        let effective_wanted = match wanted {
            Some(v) => Some(v),
            None if self.kept.is_none() => {
                self.check_profiles();
                None
            }
            None => None,
        };
        let profile_changed = effective_wanted
            .zip(self.read_revision)
            .is_some_and(|(w, r)| w > r);

        let shown = if reread || profile_changed {
            self.run_interactive()
        } else if let Some(kept) = self.kept.clone() {
            if kept.path().is_none()
                && self
                    .ended_at
                    .is_some_and(|end| current_time_ms() >= end.saturating_add(self.gap_ms))
            {
                self.run_interactive()
            } else {
                kept
            }
        } else {
            self.run_interactive()
        };

        let plain = self.login.probe(None);
        if shown.path().is_none() && plain.path().is_none() {
            let reason = format!(
                "{}; interactive: {}",
                plain.reason().unwrap_or("unknown"),
                shown.reason().unwrap_or("unknown")
            );
            return LoginPathResult::missed(reason);
        }
        let mut named = HashSet::new();
        let mut merged = Vec::new();
        for part in [shown.path(), plain.path()].into_iter().flatten() {
            for dir in part.split(':') {
                if named.insert(dir.to_owned()) {
                    merged.push(dir);
                }
            }
        }
        let path = merged.join(":");
        let aliases = if shown.path().is_some() {
            shown.aliases().cloned()
        } else {
            None
        };
        LoginPathResult::found(path, aliases)
    }
}

/// Probe the login shell's full environment as JSON (`loginEnvProbe`).
#[must_use]
pub fn login_env_probe(
    mut options: LoginShellOptions,
    runtime: &str,
    compiled: bool,
    runner: &dyn ShellProbeRunner,
) -> LoginEnvResult {
    if runtime.contains('\'') {
        return LoginEnvResult::Missed {
            reason: format!("{runtime} cannot be quoted for the login shell"),
        };
    }
    if options.max_bytes == 64 * 1024 {
        options.max_bytes = 256 * 1024;
    }
    let script = login_env_script(runtime, compiled);
    match run_login_shell_probe(&options, &script, parse_login_env, "environment", runner) {
        Ok(env) => LoginEnvResult::Found(env),
        Err(reason) => LoginEnvResult::Missed { reason },
    }
}

/// Caching locator for [`SHELL_AGENTS`] combining service PATH and login-shell PATH (`ShellAgentLocator`).
pub struct ShellAgentLocator<P: LoginPathProbe> {
    platform: String,
    service_path: Box<dyn Fn() -> String + Send + Sync>,
    probe: Option<P>,
    ttl_ms: u64,
    now: Box<dyn Fn() -> u64 + Send + Sync>,
    found: HashMap<String, String>,
    login_path: Option<String>,
    checked_at: Option<u64>,
    checked_revision: Option<u64>,
    last_failure: Option<String>,
    failure_log: Vec<String>,
    stopped: bool,
}

impl<P: LoginPathProbe> ShellAgentLocator<P> {
    /// Create a new [`ShellAgentLocator`].
    #[must_use]
    pub fn new(
        platform: impl Into<String>,
        service_path: Box<dyn Fn() -> String + Send + Sync>,
        probe: Option<P>,
        ttl_ms: u64,
        now: Box<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        let platform_str = platform.into();
        let effective_probe = if platform_str == "win32" { None } else { probe };
        Self {
            platform: platform_str,
            service_path,
            probe: effective_probe,
            ttl_ms,
            now,
            found: HashMap::new(),
            login_path: None,
            checked_at: None,
            checked_revision: None,
            last_failure: None,
            failure_log: Vec::new(),
            stopped: false,
        }
    }

    /// Recorded deduplicated failure messages (for diagnostics/testing).
    #[must_use]
    pub fn failure_log(&self) -> &[String] {
        &self.failure_log
    }

    /// Look up the executable path for `kind`, refreshing the login-shell PATH if stale.
    pub fn executable(&mut self, kind: &str, check_profile: bool) -> Option<String> {
        if !is_shell_agent_kind(kind) || !shell_agent_on_platform(kind, &self.platform) {
            return None;
        }
        let own = shell_agent_executable(kind, &self.platform, &(self.service_path)());
        if own.is_some() || self.probe.is_none() {
            return own;
        }
        self.ensure_fresh(check_profile);
        if let Some(found) = self.found.get(kind) {
            return if is_executable_file(Path::new(found)) {
                Some(found.clone())
            } else {
                None
            };
        }
        let late = self
            .login_path
            .as_deref()
            .and_then(|p| which_in_path(kind, &self.platform, p))?;
        if !Path::new(&late).is_absolute() || !is_executable_file(Path::new(&late)) {
            return None;
        }
        self.found.insert(kind.to_owned(), late.clone());
        Some(late)
    }

    /// Force a fresh login-shell probe.
    pub fn refresh(&mut self, interactive: bool) {
        if self.probe.is_none() || self.stopped {
            return;
        }
        if interactive && let Some(probe) = &mut self.probe {
            probe.reread();
        }
        let wanted = self
            .probe
            .as_mut()
            .and_then(LoginPathProbe::profile_revision);
        self.run_lookup(wanted);
    }

    /// Stop the locator; prevents future probes.
    pub fn stop(&mut self) {
        self.stopped = true;
    }

    fn ensure_fresh(&mut self, check_profile: bool) {
        if self.stopped {
            return;
        }
        let wanted = if check_profile {
            self.probe
                .as_mut()
                .and_then(LoginPathProbe::profile_revision)
        } else {
            None
        };
        if self.stopped {
            return;
        }
        let changed = match (wanted, self.checked_revision) {
            (Some(w), Some(r)) => w > r,
            (Some(_), None) => false,
            _ => false,
        };
        if !changed
            && let Some(checked_at) = self.checked_at
            && (self.now)().saturating_sub(checked_at) < self.ttl_ms
        {
            return;
        }
        self.run_lookup(wanted);
    }

    fn run_lookup(&mut self, wanted: Option<u64>) {
        if let Some(w) = wanted {
            self.checked_revision = Some(self.checked_revision.map_or(w, |r| r.max(w)));
        }
        let svc_path = (self.service_path)();
        let missing: Vec<&str> = SHELL_AGENTS
            .iter()
            .copied()
            .filter(|kind| {
                shell_agent_on_platform(kind, &self.platform)
                    && shell_agent_executable(kind, &self.platform, &svc_path).is_none()
            })
            .collect();
        let mut found = HashMap::new();
        let result = if missing.is_empty() {
            None
        } else {
            self.probe.as_mut().map(|p| p.probe(wanted))
        };
        if self.stopped {
            return;
        }
        let login_path: Option<String> =
            result.as_ref().and_then(|res| res.path()).and_then(|raw| {
                let abs_entries: Vec<&str> = raw
                    .split(':')
                    .filter(|entry| !entry.is_empty() && Path::new(entry).is_absolute())
                    .collect();
                if abs_entries.is_empty() {
                    None
                } else {
                    Some(abs_entries.join(":"))
                }
            });
        if let Some(ref lp) = login_path {
            for kind in missing {
                if let Some(exe) = which_in_path(kind, &self.platform, lp)
                    && Path::new(&exe).is_absolute()
                    && is_executable_file(Path::new(&exe))
                {
                    found.insert(kind.to_owned(), exe);
                }
            }
        }
        self.found = found;
        self.login_path = login_path;
        self.checked_at = Some((self.now)());
        if let Some(res) = result {
            let failure = res.reason().map(str::to_owned);
            if let Some(ref reason) = failure
                && self.last_failure.as_deref() != Some(reason.as_str())
            {
                self.failure_log.push(format!(
                    "shell agents: no login-shell PATH ({reason}); shell-started agents are looked up on this server's PATH alone"
                ));
            }
            self.last_failure = failure;
        }
    }
}

/// Quote a word as a POSIX single-quoted literal.
fn posix_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// Quote a value as a PowerShell single-quoted literal (`server/powershell.ts`).
///
/// Doubles ASCII `'` and curly single quotes U+2018..=U+201B; rejects CR, LF, and NUL.
pub fn ps_quote(value: &str) -> Result<String, ShellAgentError> {
    if value.contains(['\r', '\n', '\0']) {
        return Err(ShellAgentError::InvalidPowerShellLiteral);
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        out.push(ch);
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(ch);
        }
    }
    out.push('\'');
    Ok(out)
}

/// Quote an argument for `cmd.exe` (`cmdQuote`).
///
/// Rejects `"`, `%`, `\r`, `\n`; doubles trailing backslashes before the closing quote.
pub fn cmd_quote(word: &str) -> Result<String, ShellAgentError> {
    if word.contains(['"', '%', '\r', '\n']) {
        return Err(ShellAgentError::InvalidCmdArgument);
    }
    let trailing_bs = word.bytes().rev().take_while(|&b| b == b'\\').count();
    let mut out = String::with_capacity(word.len() + trailing_bs + 2);
    out.push('"');
    out.push_str(word);
    for _ in 0..trailing_bs {
        out.push('\\');
    }
    out.push('"');
    Ok(out)
}

/// Shell family running in a Herdr pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneShell {
    Posix,
    Powershell,
    Cmd,
}

/// Returns `true` if `argv` is an interactive/login POSIX shell with no command or script (`plainPosixShell`).
#[must_use]
pub fn plain_posix_shell<S: AsRef<str>>(argv: &[S]) -> bool {
    static POSIX_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let posix_re = POSIX_RE
        .get_or_init(|| Regex::new(r"(?:^|/)-?(?:sh|bash|dash|zsh|ksh|mksh|ash|fish)$").ok());
    let first = argv.first().map(AsRef::as_ref).unwrap_or("");
    if !posix_re.as_ref().is_some_and(|re| re.is_match(first)) {
        return false;
    }
    const FLAGS: [&str; 5] = ["-l", "--login", "-i", "--noprofile", "--norc"];
    argv.iter().skip(1).all(|arg| {
        let s = arg.as_ref();
        FLAGS.contains(&s) || matches!(s, "-il" | "-li" | "-ii" | "-ll")
    })
}

/// Identify a pane's shell family from its foreground program `argv0`.
#[must_use]
pub fn pane_shell(argv0: &str) -> PaneShell {
    let name = argv0
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "powershell.exe" | "pwsh.exe" | "powershell" | "pwsh"
    ) {
        PaneShell::Powershell
    } else if name == "cmd.exe" {
        PaneShell::Cmd
    } else {
        PaneShell::Posix
    }
}

/// Build an executable command line for `shell` (`shellCommandLine`).
pub fn shell_command_line(
    shell: PaneShell,
    executable: &str,
    args: &[&str],
) -> Result<String, ShellAgentError> {
    match shell {
        PaneShell::Powershell => {
            let mut parts = Vec::with_capacity(args.len() + 2);
            parts.push("&".to_owned());
            parts.push(ps_quote(executable)?);
            for arg in args {
                parts.push(ps_quote(arg)?);
            }
            Ok(parts.join(" "))
        }
        PaneShell::Cmd => {
            let mut parts = Vec::with_capacity(args.len() + 1);
            parts.push(cmd_quote(executable)?);
            for arg in args {
                parts.push(cmd_quote(arg)?);
            }
            Ok(parts.join(" "))
        }
        PaneShell::Posix => {
            let mut parts = Vec::with_capacity(args.len() + 1);
            parts.push(posix_quote(executable));
            for arg in args {
                parts.push(posix_quote(arg));
            }
            Ok(parts.join(" "))
        }
    }
}

/// PowerShell edition for [`powershell_native_args`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PowerShellEdition {
    Powershell,
    Pwsh,
}

/// Matches `.NET` `Char.IsWhiteSpace` (note: includes `U+0085`, excludes `U+FEFF` BOM).
fn is_dotnet_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'..='\u{000D}'
            | ' '
            | '\u{0085}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
    )
}

fn has_dotnet_whitespace(s: &str) -> bool {
    s.chars().any(is_dotnet_whitespace)
}

fn has_cmd_special(s: &str) -> bool {
    s.contains(['&', '|', '<', '>', '^', '%'])
}

fn cmd_quoted_text(arg: &str, args: &[&str]) -> bool {
    arg.contains(' ')
        && !arg.contains(['%', '^'])
        && !args.iter().any(|other| other.contains(['"', '!']))
}

/// Encode `args` for passing to a native executable through Windows PowerShell 5.1 or PowerShell 7 (`powershellNativeArgs`).
pub fn powershell_native_args(
    program: PowerShellEdition,
    args: &[&str],
) -> Result<Vec<String>, ShellAgentError> {
    let mut out = Vec::with_capacity(args.len());
    for &arg in args {
        if has_cmd_special(arg) && !cmd_quoted_text(arg, args) {
            return Err(ShellAgentError::UnsafeCmdMetaArgument);
        }
        let spaced = has_dotnet_whitespace(arg);
        if program == PowerShellEdition::Pwsh {
            if arg.is_empty() || arg.contains('"') || (spaced && arg.ends_with('\\')) {
                return Err(ShellAgentError::UnsafePwshArgument);
            }
            out.push(arg.to_owned());
            continue;
        }
        if arg.is_empty() {
            out.push("\"\"".to_owned());
            continue;
        }
        // Escape backslashes before each `"`: `(\\*)"` -> `${run}${run}\"`
        let mut escaped = String::with_capacity(arg.len());
        let mut bs_run = 0usize;
        for ch in arg.chars() {
            if ch == '\\' {
                bs_run += 1;
            } else if ch == '"' {
                for _ in 0..(bs_run * 2) {
                    escaped.push('\\');
                }
                escaped.push_str("\\\"");
                bs_run = 0;
            } else {
                for _ in 0..bs_run {
                    escaped.push('\\');
                }
                bs_run = 0;
                escaped.push(ch);
            }
        }
        for _ in 0..bs_run {
            escaped.push('\\');
        }
        if !spaced {
            out.push(escaped);
            continue;
        }
        let trailing_bs = escaped.bytes().rev().take_while(|&b| b == b'\\').count();
        let mut encoded = escaped;
        for _ in 0..trailing_bs {
            encoded.push('\\');
        }
        let has_even_ws = encoded
            .split('"')
            .enumerate()
            .any(|(idx, part)| idx % 2 == 0 && has_dotnet_whitespace(part));
        if !has_even_ws {
            return Err(ShellAgentError::UnsafePowerShell51Argument);
        }
        out.push(encoded);
    }
    Ok(out)
}

/// One row from Windows `Win32_Process` table (`server/windows-processes.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessRow {
    pub pid: u64,
    pub parent: u64,
    pub path: Option<String>,
    #[serde(rename = "commandLine")]
    pub command_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
}

/// Parse PowerShell JSON output of `Win32_Process` rows (`parseProcessTable`).
#[must_use]
pub fn parse_process_table(json: &str) -> Vec<ProcessRow> {
    let Ok(val) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let entries: Vec<&Value> = match &val {
        Value::Array(arr) => arr.iter().collect(),
        other => vec![other],
    };
    let mut rows = Vec::new();
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(pid) = obj.get("ProcessId").and_then(Value::as_u64) else {
            continue;
        };
        let Some(parent) = obj.get("ParentProcessId").and_then(Value::as_u64) else {
            continue;
        };
        let path = obj
            .get("ExecutablePath")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let command_line = obj
            .get("CommandLine")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let started = obj.get("Started").and_then(Value::as_u64);
        rows.push(ProcessRow {
            pid,
            parent,
            path,
            command_line,
            started,
        });
    }
    rows
}

/// Split a Windows command line into argv tokens (`windowsArgv`).
#[must_use]
pub fn windows_argv(command_line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    for ch in command_line.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            has_token = true;
        } else if !in_quotes && ch.is_ascii_whitespace() {
            if has_token {
                args.push(std::mem::take(&mut current));
                has_token = false;
            }
        } else {
            current.push(ch);
            has_token = true;
        }
    }
    if has_token {
        args.push(current);
    }
    args
}

/// A descendant process entry returned by [`descendant_processes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescendantProcess {
    pub pid: u64,
    pub argv: Vec<String>,
}

/// Return all descendant processes of `pid` in `rows`, filtering out PID-reuse strays (`descendantProcesses`).
#[must_use]
pub fn descendant_processes(rows: &[ProcessRow], pid: u64) -> Vec<DescendantProcess> {
    let mut by_pid: HashMap<u64, &ProcessRow> = HashMap::new();
    let mut children: HashMap<u64, Vec<&ProcessRow>> = HashMap::new();
    for row in rows {
        by_pid.insert(row.pid, row);
        children.entry(row.parent).or_default().push(row);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    seen.insert(pid);
    let mut queue = std::collections::VecDeque::new();
    queue.push_back((pid, by_pid.get(&pid).and_then(|r| r.started)));
    while let Some((parent_pid, parent_started)) = queue.pop_front() {
        if let Some(kids) = children.get(&parent_pid) {
            for kid in kids {
                if !seen.insert(kid.pid) {
                    continue;
                }
                if let (Some(ps), Some(ks)) = (parent_started, kid.started)
                    && ks < ps
                {
                    continue;
                }
                let argv = match &kid.command_line {
                    Some(cmd) if !cmd.is_empty() => windows_argv(cmd),
                    _ => kid.path.clone().into_iter().collect(),
                };
                out.push(DescendantProcess { pid: kid.pid, argv });
                queue.push_back((kid.pid, kid.started));
            }
        }
    }
    out
}

/// Return only the argv vectors of descendant processes of `pid` (`descendantArgv`).
#[must_use]
pub fn descendant_argv(rows: &[ProcessRow], pid: u64) -> Vec<Vec<String>> {
    descendant_processes(rows, pid)
        .into_iter()
        .map(|d| d.argv)
        .collect()
}

/// Foreground process entry returned by [`PaneDriver::pane_process_info`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneForegroundProcess {
    pub pid: u64,
    pub argv: Vec<String>,
}

/// Process info snapshot for a pane (`paneProcessInfo`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaneProcessSnapshot {
    pub shell_pid: Option<u64>,
    pub foreground_process_group_id: Option<u64>,
    pub foreground_processes: Vec<PaneForegroundProcess>,
}

/// Trait abstracting Herdr pane RPCs and Windows process table reads for [`start_shell_agent`].
pub trait PaneDriver {
    fn pane_process_info(&mut self, pane_id: &str) -> Option<PaneProcessSnapshot>;
    fn pane_send_text(&mut self, pane_id: &str, text: &str) -> Result<(), HerdrError>;
    fn pane_send_keys(&mut self, pane_id: &str, keys: &[&str]) -> Result<(), HerdrError>;
    fn windows_process_table(&mut self, _timeout_ms: u64) -> Vec<ProcessRow> {
        Vec::new()
    }
    fn now_ms(&self) -> u64 {
        current_time_ms()
    }
    fn sleep_ms(&mut self, ms: u64) {
        thread::sleep(Duration::from_millis(ms));
    }
}

/// Options for [`start_shell_agent`].
#[derive(Debug, Clone, Default)]
pub struct StartShellAgentOptions {
    pub command: Option<String>,
    pub timeout_ms: Option<u64>,
    pub env: Option<IndexMap<String, String>>,
    pub platform: Option<String>,
}

/// Launch a shell-started agent (`omo`, `gjc`, `dsh-tui`, `cmd`) in `pane_id` and wait until it starts.
pub fn start_shell_agent<P: LoginPathProbe, D: PaneDriver>(
    kind: &str,
    pane_id: &str,
    args: &[&str],
    options: &StartShellAgentOptions,
    locator: &mut ShellAgentLocator<P>,
    driver: &mut D,
) -> Result<Option<u64>, ShellAgentError> {
    if !is_shell_agent_kind(kind) {
        return Err(ShellAgentError::UnknownShellAgent {
            kind: kind.to_owned(),
        });
    }
    let platform =
        options
            .platform
            .as_deref()
            .unwrap_or(if cfg!(windows) { "win32" } else { "linux" });
    let windows = platform == "win32";

    if options.command.is_some() || !windows {
        let command = match &options.command {
            Some(cmd) => cmd.clone(),
            None => {
                let executable = locator.executable(kind, true).ok_or_else(|| {
                    ShellAgentError::ExecutableNotFound {
                        message: format!(
                            "{kind} is not on this server's PATH or its login shell's"
                        ),
                    }
                })?;
                shell_command_line(PaneShell::Posix, &executable, &[])?
            }
        };
        let env_part = match &options.env {
            Some(env_map) => {
                let pairs: Vec<String> = env_map.iter().map(|(k, v)| format!("{k}={v}")).collect();
                let refs: Vec<&str> = pairs.iter().map(String::as_str).collect();
                Some(shell_command_line(PaneShell::Posix, "/usr/bin/env", &refs)?)
            }
            None => None,
        };
        let mut parts = Vec::new();
        if let Some(e) = env_part {
            parts.push(e);
        }
        parts.push(command);
        for arg in args {
            parts.push(posix_quote(arg));
        }
        let line = format!("{}\r", parts.join(" "));
        driver.pane_send_text(pane_id, &line)?;
    } else {
        let executable =
            locator
                .executable(kind, true)
                .ok_or_else(|| ShellAgentError::ExecutableNotFound {
                    message: format!("{kind} is not on this server's PATH"),
                })?;
        let argv0 = driver
            .pane_process_info(pane_id)
            .and_then(|s| {
                s.foreground_processes
                    .first()
                    .and_then(|p| p.argv.first().cloned())
            })
            .unwrap_or_else(|| "powershell.exe".to_owned());
        let shell = pane_shell(&argv0);
        let cmd_line = shell_command_line(shell, &executable, args)?;
        driver.pane_send_text(pane_id, &cmd_line)?;
        driver.pane_send_keys(pane_id, &["Enter"])?;
    }

    let timeout_ms = options.timeout_ms.unwrap_or(60_000);
    let deadline = driver.now_ms().saturating_add(timeout_ms);
    while driver.now_ms() < deadline {
        if let Some(info) = driver.pane_process_info(pane_id) {
            if let Some(started) = info
                .foreground_processes
                .iter()
                .find(|entry| is_shell_agent_process(kind, &entry.argv))
            {
                return Ok(Some(started.pid));
            }
            if windows && let Some(shell_pid) = info.shell_pid {
                let remaining = deadline.saturating_sub(driver.now_ms());
                let table = driver.windows_process_table(remaining.clamp(500, 10_000));
                if descendant_argv(&table, shell_pid)
                    .iter()
                    .any(|argv| is_shell_agent_process(kind, argv))
                {
                    return Ok(None);
                }
            }
        }
        driver.sleep_ms(250);
    }
    Err(ShellAgentError::StartTimeout {
        kind: kind.to_owned(),
    })
}
