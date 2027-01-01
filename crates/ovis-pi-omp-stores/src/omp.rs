//! 1:1 Rust port of Ovis `v0.5.16` `server/omp.ts`.
//!
//! Resolves OMP process detection, CLI option parsing (`ompLaunch`), agent/config/store layouts
//! (`ompStoreLayout`), integration discovery (`ompLoadsIntegration`), macOS `lsof -FpDin`
//! parsing/caching, Windows supervised process matching, route ownership, and blob store paths
//! with fully injectable traits (zero host process spawning).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{
    HeldTranscriptProbe, ProcessTerminal, StoreRoots, file_id, held_transcript, join_posix,
    js_trim, normalize_posix_path, runs_agent, same_directory, store_relative, transcript_header,
};
use crate::omp_process::{ProcessMemory, omp_routing_environ};

/// Integration file installed by `herdr integration install omp`.
pub const OMP_INTEGRATION_FILE: &str = "herdr-omp-agent-state.ts";

/// Maximum `lsof` output accepted (1 MiB).
pub const LSOF_MAX_BYTES: usize = 1 << 20;

/// Freshness window for cached macOS `lsof` listings (2000 ms).
pub const LSOF_FRESH_MS: f64 = 2000.0;

/// Alias matching `omp.ts`'s `OmpLayout = StoreRoots`.
pub type OmpLayout = StoreRoots;

fn omp_executable_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(^|[\\/])omp(?:\.exe|\.[cm]?js)?$").ok())
        .as_ref()
}

/// Returns `true` if `argv` launches `omp` natively or via `bun`/`node`.
pub fn is_omp_process(argv: &[String]) -> bool {
    omp_executable_re().is_some_and(|re| runs_agent(argv, re))
}

/// Returns `true` if `argv` is one of OMP's own internal helpers (`__omp_worker_*` or
/// `omp add --cwd ...` / `omp install --cwd ...`).
pub fn is_omp_helper(argv: &[String]) -> bool {
    if !is_omp_process(argv) {
        return false;
    }
    let compiled = omp_executable_re()
        .is_some_and(|re| re.is_match(argv.first().map(String::as_str).unwrap_or("")));
    let worker_idx = if compiled { 1 } else { 2 };
    if argv
        .get(worker_idx)
        .is_some_and(|w| w.starts_with("__omp_worker_"))
    {
        return true;
    }
    compiled
        && matches!(argv.get(1).map(String::as_str), Some("add" | "install"))
        && argv.get(2).map(String::as_str) == Some("--cwd")
}

fn is_value_option(word: &str) -> bool {
    matches!(
        word,
        "--cwd"
            | "--session-dir"
            | "--config"
            | "--add-dir"
            | "--mode"
            | "--fork"
            | "--provider"
            | "--model"
            | "--smol"
            | "--slow"
            | "--goal"
            | "--plan"
            | "--prewalk-into"
            | "--plan-yolo-into"
            | "--max-time"
            | "--service-tier"
            | "--api-key"
            | "--system-prompt"
            | "--system-prompt-template"
            | "--append-system-prompt"
            | "--provider-session-id"
            | "--prompt-cache-key"
            | "--models"
            | "--tools"
            | "--thinking"
            | "--export"
            | "--hook"
            | "--extension"
            | "-e"
            | "--trusted-extension"
            | "--plugin-dir"
            | "--skills"
            | "--approval-mode"
    )
}

fn is_extension_option(word: &str) -> bool {
    matches!(
        word,
        "-e" | "--extension" | "--hook" | "--trusted-extension"
    )
}

/// Parsed CLI store/extension options of an OMP process (`ompLaunch`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmpLaunch {
    pub profile: Option<String>,
    pub session_dir: bool,
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_dir_value: Option<String>,
    pub extensions: Vec<String>,
    pub no_extensions: bool,
}

