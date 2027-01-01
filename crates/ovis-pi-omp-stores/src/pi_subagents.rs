//! 1:1 Rust port of Ovis `v0.5.16` `server/pi-subagents.ts`.
//!
//! Reads background subagent runs from `<temp root>/async-subagent-runs/<run id>/status.json`,
//! evaluates liveness via an injectable `RunChecks` trait, matches runs to Pi sessions, and
//! formats task rows.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use indexmap::{IndexMap, IndexSet};
use ovis_file_reader::user_home::EnvLookup;
use ovis_grok_omp_acp_readers::protocol::format_iso_ms;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::common::{join_posix, js_trim, open_nonblock_readonly, resolve_posix};
use crate::pi::{
    PiProvider, PiTranscriptPath, is_pi_process, pi_transcript_path, pi_unwritten_header_id,
};

pub const MAX_RUNS: usize = 256;
pub const MAX_LISTING: usize = 4096;
pub const ACTIVE_MARKERS: &str = ".active-runs";
pub const MAX_STATUS_BYTES: u64 = 256 * 1024;
pub const MAX_LISTED: usize = 50;
pub const PID_SLACK_MS: f64 = 60_000.0;
pub const NO_PID_LIVE_MS: f64 = 3_600_000.0;
pub const UNPROVEN_PID_LIVE_MS: f64 = 24.0 * 3_600_000.0;

/// Parsed status of a `pi-subagents` background run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiRun {
    pub id: String,
    pub session: Option<String>,
    pub state: String,
    pub pid: Option<u64>,
    pub boot_id: Option<String>,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub last_update: Option<f64>,
    pub title: Option<String>,
    pub agents: Vec<String>,
    pub model: Option<String>,
    pub turns: Option<f64>,
    pub tool_calls: Option<f64>,
}

/// Wire status of a Pi subagent task row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PiTaskStatus {
    Running,
    Lost,
    Completed,
    Cancelled,
    Failed,
}

/// Task row produced by `pi_subagent_tasks` (matching Ovis `OmoTask` wire shape).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PiSubagentTask {
    pub id: String,
    pub title: String,
    pub category: Option<String>,
    pub model: Option<String>,
    pub status: PiTaskStatus,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub turns: Option<f64>,
    pub tool_calls: Option<f64>,
    pub tokens: Option<u64>,
    pub detail_kind: Option<String>,
}

/// Injectable process liveness / boot checks for `pi_run_live` and `pi_subagent_tasks`.
pub trait RunChecks {
    fn alive(&self, pid: u64) -> bool;
    fn start_of(&self, pid: u64) -> Option<f64>;
    fn boot_id(&self) -> Option<&str>;
}

/// Cached entry for `read_pi_runs`.
#[derive(Debug, Clone)]
pub struct CachedPiRun {
    pub stamp: String,
    pub run: Option<PiRun>,
}

