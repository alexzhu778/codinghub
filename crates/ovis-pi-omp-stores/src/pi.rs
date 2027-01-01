//! 1:1 Rust port of Ovis `v0.5.16` `server/pi.ts`.
//!
//! Resolves Pi session stores, transcripts (written and unwritten), foreground extension
//! bridges, and Pi extension commands with fully injectable environment and bridge providers
//! (zero host process spawning, zero network calls).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use indexmap::IndexSet;
use js_blank::is_js_whitespace;
use ovis_file_reader::user_home::EnvLookup;
use ovis_pi_codex_readers::pi_models::pi_agent_dir;
use ovis_skills_scanner::pi::source as pi_catalog_source;
use ovis_skills_scanner::{CommandSource, SlashCommand};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{
    UnwrittenSession, authorized_transcript, file_url_to_path, is_js_runtime, join_posix,
    labelled_agent, normalize_posix_path, resolve_posix, runs_agent, transcript_in_store,
    unwritten_session,
};
use crate::pi_ask_bridge::PiAskBridgeState;

/// Directory name inside `<pi agent dir>` holding the web UI extension's Unix sockets.
pub const PI_ASK_BRIDGE_DIRECTORY: &str = "herdr-web-ui-ask";

/// Maximum number of extension commands accepted from `/v1/commands`.
pub const COMMANDS_MAX: usize = 1_000;

const UNREAD: &str = "\0unread";

/// Re-exports `transcript_in_store` under its Pi name (`piTranscriptInStore`).
pub fn pi_transcript_in_store(path: &Path, session_dir: &Path) -> Option<String> {
    transcript_in_store(path, session_dir)
}

/// Re-exports `unwritten_session`.
pub fn pi_unwritten_session(path: &Path, session_dir: &Path) -> Option<UnwrittenSession> {
    unwritten_session(path, session_dir)
}

/// Returns Pi's default session store directory from `PI_CODING_AGENT_SESSION_DIR` or
/// `<pi_agent_dir>/sessions`, matching `defaultPiSessionDir()`.
pub fn default_pi_session_dir<E: EnvLookup + ?Sized>(env: &E, home: &Path) -> PathBuf {
    if let Some(session_dir) = env
        .get_var("PI_CODING_AGENT_SESSION_DIR")
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(session_dir);
    }
    let env_agent_dir = env.get_var("PI_CODING_AGENT_DIR");
    pi_agent_dir(env_agent_dir.as_deref(), home).join("sessions")
}

fn pi_unwritten_header_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-\d{3}Z_([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\.jsonl$",
        )
        .ok()
    })
    .as_ref()
}

/// Extracts the UUID session id from Pi's production session filename (`<time>_<uuid>.jsonl`).
pub fn pi_unwritten_header_id(path: &str) -> Option<String> {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let re = pi_unwritten_header_re()?;
    re.captures(base)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
}

fn pi_executable_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(^|[\\/])pi(?:\.exe|\.[cm]?js)?$").ok())
        .as_ref()
}

fn pi_npm_entry_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(^|[\\/])node_modules[\\/]@earendil-works[\\/]pi-coding-agent[\\/]dist[\\/]bundle[\\/]cli\.js$",
        )
        .ok()
    })
    .as_ref()
}

/// Returns `true` if `argv` represents a Pi process (direct binary, `bun`/`node` + `pi.*js`,
/// or `bun`/`node` + official `@earendil-works/pi-coding-agent/dist/bundle/cli.js`).
pub fn is_pi_process(argv: &[String]) -> bool {
    if let Some(re) = pi_executable_re()
        && runs_agent(argv, re)
    {
        return true;
    }
    let first = argv.first().map(String::as_str).unwrap_or("");
    let second = argv.get(1).map(String::as_str).unwrap_or("");
    if is_js_runtime(first)
        && let Some(re) = pi_npm_entry_re()
        && re.is_match(second)
    {
        return true;
    }
    false
}