/// Parses OMP CLI flags from `argv` using OMP 18.8.7's two-pass rules (matching `ompLaunch`).
pub fn omp_launch(argv: &[String]) -> Option<OmpLaunch> {
    let mut profile: Option<String> = None;
    let mut rest: Vec<&str> = Vec::new();
    let start = if omp_executable_re()
        .is_some_and(|re| re.is_match(argv.first().map(String::as_str).unwrap_or("")))
    {
        1
    } else {
        2
    };
    let mut at = start;
    while at < argv.len() {
        let word = argv[at].as_str();
        if word == "--" {
            for tail in &argv[at..] {
                rest.push(tail.as_str());
            }
            break;
        }
        let option = if word == "--profile" || word.starts_with("--profile=") {
            Some("--profile")
        } else if word == "--alias" || word.starts_with("--alias=") {
            Some("--alias")
        } else {
            None
        };
        if let Some(opt) = option {
            let value = if word == opt {
                at += 1;
                argv.get(at).map(String::as_str)
            } else {
                Some(&word[opt.len() + 1..])
            };
            let val = value?;
            if val.is_empty() || (word == opt && val.starts_with('-')) {
                return None;
            }
            if opt == "--profile" {
                profile = Some(val.to_string());
            }
            at += 1;
            continue;
        }
        rest.push(word);
        if is_value_option(word) && word != "--plan" && at + 1 < argv.len() {
            at += 1;
            rest.push(argv[at].as_str());
        }
        at += 1;
    }

    let mut cwd = String::new();
    let mut session_dir = false;
    let mut no_extensions = false;
    let mut session_dir_value: Option<String> = None;
    let mut extensions: Vec<String> = Vec::new();

    let mut idx = 0;
    while idx < rest.len() {
        let raw_word = rest[idx];
        let (word, mut value) = if raw_word.starts_with("--") {
            if let Some(eq) = raw_word.find('=') {
                if eq > 0 {
                    (&raw_word[..eq], Some(&raw_word[eq + 1..]))
                } else {
                    (raw_word, None)
                }
            } else {
                (raw_word, None)
            }
        } else {
            (raw_word, None)
        };
        if word == "--" {
            break;
        }
        if value.is_none() && is_value_option(word) {
            idx += 1;
            value = rest.get(idx).copied();
        }
        if word == "--session-dir" {
            session_dir = true;
            session_dir_value = value.map(ToString::to_string);
        } else if word == "--cwd" {
            if let Some(v) = value {
                cwd = v.to_string();
            }
        } else if is_extension_option(word) {
            if let Some(v) = value.filter(|s| !s.is_empty()) {
                extensions.push(v.to_string());
                if word == "--trusted-extension" {
                    no_extensions = true;
                }
            }
        } else if word == "--no-extensions" {
            no_extensions = true;
        }
        idx += 1;
    }

    Some(OmpLaunch {
        profile,
        session_dir,
        cwd: if cwd.is_empty() { None } else { Some(cwd) },
        session_dir_value,
        extensions,
        no_extensions,
    })
}

fn profile_name_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9._-]{0,63}$").ok())
        .as_ref()
}

fn windows_device_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:CON|PRN|AUX|NUL|COM[0-9]|LPT[0-9])(?:\..*)?$").ok())
        .as_ref()
}

enum ProfileParse {
    None,
    Valid(String),
    Invalid,
}

fn omp_profile_name(value: Option<&str>) -> ProfileParse {
    let Some(raw) = value else {
        return ProfileParse::None;
    };
    let name = js_trim(raw);
    if name.is_empty() || name == "default" {
        return ProfileParse::None;
    }
    if name == "."
        || name == ".."
        || name.ends_with('.')
        || !profile_name_re().is_some_and(|re| re.is_match(name))
        || windows_device_re().is_some_and(|re| re.is_match(name))
    {
        ProfileParse::Invalid
    } else {
        ProfileParse::Valid(name.to_string())
    }
}

struct OmpAgentDirectoryInfo {
    agent: String,
    default_agent: String,
    profile: Option<String>,
}