fn clean_scope_part(raw: &str) -> String {
    let trimmed = js_trim(raw);
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in trimmed.chars() {
        let ok = ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-');
        if ok {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let stripped = out.trim_matches('-');
    if stripped.is_empty() {
        "unknown".to_string()
    } else {
        stripped.to_string()
    }
}

fn scope<F>(value: F, uid: Option<u32>) -> String
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(u) = uid {
        return format!("uid-{u}");
    }
    for name in ["USERNAME", "USER", "LOGNAME"] {
        if let Some(found) = value(name) {
            return format!("user-{}", clean_scope_part(&found));
        }
    }
    if let Some(home) = value("USERPROFILE").or_else(|| value("HOME")) {
        return format!("home-{}", clean_scope_part(&home));
    }
    "shared".to_string()
}

fn strip_trailing_slashes_posix(s: &str) -> String {
    if s.len() <= 1 {
        return s.to_string();
    }
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn strip_trailing_backslashes_win(s: &str) -> String {
    let mut end = s.len();
    while end > 0 && s.as_bytes()[end - 1] == b'\\' {
        if end >= 2 && s.as_bytes()[end - 2] == b':' {
            break;
        }
        end -= 1;
    }
    s[..end].to_string()
}

/// Computes the `async-subagent-runs` directory for a Pi process environment
/// (matching `piSubagentRunsDir`).
pub fn pi_subagent_runs_dir<E: EnvLookup + ?Sized>(
    environ: Option<&[String]>,
    host_env: &E,
    cwd: &str,
    platform: &str,
    uid: Option<u32>,
    default_tmpdir: &str,
) -> String {
    let value = |name: &str| -> Option<String> {
        let v = match environ {
            None => host_env.get_var(name),
            Some(env) => {
                let prefix = format!("{name}=");
                env.iter()
                    .find_map(|w| w.strip_prefix(&prefix))
                    .map(ToString::to_string)
            }
        };
        v.filter(|s| !s.is_empty())
    };
    if let Some(configured) = value("PI_SUBAGENTS_TEMP_ROOT")
        .map(|s| js_trim(&s).to_string())
        .filter(|s| !s.is_empty())
    {
        let resolved = if Path::new(&configured).is_absolute() || cwd.is_empty() {
            configured
        } else {
            resolve_posix(cwd, &configured)
        };
        return join_posix(&resolved, "async-subagent-runs");
    }
    let temp = if environ.is_some() {
        if platform == "win32" {
            let raw = value("TEMP").or_else(|| value("TMP")).unwrap_or_else(|| {
                let sys = value("SystemRoot")
                    .or_else(|| value("windir"))
                    .unwrap_or_else(|| "C:\\Windows".to_string());
                format!("{sys}\\temp")
            });
            strip_trailing_backslashes_win(&raw)
        } else {
            let raw = value("TMPDIR")
                .or_else(|| value("TMP"))
                .or_else(|| value("TEMP"))
                .unwrap_or_else(|| "/tmp".to_string());
            strip_trailing_slashes_posix(&raw)
        }
    } else {
        default_tmpdir.to_string()
    };
    let scoped = format!("pi-subagents-{}", scope(value, uid));
    if platform == "win32" {
        format!("{temp}\\{scoped}\\async-subagent-runs")
    } else {
        join_posix(&join_posix(&temp, &scoped), "async-subagent-runs")
    }
}

fn non_empty_text(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    let trimmed = js_trim(s);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn non_negative_count(value: Option<&Value>) -> Option<f64> {
    let n = value?.as_f64()?;
    if n.is_finite() && n >= 0.0 {
        Some(n)
    } else {
        None
    }
}

fn positive_safe_pid(value: Option<&Value>) -> Option<u64> {
    let v = value?;
    if let Some(u) = v.as_u64()
        && u > 0
        && u <= 9_007_199_254_740_991
    {
        return Some(u);
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f.fract() == 0.0
        && f > 0.0
        && f <= 9_007_199_254_740_991.0
    {
        return Some(f as u64);
    }
    None
}

/// Parses a `status.json` object into a `PiRun` (matching `piRun`).
pub fn pi_run(id: &str, status: &Map<String, Value>) -> PiRun {
    let empty_map = Map::new();
    let steps: Vec<&Map<String, Value>> = status
        .get("steps")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| v.as_object().unwrap_or(&empty_map))
                .collect()
        })
        .unwrap_or_default();
    let first = steps.first().copied().unwrap_or(&empty_map);
    let mut agents_set: IndexSet<String> = IndexSet::new();
    for step in &steps {
        if let Some(agent) = non_empty_text(step.get("agent")) {
            agents_set.insert(agent);
        }
    }
    let sum_key = |key: &str| -> Option<f64> {
        let mut total: Option<f64> = None;
        for step in &steps {
            if let Some(c) = non_negative_count(step.get(key)) {
                total = Some(total.unwrap_or(0.0) + c);
            }
        }
        total
    };
    PiRun {
        id: non_empty_text(status.get("runId")).unwrap_or_else(|| id.to_string()),
        session: non_empty_text(status.get("sessionId")),
        state: non_empty_text(status.get("state")).unwrap_or_else(|| "unknown".to_string()),
        pid: positive_safe_pid(status.get("pid")),
        boot_id: non_empty_text(status.get("bootId")),
        started_at: non_negative_count(status.get("startedAt")),
        ended_at: non_negative_count(status.get("endedAt")),
        last_update: non_negative_count(status.get("lastUpdate")),
        title: non_empty_text(first.get("label"))
            .or_else(|| non_empty_text(first.get("sessionName")))
            .or_else(|| non_empty_text(status.get("label"))),
        agents: agents_set.into_iter().collect(),
        model: non_empty_text(first.get("model"))
            .or_else(|| non_empty_text(first.get("launchModel"))),
        turns: non_negative_count(status.get("turnCount")).or_else(|| sum_key("turnCount")),
        tool_calls: non_negative_count(status.get("toolCount")).or_else(|| sum_key("toolCount")),
    }
}

fn own_folder(path: &Path, uid: Option<u32>) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        uid.is_none_or(|expected| meta.uid() == expected)
    }
    #[cfg(not(unix))]
    {
        let _ = uid;
        true
    }
}