/// A foreground process entry reported for a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PiProcess {
    pub pid: Option<u64>,
    pub name: Option<String>,
    pub argv: Option<Vec<String>>,
    pub cwd: Option<String>,
}

/// Agent session descriptor reported by herdr `agent.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionReport {
    pub agent: Option<String>,
    pub source: Option<String>,
    pub kind: Option<String>,
    pub value: Option<String>,
}

/// Agent info subset needed by `pi_transcript_path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PiAgentReport {
    pub agent: Option<String>,
    pub agent_session: Option<AgentSessionReport>,
}

/// One extension command returned by the Pi bridge `/v1/commands` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiBridgeCommand {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
}

/// Wire payload of the Pi bridge `/v1/commands` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiBridgeCommands {
    pub version: u32,
    pub pid: u64,
    pub commands: Option<Vec<PiBridgeCommand>>,
}

/// Resolved Pi process paths from its environment, home, and cwd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiProcessPaths {
    pub process_home: String,
    pub agent_dir: Option<String>,
    pub session_dir_env: Option<String>,
}

/// Resolves a Pi process's paths from its environment (`HOME` / `USERPROFILE`,
/// `PI_CODING_AGENT_DIR`, `PI_CODING_AGENT_SESSION_DIR`, `~`, `file://`), matching `piProcessPaths`.
pub fn pi_process_paths(environ: &[String], home: &str, cwd: &str) -> PiProcessPaths {
    let value = |name: &str| -> Option<String> {
        let prefix = format!("{name}=");
        environ
            .iter()
            .find_map(|w| w.strip_prefix(&prefix))
            .filter(|v| !v.is_empty())
            .map(ToString::to_string)
    };
    let process_home = value("HOME")
        .or_else(|| value("USERPROFILE"))
        .unwrap_or_else(|| home.to_string());
    let absolute = |raw: &str| -> Option<String> {
        let mut expanded = if raw == "~" {
            process_home.clone()
        } else if let Some(rest) = raw.strip_prefix("~/") {
            join_posix(&process_home, rest)
        } else {
            raw.to_string()
        };
        if expanded.starts_with("file://") {
            expanded = file_url_to_path(&expanded)?;
        }
        if Path::new(&expanded).is_absolute() {
            Some(normalize_posix_path(&expanded))
        } else if !cwd.is_empty() {
            Some(resolve_posix(cwd, &expanded))
        } else {
            None
        }
    };
    let raw_agent =
        value("PI_CODING_AGENT_DIR").unwrap_or_else(|| join_posix(&process_home, ".pi/agent"));
    let agent_dir = absolute(&raw_agent);
    let session_dir_env = value("PI_CODING_AGENT_SESSION_DIR").and_then(|s| absolute(&s));
    PiProcessPaths {
        process_home,
        agent_dir,
        session_dir_env,
    }
}

/// Checks whether `socket` is a Unix domain socket owned by `uid` inside a directory owned by `uid`
/// with mode `0o077 == 0` (matching `ownSocket`).
pub fn own_socket_with_uid(socket: &Path, uid: Option<u32>) -> bool {
    let Some(expected_uid) = uid else {
        return false;
    };
    let Some(parent) = socket.parent() else {
        return false;
    };
    let (Ok(dir_meta), Ok(file_meta)) =
        (fs::symlink_metadata(parent), fs::symlink_metadata(socket))
    else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        dir_meta.is_dir()
            && dir_meta.uid() == expected_uid
            && (dir_meta.mode() & 0o077) == 0
            && file_meta.file_type().is_socket()
            && file_meta.uid() == expected_uid
    }
    #[cfg(not(unix))]
    {
        let _ = (expected_uid, dir_meta, file_meta);
        false
    }
}

/// Checks whether `socket` is owned by the current process's effective UID.
pub fn own_socket(socket: &Path) -> bool {
    own_socket_with_uid(socket, current_uid())
}

