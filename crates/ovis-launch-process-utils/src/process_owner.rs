//! Process birth and ownership validation (1:1 port of `server/process-owner.ts`).
//!
//! Uses `js_blank` for JavaScript-compatible whitespace handling and injectable host/command
//! abstractions so no real OS signals or subprocesses are invoked implicitly.

use std::sync::OnceLock;

use js_blank::{is_js_whitespace, js_trim};
use ovis_herdr_env::env_traits::{CommandOutput, CommandRequest, Platform};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::LaunchProcessError;

/// Platform-specific process start identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessBirth {
    pub platform: String,
    pub value: String,
}

/// Persisted startup lock / bridge owner descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerRecord {
    pub pid: u64,
    pub generation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub birth: Option<ProcessBirth>,
}

/// Result of reading a process's birth record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum BirthReading {
    Absent,
    Identified { birth: ProcessBirth },
    Unknown,
}

/// Result of probing whether a PID is running (`signal 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessProbe {
    Absent,
    Running,
    Denied,
}

fn digits_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^\d+$").expect("static digits regex")
    })
}

fn lstart_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[A-Z][a-z]{2} [A-Z][a-z]{2} \d{1,2} \d{2}:\d{2}:\d{2} \d{4}$")
            .expect("static lstart regex")
    })
}

fn linux_birth_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}:\d+$")
            .expect("static linux birth regex")
    })
}

/// Extracts field 22 of `/proc/<pid>/stat` (start time in clock ticks after boot),
/// counted after the last `") "` because the command name may contain `") "`.
#[must_use]
pub fn linux_start_ticks(stat: &str) -> Option<String> {
    let end = stat.rfind(") ")?;
    let ticks = stat[end + 2..].split(' ').nth(19)?;
    if digits_re().is_match(ticks) {
        Some(ticks.to_string())
    } else {
        None
    }
}