fn omp_agent_directory<'a, F>(
    launch: &OmpLaunch,
    variable: F,
    home: &str,
) -> Option<OmpAgentDirectoryInfo>
where
    F: Fn(&str) -> Option<&'a str>,
{
    let config_dir = variable("PI_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .unwrap_or(".omp");
    let root = join_posix(home, config_dir);
    let env_profile_raw = if variable("OMP_PROFILE").is_some() {
        variable("OMP_PROFILE")
    } else {
        variable("PI_PROFILE")
    };
    let from_env = omp_profile_name(env_profile_raw);
    let profile = match launch.profile.as_deref() {
        Some(p) => match omp_profile_name(Some(p)) {
            ProfileParse::Invalid => return None,
            ProfileParse::None => None,
            ProfileParse::Valid(v) => Some(v),
        },
        None => match &from_env {
            ProfileParse::Invalid => return None,
            ProfileParse::None => None,
            ProfileParse::Valid(v) => Some(v.clone()),
        },
    };
    let default_agent = match &profile {
        None => join_posix(&root, "agent"),
        Some(p) => join_posix(&join_posix(&join_posix(&root, "profiles"), p), "agent"),
    };
    let mut agent = default_agent.clone();
    if profile.is_none()
        && let Some(override_dir) = variable("PI_CODING_AGENT_DIR").filter(|s| !s.is_empty())
    {
        let handed_down = match &from_env {
            ProfileParse::Valid(v) => Some(v.clone()),
            _ => match omp_profile_name(variable("PI_PROFILE")) {
                ProfileParse::Valid(v) => Some(v),
                _ => None,
            },
        };
        let is_handed_down = handed_down.as_deref().is_some_and(|hd| {
            override_dir == join_posix(&join_posix(&join_posix(&root, "profiles"), hd), "agent")
        });
        if !is_handed_down {
            if !Path::new(override_dir).is_absolute() {
                return None;
            }
            agent = normalize_posix_path(override_dir);
        }
    }
    Some(OmpAgentDirectoryInfo {
        agent,
        default_agent,
        profile,
    })
}

/// Returns the agent directory for an OMP process (or `None` if `--session-dir` is set,
/// the profile is invalid, or `argv` is refused), matching `ompAgentDir`.
pub fn omp_agent_dir(argv: &[String], environ: Option<&[String]>, home: &str) -> Option<String> {
    if omp_launch(argv)?.session_dir {
        return None;
    }
    omp_config_dir(argv, environ, home)
}

/// Returns the configuration/agent directory OMP loads extensions from (`ompConfigDir`).
pub fn omp_config_dir(argv: &[String], environ: Option<&[String]>, home: &str) -> Option<String> {
    let launch = omp_launch(argv)?;
    let mut vars: HashMap<&str, &str> = HashMap::new();
    for word in environ.unwrap_or(&[]) {
        if let Some(eq) = word.find('=')
            && eq > 0
        {
            let key = &word[..eq];
            vars.entry(key).or_insert(&word[eq + 1..]);
        }
    }
    omp_agent_directory(&launch, |k| vars.get(k).copied(), home).map(|d| d.agent)
}

/// Returns `true` if the OMP process loads `herdr-omp-agent-state.ts` (`ompLoadsIntegration`).
pub fn omp_loads_integration(
    argv: &[String],
    environ: Option<&[String]>,
    home: &str,
    cwd: Option<&str>,
) -> bool {
    let Some(launch) = omp_launch(argv) else {
        return false;
    };
    if launch
        .extensions
        .iter()
        .any(|p| p.rsplit(['/', '\\']).next().unwrap_or(p.as_str()) == OMP_INTEGRATION_FILE)
    {
        return true;
    }
    if launch.no_extensions {
        return false;
    }
    if let Some(agent_dir) = omp_config_dir(argv, environ, home)
        && Path::new(&agent_dir)
            .join("extensions")
            .join(OMP_INTEGRATION_FILE)
            .exists()
    {
        return true;
    }
    match cwd {
        Some(c) if Path::new(c).is_absolute() && !same_directory(c, home) => Path::new(c)
            .join(".omp")
            .join("extensions")
            .join(OMP_INTEGRATION_FILE)
            .exists(),
        _ => false,
    }
}

/// Returns the resolved absolute `--cwd` from `argv`, or `None` if omitted or relative (`ompLaunchDir`).
pub fn omp_launch_dir(argv: &[String], platform: &str) -> Option<String> {
    let cwd = omp_launch(argv)?.cwd?;
    let is_abs = if platform == "win32" {
        is_windows_absolute(&cwd)
    } else {
        cwd.starts_with('/')
    };
    if is_abs {
        Some(normalize_posix_path(&cwd))
    } else {
        None
    }
}

fn is_windows_absolute(p: &str) -> bool {
    let bytes = p.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    if bytes.len() >= 3
        && (bytes[0] == b'\\' || bytes[0] == b'/')
        && (bytes[1] == b'\\' || bytes[1] == b'/')
        && bytes[2] != b'\\'
        && bytes[2] != b'/'
    {
        return true;
    }
    false
}

/// Resolves the session and terminal-breadcrumb store layout of an OMP process from its
/// `argv`, `environ`, `platform`, and optional account `fallback_home` (matching `ompStoreLayout`).
pub fn omp_store_layout(
    argv: &[String],
    environ: Option<&[String]>,
    platform: &str,
    fallback_home: Option<&str>,
) -> Option<OmpLayout> {
    let launch = omp_launch(argv)?;
    let env_words = environ?;
    let mut vars: HashMap<&str, &str> = HashMap::new();
    for word in env_words {
        let Some(eq) = word.find('=') else { continue };
        if eq == 0 {
            continue;
        }
        let key = &word[..eq];
        if vars.contains_key(key) {
            return None;
        }
        vars.insert(key, &word[eq + 1..]);
    }
    let variable = |key: &str| vars.get(key).copied();
    let user = match variable("HOME").filter(|s| !s.is_empty()) {
        Some(h) => h.to_string(),
        None => fallback_home
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)?,
    };
    if !Path::new(&user).is_absolute() {
        return None;
    }
    let dir = omp_agent_directory(&launch, variable, &user)?;
    let mut sessions = join_posix(&dir.agent, "sessions");
    let mut terminal_sessions = join_posix(&dir.agent, "terminal-sessions");
    if dir.agent == dir.default_agent {
        let xdg = |key: &str| -> Result<Option<String>, ()> {
            let Some(base) = variable(key).filter(|s| !s.is_empty()) else {
                return Ok(None);
            };
            if !Path::new(base).is_absolute() {
                return Err(());
            }
            let app = match &dir.profile {
                None => join_posix(base, "omp"),
                Some(p) => join_posix(&join_posix(&join_posix(base, "omp"), "profiles"), p),
            };
            if Path::new(&app).exists() {
                Ok(Some(app))
            } else {
                Ok(None)
            }
        };
        let data = xdg("XDG_DATA_HOME").ok()?;
        let state = xdg("XDG_STATE_HOME").ok()?;
        if platform != "linux" && platform != "darwin" && (data.is_some() || state.is_some()) {
            return None;
        }
        if let Some(d) = data {
            sessions = join_posix(&d, "sessions");
        }
        if let Some(s) = state {
            terminal_sessions = join_posix(&s, "terminal-sessions");
        }
    }
    if launch.session_dir
        && launch
            .session_dir_value
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return None;
    }
    let own = if launch.session_dir {
        launch.session_dir_value.as_deref()
    } else {
        variable("PI_CODING_AGENT_SESSION_DIR").filter(|s| !s.is_empty())
    };
    match own {
        None => Some(OmpLayout {
            sessions,
            terminal_sessions,
            depth: 2,
        }),
        Some(o) => {
            if Path::new(o).is_absolute() {
                Some(OmpLayout {
                    sessions: normalize_posix_path(o),
                    terminal_sessions,
                    depth: 1,
                })
            } else {
                None
            }
        }
    }
}

