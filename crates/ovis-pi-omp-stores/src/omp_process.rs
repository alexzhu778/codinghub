//! 1:1 Rust port of Ovis `v0.5.16` `server/omp-process.ts`.
//!
//! All process inspection is abstracted behind the injectable [`OmpProcessBackend`] trait,
//! ensuring zero host process spawning and 100% deterministic unit & differential testing.

use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Marker line printed by the bounded helper before touching `/proc/<pid>/*`.
pub const PROBE_STARTED: &str = "omp-process-probe: reading";

/// Maximum helper stdout size accepted (1 MiB).
pub const MAX_OUTPUT: usize = 1024 * 1024;

/// Maximum cached `(pid -> ProcessMemory)` entries.
pub const MAX_CACHED: usize = 64;

/// Maximum `/proc/<pid>/environ` bytes accepted (1 MiB).
pub const ENVIRON_MAX: usize = 1024 * 1024;

/// Decoded argv and routing environment of a probed process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMemory {
    pub argv: Vec<String>,
    pub environ: Vec<String>,
}

fn routing_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:HOME|OMP_PROFILE|PI_PROFILE|PI_CONFIG_DIR|PI_CODING_AGENT_DIR|PI_CODING_AGENT_SESSION_DIR|XDG_DATA_HOME|XDG_STATE_HOME|TMUX|TMUX_PANE)=",
        )
        .ok()
    })
    .as_ref()
}

/// Filters `environ` to only the routing variables read by agent store and terminal lookups.
///
/// Returns `None` if `environ` is `None` or contains no non-empty words (matching `ompRoutingEnviron`).
pub fn omp_routing_environ(environ: Option<&[String]>) -> Option<Vec<String>> {
    let words = environ?;
    if !words.iter().any(|w| !w.is_empty()) {
        return None;
    }
    let re = routing_re()?;
    Some(words.iter().filter(|w| re.is_match(w)).cloned().collect())
}

/// Parses field 22 (start time in clock ticks after boot) from Linux `/proc/<pid>/stat` text
/// (matching `processStartTicks`).
pub fn parse_proc_stat_start_ticks(stat: &str) -> Option<String> {
    let close = stat.rfind(')')?;
    let after = stat.get(close + 2..)?;
    let start = after.split(' ').nth(19)?;
    if !start.is_empty() && start.bytes().all(|b| b.is_ascii_digit()) {
        Some(start.to_string())
    } else {
        None
    }
}

/// Parses the process state character (field 3) from `/proc/<pid>/stat` and returns `true`
/// if it is in uninterruptible sleep, zombie, or dead state (`D`, `Z`, `X`, `x`).
pub fn is_proc_stat_blocked_or_dead(stat: &str) -> bool {
    let Some(close) = stat.rfind(')') else {
        return true;
    };
    let Some(after) = stat.get(close + 2..) else {
        return true;
    };
    let Some(state) = after.split(' ').next() else {
        return true;
    };
    matches!(state, "D" | "Z" | "X" | "x")
}

/// Parses NUL-delimited `/proc/<pid>/cmdline` bytes, dropping only the trailing empty entry after
/// the final NUL so empty arguments in the middle or end are preserved.
pub fn parse_proc_nul_words(raw: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(raw);
    let mut words: Vec<String> = text.split('\0').map(ToString::to_string).collect();
    if words.last().is_some_and(String::is_empty) {
        words.pop();
    }
    words
}

/// Returns `true` if the `/proc/sys/kernel/osrelease` string indicates WSL (`microsoft`, case-insensitive).
pub fn is_wsl_from_osrelease(osrelease: &str) -> bool {
    osrelease.to_ascii_lowercase().contains("microsoft")
}

/// Parses the raw stdout stream emitted by the bounded OMP process helper, enforcing
/// [`PROBE_STARTED`], [`MAX_OUTPUT`], JSON shape, and start-tick equality.
pub fn parse_probe_stream(raw: &[u8], expected_start: &str) -> Option<ProcessMemory> {
    if raw.len() > MAX_OUTPUT {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?;
    let newline = text.find('\n')?;
    if &text[..newline] != PROBE_STARTED {
        return None;
    }
    let payload = &text[newline + 1..];
    if payload.len() > MAX_OUTPUT {
        return None;
    }
    let value: Value = serde_json::from_str(payload).ok()?;
    let obj = value.as_object()?;
    if obj.get("start").and_then(Value::as_str) != Some(expected_start) {
        return None;
    }
    let argv_arr = obj.get("argv")?.as_array()?;
    let environ_arr = obj.get("environ")?.as_array()?;
    let mut argv = Vec::with_capacity(argv_arr.len());
    for item in argv_arr {
        argv.push(item.as_str()?.to_string());
    }
    let mut environ = Vec::with_capacity(environ_arr.len());
    for item in environ_arr {
        environ.push(item.as_str()?.to_string());
    }
    Some(ProcessMemory { argv, environ })
}

/// Raw result returned by an [`OmpProcessBackend`] execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeExecution {
    /// Raw stdout bytes from the helper (starting with `PROBE_STARTED\n<json>`).
    Stdout(Vec<u8>),
    /// Helper timed out (either before `PROBE_STARTED` or during the read phase).
    TimedOut,
    /// Helper failed to spawn or exited abnormally.
    Failed,
}