/// Collapses runs of ECMAScript whitespace (`\s+`) into a single ASCII space after JS trim.
fn collapse_js_whitespace(text: &str) -> String {
    let trimmed = js_trim(text);
    let mut out = String::with_capacity(trimmed.len());
    let mut in_ws = false;
    for ch in trimmed.chars() {
        if is_js_whitespace(ch) {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

/// Parses `ps -o lstart=` output under `LC_ALL=C` and `TZ=UTC`, e.g. `"Wed Oct 21 17:41:40 2026"`.
#[must_use]
pub fn parse_lstart(text: &str) -> Option<String> {
    let value = collapse_js_whitespace(text);
    if lstart_re().is_match(&value) {
        Some(value)
    } else {
        None
    }
}

/// Validates a persisted [`ProcessBirth`] JSON object against its platform's canonical format.
#[must_use]
pub fn parse_birth(birth: &Value) -> Option<ProcessBirth> {
    let obj = birth.as_object()?;
    let platform = obj.get("platform")?.as_str()?;
    let value = obj.get("value")?.as_str()?;
    let valid = match platform {
        "linux" => linux_birth_re().is_match(value),
        "darwin" => parse_lstart(value).as_deref() == Some(value),
        "win32" => digits_re().is_match(value),
        _ => false,
    };
    if valid {
        Some(ProcessBirth {
            platform: platform.to_string(),
            value: value.to_string(),
        })
    } else {
        None
    }
}

/// Maximum safe integer in JavaScript (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Parses and validates a JSON-encoded [`OwnerRecord`].
#[must_use]
pub fn parse_owner_record(text: &str) -> Option<OwnerRecord> {
    let value: Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;

    let pid_val = obj.get("pid")?;
    let pid = if let Some(u) = pid_val.as_u64() {
        if u == 0 || u > MAX_SAFE_INTEGER {
            return None;
        }
        u
    } else if let Some(f) = pid_val.as_f64() {
        if !f.is_finite() || f.fract() != 0.0 || f <= 0.0 || f > MAX_SAFE_INTEGER as f64 {
            return None;
        }
        f as u64
    } else {
        return None;
    };

    let generation = obj.get("generation")?.as_str()?;
    if generation.is_empty() || generation.len() > 200 {
        return None;
    }

    match obj.get("birth") {
        None => Some(OwnerRecord {
            pid,
            generation: generation.to_string(),
            birth: None,
        }),
        Some(birth_val) => {
            let parsed = parse_birth(birth_val)?;
            Some(OwnerRecord {
                pid,
                generation: generation.to_string(),
                birth: Some(parsed),
            })
        }
    }
}

/// Injectable host abstraction for [`read_process_birth`], [`owner_gone`], and [`legacy_owner_replaced`].
pub trait ProcessOwnerHost: Send + Sync {
    /// Current target platform.
    fn platform(&self) -> Platform;
    /// Probes whether `pid` exists (`signal 0`).
    fn probe_process(&self, pid: u64) -> ProcessProbe;
    /// Reads `/proc/<pid>/stat` on Linux.
    fn read_proc_stat(&self, pid: u64) -> Result<String, LaunchProcessError>;
    /// Reads `/proc/sys/kernel/random/boot_id` on Linux.
    fn read_boot_id(&self) -> Result<String, LaunchProcessError>;
    /// Runs an external command (macOS `ps` / Windows `powershell`) via an injectable runner.
    fn run_command(&self, req: &CommandRequest) -> Result<CommandOutput, LaunchProcessError>;
}

fn birth_value(pid: u64, host: &dyn ProcessOwnerHost) -> Option<String> {
    match host.platform() {
        Platform::Linux => {
            let stat = host.read_proc_stat(pid).ok()?;
            let ticks = linux_start_ticks(&stat)?;
            let boot_raw = host.read_boot_id().ok()?;
            let boot = js_trim(&boot_raw);
            if boot.is_empty() {
                None
            } else {
                Some(format!("{boot}:{ticks}"))
            }
        }
        Platform::Darwin => {
            let mut req = CommandRequest::new(
                "/bin/ps",
                vec![
                    "-o".to_string(),
                    "lstart=".to_string(),
                    "-p".to_string(),
                    pid.to_string(),
                ],
            );
            req.timeout_ms = Some(2_000);
            let mut env = ovis_herdr_env::env_traits::EnvMap::new();
            env.insert("LC_ALL".to_string(), "C".to_string());
            env.insert("TZ".to_string(), "UTC".to_string());
            req.env = Some(env);
            let out = host.run_command(&req).ok()?;
            if out.code == Some(0) && !out.timed_out {
                parse_lstart(&String::from_utf8_lossy(&out.stdout))
            } else {
                None
            }
        }
        Platform::Win32 => {
            let script = format!(
                "$p = Get-CimInstance Win32_Process -Filter 'ProcessId={pid}' -ErrorAction SilentlyContinue; if ($p -and $p.CreationDate) {{ ([DateTimeOffset]$p.CreationDate).ToUnixTimeMilliseconds() }}"
            );
            let mut req = CommandRequest::new(
                "powershell",
                vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    script,
                ],
            );
            req.timeout_ms = Some(10_000);
            let out = host.run_command(&req).ok()?;
            if out.code != Some(0) || out.timed_out {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let trimmed = js_trim(&stdout);
            if digits_re().is_match(trimmed) {
                Some(trimmed.to_string())
            } else {
                None
            }
        }
        Platform::Other => None,
    }
}

/// Reads the birth identity of `pid` on `host`.
#[must_use]
pub fn read_process_birth(pid: u64, host: &dyn ProcessOwnerHost) -> BirthReading {
    if host.probe_process(pid) == ProcessProbe::Absent {
        return BirthReading::Absent;
    }
    if let Some(value) = birth_value(pid, host) {
        return BirthReading::Identified {
            birth: ProcessBirth {
                platform: host.platform().as_str().to_string(),
                value,
            },
        };
    }
    if host.probe_process(pid) == ProcessProbe::Absent {
        BirthReading::Absent
    } else {
        BirthReading::Unknown
    }
}

/// Returns `true` on Linux if `pid` is an unreaped zombie process (`state == "Z"`).
#[must_use]
pub fn exited_unreaped(pid: u64, host: &dyn ProcessOwnerHost) -> bool {
    if !host.platform().is_linux() {
        return false;
    }
    let Ok(stat) = host.read_proc_stat(pid) else {
        return false;
    };
    let Some(end) = stat.rfind(") ") else {
        return false;
    };
    stat[end + 2..].split(' ').next() == Some("Z")
}

/// Returns `true` when the recorded owner is proved gone: its PID is free, zombie, or a process
/// with a different birth runs there.
#[must_use]
pub fn owner_gone(pid: u64, birth: Option<&Value>, host: &dyn ProcessOwnerHost) -> bool {
    if host.probe_process(pid) == ProcessProbe::Absent || exited_unreaped(pid, host) {
        return true;
    }
    let Some(recorded) = birth.and_then(parse_birth) else {
        return false;
    };
    if recorded.platform != host.platform().as_str() {
        return false;
    }
    match read_process_birth(pid, host) {
        BirthReading::Absent => true,
        BirthReading::Identified { birth: current } => current.value != recorded.value,
        BirthReading::Unknown => false,
    }
}

/// For legacy PID-only records on Windows: returns `true` if the process currently at `pid`
/// started strictly after `recorded_at` (ms since epoch).
#[must_use]
pub fn legacy_owner_replaced(pid: u64, recorded_at: u64, host: &dyn ProcessOwnerHost) -> bool {
    if !host.platform().is_win32() {
        return false;
    }
    match read_process_birth(pid, host) {
        BirthReading::Identified { birth } => birth
            .value
            .parse::<u64>()
            .is_ok_and(|started_at| started_at > recorded_at),
        BirthReading::Absent | BirthReading::Unknown => false,
    }
}