/// Decodes a single `lsof -F n` field from latin1 bytes (matching `lsofName`).
pub fn lsof_name(field: &[u8]) -> Option<String> {
    let mut bytes = Vec::with_capacity(field.len());
    let mut at = 0;
    while at < field.len() {
        let ch = field[at];
        if ch != b'\\' {
            bytes.push(ch);
            at += 1;
            continue;
        }
        let next = *field.get(at + 1)?;
        match next {
            b'b' => {
                bytes.push(8);
                at += 2;
            }
            b'f' => {
                bytes.push(12);
                at += 2;
            }
            b'n' => {
                bytes.push(10);
                at += 2;
            }
            b'r' => {
                bytes.push(13);
                at += 2;
            }
            b't' => {
                bytes.push(9);
                at += 2;
            }
            b'\\' => {
                bytes.push(92);
                at += 2;
            }
            b'x' => {
                let h1 = *field.get(at + 2)?;
                let h2 = *field.get(at + 3)?;
                let val = hex_byte(h1, h2)?;
                bytes.push(val);
                at += 4;
            }
            _ => return None,
        }
    }
    String::from_utf8(bytes).ok()
}

fn hex_byte(h1: u8, h2: u8) -> Option<u8> {
    let hi = match h1 {
        b'0'..=b'9' => h1 - b'0',
        b'a'..=b'f' => h1 - b'a' + 10,
        b'A'..=b'F' => h1 - b'A' + 10,
        _ => return None,
    };
    let lo = match h2 {
        b'0'..=b'9' => h2 - b'0',
        b'a'..=b'f' => h2 - b'a' + 10,
        b'A'..=b'F' => h2 - b'A' + 10,
        _ => return None,
    };
    Some((hi << 4) | lo)
}

/// One file listed by `lsof -FpDin` with its `dev:ino` identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldName {
    pub name: String,
    pub id: Option<String>,
}

/// Parses raw `lsof -FpDin` bytes into per-PID `Option<Vec<HeldName>>` listings.
/// A `None` value for a PID indicates a malformed or control-character filename (fail closed).
pub fn parse_lsof_output(raw: &[u8]) -> IndexMap<u64, Option<Vec<HeldName>>> {
    let mut fresh: IndexMap<u64, Option<Vec<HeldName>>> = IndexMap::new();
    let mut current: Option<u64> = None;
    let mut device: Option<String> = None;
    let mut inode: Option<String> = None;

    for line in raw.split(|&b| b == b'\n') {
        let Some(&tag) = line.first() else { continue };
        let rest = &line[1..];
        match tag {
            b'p' => {
                if let Ok(s) = std::str::from_utf8(rest)
                    && let Ok(pid) = s.parse::<u64>()
                {
                    current = Some(pid);
                    fresh.insert(pid, Some(Vec::new()));
                    device = None;
                    inode = None;
                }
            }
            b'f' => {
                device = None;
                inode = None;
            }
            b'D' => {
                if let Ok(s) = std::str::from_utf8(rest)
                    && let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
                    && !hex.is_empty()
                    && hex.bytes().all(|b| b.is_ascii_hexdigit())
                    && let Ok(val) = u128::from_str_radix(hex, 16)
                {
                    device = Some(val.to_string());
                }
            }
            b'i' => {
                if let Ok(s) = std::str::from_utf8(rest)
                    && !s.is_empty()
                    && s.bytes().all(|b| b.is_ascii_digit())
                {
                    inode = Some(s.to_string());
                }
            }
            b'n' => {
                if let Some(pid) = current {
                    let decoded = lsof_name(rest);
                    let has_ctrl = decoded
                        .as_ref()
                        .is_some_and(|name| name.bytes().any(|b| b <= 0x1f || b == 0x7f));
                    if decoded.is_none() || has_ctrl {
                        fresh.insert(pid, None);
                    } else if let Some(name) = decoded
                        && let Some(Some(files)) = fresh.get_mut(&pid)
                    {
                        let id = match (&device, &inode) {
                            (Some(d), Some(i)) => Some(format!("{d}:{i}")),
                            _ => None,
                        };
                        files.push(HeldName { name, id });
                    }
                    device = None;
                    inode = None;
                }
            }
            _ => {}
        }
    }
    fresh
}