/// Returns the current Unix UID if available without unsafe code (by statting `/proc/self` on Linux).
pub fn current_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata("/proc/self").ok().map(|m| m.uid())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Injectable provider abstracting herdr queries, process metadata, socket ownership, and Pi bridge
/// HTTP-over-UDS calls so all Pi store operations are 100% deterministic and host-process-free.
pub trait PiProvider {
    fn platform(&self) -> &str {
        "linux"
    }

    fn home(&self) -> String;

    fn bridge_agent_dir(&self) -> String;

    fn agent_get(&self, pane_id: &str) -> Option<PiAgentReport>;

    fn foreground_processes(&self, pane_id: &str) -> Option<Vec<PiProcess>>;

    fn foreground_processes_after(&self, pane_id: &str) -> Option<Vec<PiProcess>> {
        self.foreground_processes(pane_id)
    }

    fn argv_of(&self, pid: u64) -> Option<Vec<String>> {
        let _ = pid;
        None
    }

    fn environ_of(&self, pid: u64) -> Option<Vec<String>> {
        let _ = pid;
        None
    }

    fn own_socket(&self, socket: &Path) -> bool {
        own_socket(socket)
    }

    fn bridge_state(&self, socket: &Path) -> Option<PiAskBridgeState> {
        let _ = socket;
        None
    }

    fn bridge_commands(&self, socket: &Path) -> Option<Value> {
        let _ = socket;
        None
    }
}

/// Result of resolving the pane's single foreground Pi process and its extension socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiForegroundBridge {
    pub pid: u64,
    pub socket: String,
}

impl PiForegroundBridge {
    /// Checks whether this Pi process is still the pane's sole foreground Pi process.
    pub fn still(&self, pane_id: &str, provider: &dyn PiProvider) -> bool {
        let Some(after) = provider.foreground_processes_after(pane_id) else {
            return false;
        };
        let now = filter_pi_processes(&after, provider);
        now.len() == 1 && now[0].pid == self.pid
    }
}

struct VerifiedPiProcess {
    pid: u64,
    argv: Vec<String>,
    cwd: Option<String>,
}

fn filter_pi_processes(
    processes: &[PiProcess],
    provider: &dyn PiProvider,
) -> Vec<VerifiedPiProcess> {
    let mut out = Vec::new();
    for entry in processes {
        let Some(pid) = entry.pid else { continue };
        let argv = match &entry.argv {
            Some(a) if !a.is_empty() => a.clone(),
            _ => match provider.argv_of(pid) {
                Some(a) if !a.is_empty() => a,
                _ => continue,
            },
        };
        if is_pi_process(&argv) {
            out.push(VerifiedPiProcess {
                pid,
                argv,
                cwd: entry.cwd.clone(),
            });
        }
    }
    out
}

fn extension_socket(
    pid: u64,
    cwd: Option<&str>,
    environ: Option<&[String]>,
    provider: &dyn PiProvider,
) -> Option<String> {
    if provider.platform() == "win32" {
        return None;
    }
    let agent_dir = match environ {
        None => provider.bridge_agent_dir(),
        Some(env) => pi_process_paths(env, &provider.home(), cwd.unwrap_or("")).agent_dir?,
    };
    let socket = join_posix(
        &join_posix(&agent_dir, PI_ASK_BRIDGE_DIRECTORY),
        &format!("{pid}.sock"),
    );
    if provider.own_socket(Path::new(&socket)) {
        Some(socket)
    } else {
        None
    }
}

fn extension_session_file(
    pi: &VerifiedPiProcess,
    environ: Option<&[String]>,
    provider: &dyn PiProvider,
) -> Option<String> {
    let socket = extension_socket(pi.pid, pi.cwd.as_deref(), environ, provider)?;
    let state = provider.bridge_state(Path::new(&socket))?;
    if state.version == 1 && state.pid == pi.pid {
        state.session_file.filter(|s| !s.is_empty())
    } else {
        None
    }
}