fn read_status_json(path: &Path) -> Option<Map<String, Value>> {
    // Reject symlinks (`O_NOFOLLOW` parity)
    let sym = fs::symlink_metadata(path).ok()?;
    if !sym.is_file() || sym.len() > MAX_STATUS_BYTES {
        return None;
    }
    let file = open_nonblock_readonly(path)?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_STATUS_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_STATUS_BYTES + 1).read_to_end(&mut buf).ok()?;
    if (buf.len() as u64) > MAX_STATUS_BYTES {
        return None;
    }
    let parsed: Value = serde_json::from_slice(&buf).ok()?;
    match parsed {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn listed_names(dir: &Path, limit: usize) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .take(limit)
        .collect()
}

fn status_stamp(dir: &Path, name: &str) -> Option<(String, f64)> {
    let meta = fs::symlink_metadata(dir.join(name).join("status.json")).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0);
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    #[cfg(not(unix))]
    let ino = 0u64;
    Some((format!("{}:{}:{}", ino, meta.len(), mtime_ms), mtime_ms))
}

/// Reads active (and optionally recent completed) `pi-subagents` runs from `dir`,
/// caching parsed results by file stat stamp (matching `readPiRuns`).
pub fn read_pi_runs(
    dir: &Path,
    cache: &mut HashMap<String, CachedPiRun>,
    all: bool,
    uid: Option<u32>,
) -> Vec<PiRun> {
    if !own_folder(dir, uid) {
        cache.clear();
        return Vec::new();
    }
    let mut stamps: IndexMap<String, String> = IndexMap::new();
    for name in listed_names(&dir.join(ACTIVE_MARKERS), MAX_RUNS) {
        if let Some((stamp, _)) = status_stamp(dir, &name) {
            stamps.insert(name, stamp);
        }
    }
    if all {
        let mut newest: Vec<(String, String, f64)> = listed_names(dir, MAX_LISTING)
            .into_iter()
            .filter_map(|name| {
                let (stamp, at) = status_stamp(dir, &name)?;
                Some((name, stamp, at))
            })
            .collect();
        newest.sort_by(|a, b| b.2.total_cmp(&a.2));
        for (name, stamp, _) in newest {
            if stamps.len() >= MAX_RUNS {
                break;
            }
            stamps.insert(name, stamp);
        }
    }
    cache.retain(|name, _| stamps.contains_key(name));
    let mut runs = Vec::new();
    for (name, stamp) in stamps {
        let needs_read = cache.get(&name).is_none_or(|c| c.stamp != stamp);
        if needs_read {
            let status_path = dir.join(&name).join("status.json");
            let parsed = read_status_json(&status_path).map(|obj| pi_run(&name, &obj));
            cache.insert(name.clone(), CachedPiRun { stamp, run: parsed });
        }
        if let Some(run) = cache.get(&name).and_then(|c| c.run.clone()) {
            runs.push(run);
        }
    }
    runs
}

/// Evaluates whether a `PiRun` is still live (matching `piRunLive`).
pub fn pi_run_live(run: &PiRun, now_ms: f64, checks: &dyn RunChecks) -> bool {
    if run.state != "queued" && run.state != "running" {
        return false;
    }
    let Some(pid) = run.pid else {
        let last = run.last_update.or(run.started_at).unwrap_or(0.0);
        return now_ms - last < NO_PID_LIVE_MS;
    };
    if let (Some(run_boot), Some(sys_boot)) = (run.boot_id.as_deref(), checks.boot_id())
        && run_boot != sys_boot
    {
        return false;
    }
    if !checks.alive(pid) {
        return false;
    }
    let Some(started) = checks.start_of(pid) else {
        return checks.boot_id().is_some()
            || now_ms - run.started_at.unwrap_or(0.0) < UNPROVEN_PID_LIVE_MS;
    };
    match run.started_at {
        None => true,
        Some(run_started) => started <= run_started + PID_SLACK_MS,
    }
}