/// Outcome of an injected macOS `lsof` execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LsofOutcome {
    /// Complete output within `LSOF_MAX_BYTES` and exit code 0 or 1.
    Complete { exit_code: i32, stdout: Vec<u8> },
    /// Output exceeded cap, timed out, failed to spawn, or exited with another code.
    Failed,
}

/// Injectable backend for [`DarwinOpenFilesCache`], eliminating host `lsof`/kernel dependencies.
pub trait DarwinLsofBackend {
    fn now_ms(&self) -> f64;
    fn process_start_identity(&self, pid: u64) -> Option<u64>;
    fn file_id(&self, path: &str) -> Option<String> {
        file_id(Path::new(path))
    }
    fn run_lsof(&mut self, pids: &[u64]) -> LsofOutcome;
}

#[derive(Debug, Clone)]
struct CachedLsofEntry {
    identity: u64,
    files: Option<Vec<HeldName>>,
    at_ms: f64,
}

/// Caching macOS open-files resolver (matching `darwinOpenFiles` & `sameStarts` in `omp.ts`).
#[derive(Debug, Default)]
pub struct DarwinOpenFilesCache {
    listed: HashMap<u64, CachedLsofEntry>,
}

impl DarwinOpenFilesCache {
    pub fn new() -> Self {
        Self {
            listed: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.listed.clear();
    }

    /// Resolves open files for `pids` verified against `sampled` start identities.
    pub fn open_files<B: DarwinLsofBackend>(
        &mut self,
        pids: &[u64],
        sampled: &HashMap<u64, u64>,
        backend: &mut B,
    ) -> HashMap<u64, Option<Vec<String>>> {
        let now = backend.now_ms();
        self.listed
            .retain(|_, entry| now - entry.at_ms < LSOF_FRESH_MS);

        let mut open: HashMap<u64, Option<Vec<HeldName>>> = HashMap::new();
        let mut unlisted: Vec<(u64, u64)> = Vec::new();
        let mut identities: HashMap<u64, u64> = HashMap::new();

        for &pid in pids {
            let Some(identity) = backend.process_start_identity(pid) else {
                continue;
            };
            if sampled.get(&pid) != Some(&identity) {
                continue;
            }
            identities.insert(pid, identity);
            if let Some(entry) = self.listed.get(&pid)
                && entry.identity == identity
            {
                open.insert(pid, entry.files.clone());
                continue;
            }
            unlisted.push((pid, identity));
        }

        if unlisted.is_empty() {
            return self.same_starts(&open, &identities, backend);
        }

        let query_pids: Vec<u64> = unlisted.iter().map(|(p, _)| *p).collect();
        match backend.run_lsof(&query_pids) {
            LsofOutcome::Complete { exit_code, stdout }
                if (exit_code == 0 || exit_code == 1) && stdout.len() <= LSOF_MAX_BYTES =>
            {
                let fresh = parse_lsof_output(&stdout);
                for (pid, identity) in unlisted {
                    if let Some(held) = fresh.get(&pid) {
                        open.insert(pid, held.clone());
                        self.listed.insert(
                            pid,
                            CachedLsofEntry {
                                identity,
                                files: held.clone(),
                                at_ms: now,
                            },
                        );
                    }
                }
            }
            _ => {}
        }

        self.same_starts(&open, &identities, backend)
    }

    fn same_starts<B: DarwinLsofBackend>(
        &mut self,
        open: &HashMap<u64, Option<Vec<HeldName>>>,
        identities: &HashMap<u64, u64>,
        backend: &B,
    ) -> HashMap<u64, Option<Vec<String>>> {
        let mut names: HashMap<u64, Option<Vec<String>>> = HashMap::new();
        for (&pid, files) in open {
            let current = match files {
                None => true,
                Some(list) => list.iter().all(|item| {
                    !item.name.ends_with(".jsonl")
                        || item
                            .id
                            .as_deref()
                            .is_some_and(|id| backend.file_id(&item.name).as_deref() == Some(id))
                }),
            };
            if !current {
                self.listed.remove(&pid);
            }
            let mapped = if current {
                files
                    .as_ref()
                    .map(|list| list.iter().map(|i| i.name.clone()).collect())
            } else {
                None
            };
            names.insert(pid, mapped);
        }
        let pids_to_check: Vec<u64> = names.keys().copied().collect();
        for pid in pids_to_check {
            if backend.process_start_identity(pid) != identities.get(&pid).copied() {
                names.remove(&pid);
                self.listed.remove(&pid);
            }
        }
        names
    }
}

/// A Windows process table row used by `supervised_omp_starts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsProcessRow {
    pub pid: u64,
    pub parent: u64,
    pub started: Option<u64>,
    pub path: Option<String>,
    pub command_line: Option<String>,
}