/// Finds the pane's sole foreground Pi process and its extension socket (matching `piForegroundBridge`).
pub fn pi_foreground_bridge(
    pane_id: &str,
    provider: &dyn PiProvider,
) -> Option<PiForegroundBridge> {
    let processes = provider.foreground_processes(pane_id)?;
    let pis = filter_pi_processes(&processes, provider);
    if pis.len() != 1 {
        return None;
    }
    let pi = &pis[0];
    let env = provider.environ_of(pi.pid);
    let socket = extension_socket(pi.pid, pi.cwd.as_deref(), env.as_deref(), provider)?;
    Some(PiForegroundBridge {
        pid: pi.pid,
        socket,
    })
}

fn pi_builtin_names() -> &'static HashSet<String> {
    static BUILTINS: OnceLock<HashSet<String>> = OnceLock::new();
    BUILTINS.get_or_init(|| pi_catalog_source().builtins.into_iter().collect())
}

fn is_valid_command_name(name: &str) -> bool {
    let char_count = name.chars().count();
    (1..=200).contains(&char_count) && !name.chars().any(is_js_whitespace)
}

/// Parses and validates the `/v1/commands` JSON payload for `expected_pid`, filtering out
/// Pi builtins and malformed command names (matching `piExtensionCommands`).
pub fn parse_pi_extension_commands(reply: &Value, expected_pid: u64) -> Option<Vec<SlashCommand>> {
    let obj = reply.as_object()?;
    if obj.get("version").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    if obj.get("pid").and_then(Value::as_u64) != Some(expected_pid) {
        return None;
    }
    let commands = obj.get("commands").and_then(Value::as_array)?;
    let builtins = pi_builtin_names();
    let mut rows = Vec::new();
    for cmd in commands.iter().take(COMMANDS_MAX) {
        let Some(cmd_obj) = cmd.as_object() else {
            continue;
        };
        let Some(name) = cmd_obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !is_valid_command_name(name) || builtins.contains(name) {
            continue;
        }
        let scope = cmd_obj.get("scope").and_then(Value::as_str);
        let origin = cmd_obj.get("origin").and_then(Value::as_str);
        let source = if scope == Some("project") {
            CommandSource::Project
        } else if origin == Some("package") {
            CommandSource::Plugin
        } else {
            CommandSource::User
        };
        let description = cmd_obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        rows.push(SlashCommand::new(name.to_string(), description, source));
    }
    Some(rows)
}

/// Queries the pane's foreground Pi extension for its registered commands and verifies the Pi
/// process is still foreground afterward (matching `piExtensionCommands`).
pub fn pi_extension_commands(
    pane_id: &str,
    provider: &dyn PiProvider,
) -> Option<Vec<SlashCommand>> {
    let bridge = pi_foreground_bridge(pane_id, provider)?;
    let reply = provider.bridge_commands(Path::new(&bridge.socket))?;
    let rows = parse_pi_extension_commands(&reply, bridge.pid)?;
    if bridge.still(pane_id, provider) {
        Some(rows)
    } else {
        None
    }
}

enum PiStoreResolution {
    Default,
    Store {
        path: String,
        agent_dir: Option<String>,
    },
    Reject,
}

fn pi_session_dir_for_process(
    argv: &[String],
    environ: Option<&[String]>,
    home: &str,
    cwd: &str,
) -> PiStoreResolution {
    if !is_pi_process(argv) {
        return PiStoreResolution::Reject;
    }
    if argv
        .iter()
        .any(|w| w == "--session-dir" || w.starts_with("--session-dir="))
    {
        return PiStoreResolution::Reject;
    }
    let Some(env) = environ else {
        return PiStoreResolution::Default;
    };
    let paths = pi_process_paths(env, home, cwd);
    let path = match paths.session_dir_env {
        Some(s) => Some(s),
        None => paths
            .agent_dir
            .as_deref()
            .map(|a| join_posix(a, "sessions")),
    };
    match path {
        None => PiStoreResolution::Reject,
        Some(p) => PiStoreResolution::Store {
            path: p,
            agent_dir: paths.agent_dir,
        },
    }
}