/// Injectable backend for [`OmpProcessProbe`], replacing direct host `/proc` and subprocess calls.
pub trait OmpProcessBackend {
    /// Platform name (only `"linux"` probes process memory).
    fn platform(&self) -> &str {
        "linux"
    }

    /// Reads the process start ticks (field 22 of `/proc/<pid>/stat`), or `None` if gone.
    fn start_ticks(&self, pid: u64) -> Option<String>;

    /// Executes one bounded probe for `pid` (optionally including `argv`).
    fn run_probe(&mut self, pid: u64, include_argv: bool) -> ProbeExecution;
}

/// Options configuring [`OmpProcessProbe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OmpProbeConfig {
    pub max_processes: usize,
    pub max_cached: usize,
}

impl Default for OmpProbeConfig {
    fn default() -> Self {
        Self {
            max_processes: 4,
            max_cached: MAX_CACHED,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedMemory {
    start: String,
    has_argv: bool,
    memory: ProcessMemory,
}

/// Stateful, bounded-cache OMP process memory probe (matching `createOmpProcessProbe`).
#[derive(Debug)]
pub struct OmpProcessProbe<B: OmpProcessBackend> {
    backend: B,
    config: OmpProbeConfig,
    cache: IndexMap<u64, CachedMemory>,
    in_flight: usize,
    warned_saturated: bool,
}

impl<B: OmpProcessBackend> OmpProcessProbe<B> {
    pub fn new(backend: B) -> Self {
        Self::with_config(backend, OmpProbeConfig::default())
    }

    pub fn with_config(backend: B, config: OmpProbeConfig) -> Self {
        Self {
            backend,
            config,
            cache: IndexMap::new(),
            in_flight: 0,
            warned_saturated: false,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    pub fn warned_saturated(&self) -> bool {
        self.warned_saturated
    }

    /// Simulates an external in-flight count (for testing concurrency caps deterministically).
    pub fn set_in_flight(&mut self, count: usize) {
        self.in_flight = count;
    }

    /// Reads `pid`'s memory (optionally with `argv`), caching successful reads per `(pid, start_ticks)`.
    ///
    /// Rejects non-Linux platforms, invalid PIDs (`<= 0` or > `Number.MAX_SAFE_INTEGER`),
    /// start-tick mismatches, oversized or malformed payloads, and saturated concurrency.
    pub fn read(&mut self, pid: i64, include_argv: bool) -> Option<ProcessMemory> {
        if self.backend.platform() != "linux" || pid <= 0 || pid > 9_007_199_254_740_991 {
            return None;
        }
        let uid_pid = pid as u64;
        let Some(start) = self.backend.start_ticks(uid_pid) else {
            self.cache.shift_remove(&uid_pid);
            return None;
        };
        if let Some(cached) = self.cache.get(&uid_pid) {
            if cached.start != start {
                self.cache.shift_remove(&uid_pid);
            } else if cached.has_argv || !include_argv {
                return Some(cached.memory.clone());
            }
        }
        if self.in_flight >= self.config.max_processes {
            self.warned_saturated = true;
            return None;
        }
        self.in_flight += 1;
        let exec = self.backend.run_probe(uid_pid, include_argv);
        self.in_flight = self.in_flight.saturating_sub(1);

        let raw = match exec {
            ProbeExecution::Stdout(bytes) => bytes,
            ProbeExecution::TimedOut | ProbeExecution::Failed => return None,
        };
        let memory = parse_probe_stream(&raw, &start)?;
        if self.cache.len() >= self.config.max_cached && !self.cache.contains_key(&uid_pid) {
            self.cache.shift_remove_index(0);
        }
        self.cache.insert(
            uid_pid,
            CachedMemory {
                start,
                has_argv: include_argv,
                memory: memory.clone(),
            },
        );
        Some(memory)
    }
}