/// Splits a Windows command line into argv words (matching `windowsArgv`).
pub fn windows_argv(command_line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    let chars: Vec<char> = command_line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if !in_quotes && (ch == ' ' || ch == '\t') {
            if has_token {
                args.push(std::mem::take(&mut cur));
                has_token = false;
            }
            i += 1;
            continue;
        }
        has_token = true;
        if ch == '"' {
            if in_quotes && chars.get(i + 1) == Some(&'"') {
                cur.push('"');
                i += 2;
            } else {
                in_quotes = !in_quotes;
                i += 1;
            }
        } else {
            cur.push(ch);
            i += 1;
        }
    }
    if has_token {
        args.push(cur);
    }
    args
}

/// Identifies OMP 19.4.2+ supervised child processes on Windows (`supervisedOmpStarts`).
pub fn supervised_omp_starts(
    launchers: &HashMap<u64, String>,
    rows: &[WindowsProcessRow],
    asked_at_ms: u64,
) -> HashMap<u64, u64> {
    let mut starts = HashMap::new();
    let by_pid: HashMap<u64, &WindowsProcessRow> = rows.iter().map(|r| (r.pid, r)).collect();
    let same_exec = |a: &str, b: &str| {
        (Path::new(a).is_absolute() || is_windows_absolute(a)) && a.eq_ignore_ascii_case(b)
    };
    for child in rows {
        let Some(executable) = launchers.get(&child.parent) else {
            continue;
        };
        let Some(child_started) = child.started else {
            continue;
        };
        if child_started >= asked_at_ms {
            continue;
        }
        let (Some(child_path), Some(cmd)) = (&child.path, &child.command_line) else {
            continue;
        };
        let Some(parent) = by_pid.get(&child.parent) else {
            continue;
        };
        let (Some(parent_started), Some(parent_path)) = (parent.started, &parent.path) else {
            continue;
        };
        if parent_started > child_started {
            continue;
        }
        if !same_exec(parent_path, executable) || !same_exec(child_path, executable) {
            continue;
        }
        let argv = windows_argv(cmd);
        if argv.len() >= 2
            && argv[argv.len() - 2] == "__omp_supervised"
            && same_exec(&argv[argv.len() - 1], executable)
        {
            starts.insert(child.pid, child_started);
        }
    }
    starts
}

/// Foreground process descriptor for `omp_pane_route`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OmpForegroundProcess {
    pub pid: Option<u64>,
    pub name: Option<String>,
    pub argv: Option<Vec<String>>,
}

/// Resolved OMP route for a pane (`OmpRoute`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpRoute {
    pub layout: OmpLayout,
    pub pids: Vec<u64>,
    pub environs: HashMap<u64, Vec<String>>,
    pub launch_dir: Option<String>,
    pub starts_of: HashMap<u64, u64>,
    pub asked_at: Option<u64>,
    pub pane_id: Option<String>,
    pub supervised_starts: Option<HashMap<u64, u64>>,
    pub supervised_transcript: Option<String>,
    pub open_files: Option<HashMap<u64, Option<Vec<String>>>>,
}

/// Outcome of `omp_pane_route` (`OmpRoute | "unproved" | null`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OmpPaneRouteResult {
    None,
    Unproved,
    Route(Box<OmpRoute>),
}

/// Injectable provider for `omp_pane_route`.
pub trait OmpPaneProvider {
    fn platform(&self) -> &str {
        "linux"
    }

    fn user_home(&self) -> String;

    fn now_ms(&self) -> u64 {
        0
    }

    fn held_files_on(&self) -> bool {
        false
    }

    fn foreground_processes(&self, pane_id: &str) -> Option<Vec<OmpForegroundProcess>>;

    /// Linux bounded process memory probe.
    fn omp_process_memory(&mut self, pid: u64, include_argv: bool) -> Option<ProcessMemory>;

    /// Linux `/proc/<pid>/stat` start ticks check (used when probe returned `None` with empty argv).
    fn process_start_ticks(&self, pid: u64) -> Option<String> {
        let _ = pid;
        None
    }

    /// macOS routing environment from kernel args.
    fn darwin_routing_environ(&self, pid: u64) -> Option<Vec<String>> {
        let _ = pid;
        None
    }

    /// macOS process start time in microseconds.
    fn darwin_start_time_us(&self, pid: u64) -> Option<u64> {
        let _ = pid;
        None
    }