/// Result of `pi_pane_agent_dirs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiPaneAgentDirs {
    pub pids: Option<Vec<u64>>,
    pub agent_dirs: Vec<String>,
}

/// Returns the foreground PIDs and candidate Pi agent directories for `pane_id`
/// (matching `piPaneAgentDirs`).
pub fn pi_pane_agent_dirs(pane_id: &str, provider: &dyn PiProvider) -> PiPaneAgentDirs {
    let mut agent_dirs: IndexSet<String> = IndexSet::new();
    agent_dirs.insert(provider.bridge_agent_dir());
    let Some(processes) = provider.foreground_processes(pane_id) else {
        return PiPaneAgentDirs {
            pids: None,
            agent_dirs: agent_dirs.into_iter().collect(),
        };
    };
    let home = provider.home();
    let mut pids: IndexSet<u64> = IndexSet::new();
    for entry in &processes {
        let Some(pid) = entry.pid else { continue };
        pids.insert(pid);
        let argv = match &entry.argv {
            Some(a) if !a.is_empty() => a.clone(),
            _ => match provider.argv_of(pid) {
                Some(a) if !a.is_empty() => a,
                _ => continue,
            },
        };
        if !is_pi_process(&argv) {
            continue;
        }
        if let Some(env) = provider.environ_of(pid)
            && let Some(dir) =
                pi_process_paths(&env, &home, entry.cwd.as_deref().unwrap_or("")).agent_dir
        {
            agent_dirs.insert(dir);
        }
    }
    PiPaneAgentDirs {
        pids: Some(pids.into_iter().collect()),
        agent_dirs: agent_dirs.into_iter().collect(),
    }
}

/// Resolved Pi transcript for a pane (either an existing file or an unwritten session).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PiTranscriptPath {
    Written {
        path: String,
        #[serde(rename = "agentDir")]
        agent_dir: Option<String>,
        identity: String,
    },
    Unwritten {
        unwritten: UnwrittenSession,
    },
}

fn bridge_agent_dir_owning(store: &str, bridge_agent_dir: &str) -> Option<String> {
    let expected = fs::canonicalize(join_posix(bridge_agent_dir, "sessions")).ok()?;
    if expected.to_string_lossy() == store {
        Some(bridge_agent_dir.to_string())
    } else {
        None
    }
}