/// Filters `runs` to those belonging to the Pi session at `path` (by exact path, canonical path,
/// or unwritten header UUID), matching `sessionRuns`.
pub fn session_runs(runs: &[PiRun], path: &str) -> Vec<PiRun> {
    let mut names = HashSet::new();
    names.insert(path.to_string());
    if let Ok(real) = fs::canonicalize(path) {
        names.insert(real.to_string_lossy().into_owned());
    }
    let id = pi_unwritten_header_id(path);
    if let Some(ref uuid) = id {
        names.insert(uuid.clone());
    }
    runs.iter()
        .filter(|run| {
            let Some(ref sess) = run.session else {
                return false;
            };
            names.contains(sess)
                || id
                    .as_deref()
                    .is_some_and(|uuid| pi_unwritten_header_id(sess).as_deref() == Some(uuid))
        })
        .cloned()
        .collect()
}

/// Formats `runs` into sorted `PiSubagentTask` rows (running first, then newest `started_at`,
/// capped at `MAX_LISTED`), matching `piSubagentTasks`.
pub fn pi_subagent_tasks(
    runs: &[PiRun],
    now_ms: f64,
    checks: &dyn RunChecks,
) -> Vec<PiSubagentTask> {
    let mut tasks: Vec<PiSubagentTask> = runs
        .iter()
        .map(|run| {
            let live = pi_run_live(run, now_ms, checks);
            let status = if live {
                PiTaskStatus::Running
            } else if run.state == "queued" || run.state == "running" {
                PiTaskStatus::Lost
            } else if run.state == "complete" {
                PiTaskStatus::Completed
            } else if run.state == "paused" || run.state == "stopped" {
                PiTaskStatus::Cancelled
            } else {
                PiTaskStatus::Failed
            };
            let title = run.title.clone().unwrap_or_else(|| {
                if run.agents.is_empty() {
                    run.id.clone()
                } else {
                    run.agents.join(" → ")
                }
            });
            let category = if run.agents.is_empty() {
                None
            } else {
                Some(run.agents.join(", "))
            };
            PiSubagentTask {
                id: run.id.clone(),
                title,
                category,
                model: run.model.clone(),
                status,
                started_at: run.started_at.and_then(format_iso_ms),
                ended_at: if live {
                    None
                } else {
                    run.ended_at.and_then(format_iso_ms)
                },
                turns: run.turns,
                tool_calls: run.tool_calls,
                tokens: None,
                detail_kind: None,
            }
        })
        .collect();
    tasks.sort_by(|a, b| {
        let ord_a = usize::from(a.status == PiTaskStatus::Running);
        let ord_b = usize::from(b.status == PiTaskStatus::Running);
        ord_b.cmp(&ord_a).then_with(|| {
            let sa = a.started_at.as_deref().unwrap_or("");
            let sb = b.started_at.as_deref().unwrap_or("");
            sb.cmp(sa)
        })
    });
    tasks.truncate(MAX_LISTED);
    tasks
}

/// Resolved Pi session and its subagent runs directory (`resolvePiRuns`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPiRuns {
    pub path: String,
    pub owner: Option<String>,
    pub runs: String,
}

/// Resolves the active written Pi transcript and its subagent runs directory for `pane_id`.
pub fn resolve_pi_runs<E: EnvLookup + ?Sized>(
    pane_id: &str,
    session_dir: &str,
    host_env: &E,
    uid: Option<u32>,
    default_tmpdir: &str,
    provider: &dyn PiProvider,
) -> Option<ResolvedPiRuns> {
    let found = pi_transcript_path(pane_id, session_dir, false, provider)?;
    let path = match found {
        PiTranscriptPath::Written { path, .. } => path,
        PiTranscriptPath::Unwritten { .. } => return None,
    };
    let processes = provider.foreground_processes(pane_id).unwrap_or_default();
    let pis: Vec<(u64, Option<String>)> = processes
        .iter()
        .filter_map(|entry| {
            let pid = entry.pid?;
            let argv = match &entry.argv {
                Some(a) if !a.is_empty() => a.clone(),
                _ => provider.argv_of(pid)?,
            };
            if !argv.is_empty() && is_pi_process(&argv) {
                Some((pid, entry.cwd.clone()))
            } else {
                None
            }
        })
        .collect();
    let pi = if pis.len() == 1 { Some(&pis[0]) } else { None };
    let environ = pi.and_then(|(pid, _)| provider.environ_of(*pid));
    let cwd = pi.and_then(|(_, c)| c.as_deref()).unwrap_or("");
    let runs = pi_subagent_runs_dir(
        environ.as_deref(),
        host_env,
        cwd,
        provider.platform(),
        uid,
        default_tmpdir,
    );
    Some(ResolvedPiRuns {
        path,
        owner: pi.map(|(pid, _)| pid.to_string()),
        runs,
    })
}