    /// Windows process table rows.
    fn windows_process_table(&self) -> Option<Vec<WindowsProcessRow>> {
        None
    }
}

/// Resolves the OMP store layout and PIDs for `pane_id` (matching `ompPaneRoute`).
pub fn omp_pane_route<P: OmpPaneProvider>(
    pane_id: &str,
    known_processes: Option<(&[OmpForegroundProcess], Option<u64>)>,
    provider: &mut P,
) -> OmpPaneRouteResult {
    let platform = provider.platform().to_string();
    let windows = platform == "win32";
    let sample_starts = platform == "darwin" && provider.held_files_on();
    let (processes, asked_at) = match known_processes {
        Some((procs, asked_time)) if (!sample_starts && !windows) || asked_time.is_some() => (
            procs.to_vec(),
            asked_time.unwrap_or_else(|| provider.now_ms()),
        ),
        _ => {
            let now = provider.now_ms();
            (
                provider.foreground_processes(pane_id).unwrap_or_default(),
                now,
            )
        }
    };

    let mut layout: Option<OmpLayout> = None;
    let mut pids: Vec<u64> = Vec::new();
    let mut launch_dirs: HashSet<Option<String>> = HashSet::new();
    let mut launchers: HashMap<u64, String> = HashMap::new();
    let mut environs: HashMap<u64, Vec<String>> = HashMap::new();
    let mut starts: HashMap<u64, u64> = HashMap::new();
    let mut unread = false;
    let user_home = provider.user_home();

    for fg in &processes {
        let Some(pid) = fg.pid else { continue };
        let mut argv = fg.argv.clone().unwrap_or_default();
        if windows && argv.is_empty() {
            return OmpPaneRouteResult::Unproved;
        }
        if !argv.is_empty() && (!is_omp_process(&argv) || is_omp_helper(&argv)) {
            continue;
        }
        if sample_starts
            && let Some(start_us) = provider.darwin_start_time_us(pid)
            && u128::from(start_us) < u128::from(asked_at) * 1000
        {
            starts.insert(pid, start_us / 1000);
        }
        let environ: Option<Vec<String>> = if platform == "linux" {
            let need_argv = argv.is_empty();
            let mem = provider.omp_process_memory(pid, need_argv);
            match mem {
                None if !need_argv => return OmpPaneRouteResult::Unproved,
                None => {
                    if provider.process_start_ticks(pid).is_some() {
                        unread = true;
                    }
                    continue;
                }
                Some(m) => {
                    if need_argv {
                        argv = m.argv;
                    }
                    Some(m.environ)
                }
            }
        } else if platform == "darwin" {
            omp_routing_environ(provider.darwin_routing_environ(pid).as_deref())
        } else {
            None
        };

        if !is_omp_process(&argv) || is_omp_helper(&argv) {
            continue;
        }
        let win_env = vec![format!("HOME={user_home}")];
        let env_ref = if windows {
            Some(win_env.as_slice())
        } else {
            environ.as_deref()
        };
        let Some(next) = omp_store_layout(&argv, env_ref, &platform, Some(&user_home)) else {
            return OmpPaneRouteResult::Unproved;
        };
        if let Some(ref cur) = layout
            && cur != &next
        {
            return OmpPaneRouteResult::Unproved;
        }
        layout = Some(next);
        pids.push(pid);
        if windows
            && let Some(a0) = argv.first()
            && (Path::new(a0).is_absolute() || is_windows_absolute(a0))
            && a0.to_ascii_lowercase().ends_with("omp.exe")
        {
            launchers.insert(pid, a0.clone());
        }
        launch_dirs.insert(omp_launch_dir(&argv, &platform));
        if let Some(e) = environ {
            environs.insert(pid, e);
        }
    }

    if unread {
        return OmpPaneRouteResult::Unproved;
    }
    let Some(layout) = layout else {
        return OmpPaneRouteResult::None;
    };
    let supervised_starts = if launchers.is_empty() {
        None
    } else {
        let rows = provider.windows_process_table().unwrap_or_default();
        let s = supervised_omp_starts(&launchers, &rows, asked_at);
        for &pid in s.keys() {
            if !pids.contains(&pid) {
                pids.push(pid);
            }
        }
        Some(s)
    };
    let launch_dir = if launch_dirs.len() == 1 {
        launch_dirs.into_iter().next().flatten()
    } else {
        None
    };
    OmpPaneRouteResult::Route(Box::new(OmpRoute {
        layout,
        pids,
        environs,
        launch_dir,
        starts_of: starts,
        asked_at: if windows { Some(asked_at) } else { None },
        pane_id: if windows {
            Some(pane_id.to_string())
        } else {
            None
        },
        supervised_starts,
        supervised_transcript: None,
        open_files: if windows { Some(HashMap::new()) } else { None },
    }))
}