/// Resolves the authorized Pi transcript (written or unwritten) for `pane_id`
/// (matching `piTranscriptPath`).
pub fn pi_transcript_path(
    pane_id: &str,
    session_dir: &str,
    confirm_extension_session: bool,
    provider: &dyn PiProvider,
) -> Option<PiTranscriptPath> {
    let agent = provider.agent_get(pane_id)?;
    if labelled_agent(agent.agent.as_deref()) != Some("pi") {
        return None;
    }
    let session = agent.agent_session.as_ref();
    let absent = session.is_none();
    if let Some(s) = session
        && (s.agent.as_deref() != Some("pi")
            || s.source.as_deref() != Some("herdr:pi")
            || s.kind.as_deref() != Some("path")
            || s.value.is_none())
    {
        return None;
    }

    let processes = provider.foreground_processes(pane_id).unwrap_or_default();
    let pi_processes = filter_pi_processes(&processes, provider);
    let home = provider.home();

    let mut reported: Option<String> = session.and_then(|s| s.value.clone());
    if absent && pi_processes.len() == 1 {
        let pi = &pi_processes[0];
        let env = provider.environ_of(pi.pid);
        reported = extension_session_file(pi, env.as_deref(), provider);
        if let Some(ref rep) = reported {
            let after = provider.foreground_processes_after(pane_id);
            let still_present = after
                .as_ref()
                .is_some_and(|list| list.iter().any(|e| e.pid == Some(pi.pid)));
            if !still_present {
                reported = None;
            } else if confirm_extension_session {
                let env2 = provider.environ_of(pi.pid);
                if extension_session_file(pi, env2.as_deref(), provider).as_deref()
                    != Some(rep.as_str())
                {
                    reported = None;
                }
            }
        }
    }
    let reported = reported?;

    let mut process_stores: IndexSet<String> = IndexSet::new();
    let mut agent_dirs: HashMap<Option<String>, Option<String>> = HashMap::new();
    for proc_entry in &pi_processes {
        let env = provider.environ_of(proc_entry.pid);
        let resolved = pi_session_dir_for_process(
            &proc_entry.argv,
            env.as_deref(),
            &home,
            proc_entry.cwd.as_deref().unwrap_or(""),
        );
        match resolved {
            PiStoreResolution::Reject => return None,
            PiStoreResolution::Default => {
                process_stores.insert(session_dir.to_string());
                let key = Some(UNREAD.to_string());
                agent_dirs
                    .entry(key)
                    .or_insert_with(|| Some(UNREAD.to_string()));
            }
            PiStoreResolution::Store { path, agent_dir } => {
                process_stores.insert(path);
                let canonical = match &agent_dir {
                    Some(dir) => match fs::canonicalize(dir) {
                        Ok(c) => Some(c.to_string_lossy().into_owned()),
                        Err(_) => Some(dir.clone()),
                    },
                    None => None,
                };
                agent_dirs.entry(canonical).or_insert(agent_dir);
            }
        }
    }

    let mut canonical_process_stores: IndexSet<String> = IndexSet::new();
    for store in &process_stores {
        if let Ok(real) = fs::canonicalize(store) {
            canonical_process_stores.insert(real.to_string_lossy().into_owned());
        }
    }
    if canonical_process_stores.len() > 1 {
        return None;
    }

    let candidate_stores: Vec<String> = if pi_processes.is_empty() {
        vec![session_dir.to_string()]
    } else {
        canonical_process_stores.into_iter().collect()
    };
    let mut canonical_stores: IndexSet<String> = IndexSet::new();
    for store in &candidate_stores {
        if let Ok(real) = fs::canonicalize(store) {
            canonical_stores.insert(real.to_string_lossy().into_owned());
        }
    }

    let mut proofs = HashMap::new();
    for store in &canonical_stores {
        proofs.insert(
            store.clone(),
            authorized_transcript(Path::new(&reported), Path::new(store)),
        );
    }
    let matches: Vec<&String> = canonical_stores
        .iter()
        .filter(|store| {
            proofs.get(*store).and_then(|v| v.as_ref()).is_some()
                || unwritten_session(Path::new(&reported), Path::new(store)).is_some()
        })
        .collect();
    if matches.len() != 1 {
        return None;
    }
    let matched_store = matches[0];
    let authorized = proofs.get(matched_store).and_then(|v| v.clone());
    let named: Option<String> = if pi_processes.is_empty() {
        Some(UNREAD.to_string())
    } else if agent_dirs.len() == 1 {
        agent_dirs.values().next().cloned().flatten()
    } else {
        None
    };
    let agent_dir = if named.as_deref() == Some(UNREAD) {
        bridge_agent_dir_owning(matched_store, &provider.bridge_agent_dir())
    } else {
        named
    };

    if let Some(auth) = authorized {
        return Some(PiTranscriptPath::Written {
            path: auth.path,
            agent_dir,
            identity: auth.identity,
        });
    }
    let unwritten = unwritten_session(Path::new(&reported), Path::new(matched_store))?;
    Some(PiTranscriptPath::Unwritten { unwritten })
}