/// Returns `true` if the OMP session header version is supported (`undefined`, 1, 2, or 3).
pub fn omp_session_version(version: Option<&Value>) -> bool {
    match version {
        None => true,
        Some(v) => matches!(v.as_u64(), Some(1..=3)),
    }
}

struct RouteProbeAdapter<'a> {
    route: &'a OmpRoute,
    inner: &'a dyn HeldTranscriptProbe,
}

impl HeldTranscriptProbe for RouteProbeAdapter<'_> {
    fn terminal_of(&self, pid: u64) -> Option<ProcessTerminal> {
        if let Some(term) = self.inner.terminal_of(pid) {
            return Some(term);
        }
        let env = self.route.environs.get(&pid)?;
        let mut tmux = false;
        let mut tmux_pane: Option<&str> = None;
        for word in env {
            if let Some(v) = word.strip_prefix("TMUX=")
                && !v.is_empty()
            {
                tmux = true;
            } else if let Some(v) = word.strip_prefix("TMUX_PANE=")
                && !v.is_empty()
            {
                tmux_pane = Some(v);
            }
        }
        if tmux && let Some(pane) = tmux_pane {
            return Some(ProcessTerminal {
                id: format!("tmux-{pane}"),
                started_at_ms: 0.0,
            });
        }
        None
    }

    fn open_files_of(&self, pid: u64) -> Option<Option<Vec<String>>> {
        if let Some(ref map) = self.route.open_files {
            Some(map.get(&pid).cloned().unwrap_or(None))
        } else {
            self.inner.open_files_of(pid)
        }
    }

    fn proc_fd_targets(&self, pid: u64) -> Vec<String> {
        self.inner.proc_fd_targets(pid)
    }
}

/// Resolves the held transcript for `route` in `cwd`, falling back to `route.launch_dir`
/// only when `cwd` found nothing (matching `ompRouteTranscript`).
pub fn omp_route_transcript(
    route: &OmpRoute,
    cwd: &str,
    probe: &dyn HeldTranscriptProbe,
) -> Option<String> {
    if let Some(ref sup) = route.supervised_transcript {
        let header = transcript_header(Path::new(sup))?;
        return if omp_session_version(header.version.as_ref()) {
            Some(sup.clone())
        } else {
            None
        };
    }
    let adapter = RouteProbeAdapter {
        route,
        inner: probe,
    };
    let live = held_transcript(&route.layout, cwd, &route.pids, &adapter);
    let candidate = if live.found > 0 {
        live.path
    } else if let Some(ref launch_dir) = route.launch_dir {
        if launch_dir != cwd {
            held_transcript(&route.layout, launch_dir, &route.pids, &adapter).path
        } else {
            None
        }
    } else {
        None
    };
    let path = candidate?;
    let header = transcript_header(Path::new(&path))?;
    if omp_session_version(header.version.as_ref()) {
        Some(path)
    } else {
        None
    }
}

/// Checks if `path` lies at `layout.depth` or `layout.depth + 1` inside `route.layout.sessions`
/// (matching `ompRouteStore`).
pub fn omp_route_store(route: &OmpRoute, path: &str) -> Option<String> {
    if !path.ends_with(".jsonl") || !Path::new(path).is_absolute() {
        return None;
    }
    let parts = store_relative(&route.layout.sessions, path)?;
    let d = usize::from(route.layout.depth);
    if parts.len() == d || parts.len() == d + 1 {
        Some(route.layout.sessions.clone())
    } else {
        None
    }
}

/// Checks if `file` (symlinks resolved) belongs to `route`'s store, has a valid OMP header
/// version, and matches `cwd` when `depth == 1` (matching `ompRouteOwns`).
pub fn omp_route_owns(route: &OmpRoute, file: &str, cwd: &str) -> bool {
    let (Ok(real_store), Ok(real_file)) = (
        fs::canonicalize(&route.layout.sessions),
        fs::canonicalize(file),
    ) else {
        return false;
    };
    let Some(parts) = store_relative(&real_store.to_string_lossy(), &real_file.to_string_lossy())
    else {
        return false;
    };
    let d = usize::from(route.layout.depth);
    if parts.len() != d && parts.len() != d + 1 {
        return false;
    }
    let Some(header) = transcript_header(Path::new(file)) else {
        return false;
    };
    omp_session_version(header.version.as_ref())
        && (route.layout.depth == 2 || same_directory(&header.cwd, cwd))
}

/// Computes the `<data>/blobs` directory beside an OMP managed session store from a transcript
/// path (matching `ompBlobStore`).
pub fn omp_blob_store(transcript: &str) -> Option<String> {
    let real = fs::canonicalize(transcript).ok()?;
    let mut dir = real.parent()?.parent()?;
    for _ in 0..2 {
        if dir.file_name().and_then(|n| n.to_str()) == Some("sessions") {
            return Some(dir.parent()?.join("blobs").to_string_lossy().into_owned());
        }
        dir = dir.parent()?;
    }
    None
}
