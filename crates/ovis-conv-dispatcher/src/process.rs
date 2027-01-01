//! Process probing, stopped-job detection, and foreground root extraction for the 9 supported engines.
//!
//! Mirrors `agentProcesses`, `stoppedAgentJob`, `paneProcessRoots`, `hcAttachWord`,
//! `claudeProcesses`, `claudePanePid`, and `claudePaneSession` in `ovis/server/conversation.ts`.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use js_blank::is_js_whitespace;
use ovis_agent_rules::agent_identity::program_name;
use ovis_claude_store::cli::is_claude_process;
use ovis_claude_store::types::ProcessCandidate;
use ovis_conv_normalize::SupportedEngine;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_launch_process_utils::agent_process::{agent_process_in_front, agent_processes};
use ovis_pane_state::HerdrPane;

use crate::error::{ConvDispatcherError, Result};

/// Maximum depth walked below a shell when probing for stopped jobs (`Ctrl+Z`).
pub const JOB_DEPTH: usize = 6;

/// Maximum number of distinct PIDs inspected during a stopped-job walk.
pub const JOB_PROCESSES: usize = 256;

/// Foreground process visibility capability reported by the terminal multiplexer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForegroundCapability {
    /// Multiplexer reports every process in the foreground job (`herdr`).
    #[default]
    Job,
    /// Multiplexer reports only the foreground job leader (`herdr-core`).
    Leader,
}

/// Extracted foreground root info for a pane (strictly for supported engines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneProcessRoots {
    pub environ: Option<Vec<String>>,
    pub pid: Option<u64>,
    pub cwd: Option<String>,
    pub processes: Option<PaneProcessInfo>,
}

/// Summary of a resolved Claude pane session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudePaneSession {
    pub path: String,
    pub started_at: Option<u64>,
    pub pid: Option<u64>,
}

/// Injectable process probe trait (zero subprocess spawning, 100% deterministic in tests).
pub trait ProcessProbe {
    /// Fetch `pane.process_info` for `pane_id`.
    fn pane_process_info(&self, pane_id: &str) -> Option<PaneProcessInfo>;

    /// Multiplexer foreground capability (`Job` vs `Leader`).
    fn foreground_capability(&self) -> ForegroundCapability {
        ForegroundCapability::Job
    }

    /// Read process environment variables (`KEY=VALUE` entries) for `pid`.
    fn process_environ(&self, _pid: u64) -> Option<Vec<String>> {
        None
    }

    /// Whether an `hc attach` client process reaches this server's core socket.
    fn reaches_own_core(&self, _client_pid: u64) -> bool {
        false
    }

    /// Return Claude processes under a job leader (used when capability is `Leader`).
    fn job_claude(&self, _leader_pid: u64) -> Vec<PaneProcessInfoProcess> {
        Vec::new()
    }

    /// Return the start timestamp (ms) of `pid`, if available.
    fn process_started_at(&self, _pid: u64) -> Option<u64> {
        None
    }
}

/// Re-export baseline `agent_processes` and `agent_process_in_front`.
pub use ovis_launch_process_utils::agent_process::{
    agent_process_in_front as select_agent_process_in_front,
    agent_processes as select_agent_processes,
};

/// Strict 9-engine wrapper over [`agent_processes`]: rejects unsupported/pruned engines
/// with [`ConvDispatcherError::UnsupportedEngine`].
pub fn agent_processes_checked<'a>(
    processes: &'a [PaneProcessInfoProcess],
    agent: &str,
) -> Result<Vec<&'a PaneProcessInfoProcess>> {
    let engine = SupportedEngine::parse(agent)
        .map_err(|_| ConvDispatcherError::UnsupportedEngine(agent.to_string()))?;
    Ok(agent_processes(processes, engine.as_str()))
}

/// Parses a Linux `/proc/<pid>/stat` line into `(comm, state, ppid)`.
///
/// The command name inside `(...)` may itself contain `) `, so we locate the first `(`
/// and the last `)`.
#[must_use]
pub fn parse_proc_stat(text: &str) -> Option<(String, String, String)> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close <= open {
        return None;
    }
    let name = text[open + 1..close].to_string();
    let rest = text.get(close + 2..)?;
    let mut fields = rest.split(' ');
    let state = fields.next().unwrap_or("").to_string();
    let parent = fields.next().unwrap_or("").to_string();
    Some((name, state, parent))
}

fn read_proc_stat(proc_root: &Path, pid: &str) -> Option<(String, String, String)> {
    let text = fs::read_to_string(proc_root.join(pid).join("stat")).ok()?;
    parse_proc_stat(&text)
}

fn proc_is_agent(proc_root: &Path, pid_str: &str, comm: &str, agent: &str) -> bool {
    let cmdline = fs::read_to_string(proc_root.join(pid_str).join("cmdline")).unwrap_or_default();
    let argv: Vec<String> = cmdline
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if program_name(comm) == agent {
        return true;
    }
    let entry = PaneProcessInfoProcess {
        argv: Some(argv),
        argv0: None,
        cmdline: None,
        cwd: None,
        name: comm.to_string(),
        pid: pid_str.parse::<u64>().unwrap_or(0),
    };
    !agent_processes(&[entry], agent).is_empty()
}

/// Whether `shell_pid` holds `agent` as a stopped job (`Ctrl+Z`, state `T`) under `proc_root`.
///
/// Mirrors `stoppedAgentJob` in `ovis/server/conversation.ts:1516-1560`.
/// Rejects unsupported/pruned engines with [`ConvDispatcherError::UnsupportedEngine`].
pub fn stopped_agent_job(
    shell_pid: u64,
    agent: &str,
    pid: Option<u64>,
    proc_root: &Path,
) -> Result<bool> {
    let engine = SupportedEngine::parse(agent)
        .map_err(|_| ConvDispatcherError::UnsupportedEngine(agent.to_string()))?;
    let agent_name = engine.as_str();
    let shell_str = shell_pid.to_string();

    if let Some(target_pid) = pid {
        let target_str = target_pid.to_string();
        let Some((name, state, mut parent)) = read_proc_stat(proc_root, &target_str) else {
            return Ok(false);
        };
        if state != "T" || !proc_is_agent(proc_root, &target_str, &name, agent_name) {
            return Ok(false);
        }
        for _ in 0..JOB_DEPTH {
            if parent == shell_str {
                return Ok(true);
            }
            let Some((_, _, next_parent)) = read_proc_stat(proc_root, &parent) else {
                return Ok(false);
            };
            if next_parent == parent {
                return Ok(false);
            }
            parent = next_parent;
        }
        return Ok(false);
    }

    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(shell_str.clone());
    let mut level: Vec<String> = vec![shell_str];

    for _ in 0..JOB_DEPTH {
        if level.is_empty() {
            break;
        }
        let mut next: Vec<String> = Vec::new();
        for parent in &level {
            let task_dir = proc_root.join(parent).join("task");
            let Ok(entries) = fs::read_dir(&task_dir) else {
                continue;
            };
            let mut combined = String::new();
            for entry in entries.flatten() {
                let children_path = entry.path().join("children");
                if let Ok(content) = fs::read_to_string(&children_path) {
                    if !combined.is_empty() {
                        combined.push(' ');
                    }
                    combined.push_str(&content);
                }
            }
            for child in combined.split(is_js_whitespace).filter(|s| !s.is_empty()) {
                if seen.contains(child) || seen.len() > JOB_PROCESSES {
                    continue;
                }
                seen.insert(child.to_string());
                next.push(child.to_string());
                if let Some((name, state, _)) = read_proc_stat(proc_root, child)
                    && state == "T"
                    && proc_is_agent(proc_root, child, &name, agent_name)
                {
                    return Ok(true);
                }
            }
        }
        level = next;
    }

    Ok(false)
}

/// Extracts the target terminal address from an `hc attach <t>` / `herdr-core attach <t>` argv.
///
/// Mirrors `hcAttachWord` in `ovis/server/conversation.ts:1644-1648`.
#[must_use]
pub fn hc_attach_word(argv: Option<&[String]>) -> Option<&str> {
    let args = argv?;
    if args.len() != 3 || args[1] != "attach" {
        return None;
    }
    let program = program_name(&args[0]);
    if program != "hc" && program != "herdr-core" {
        return None;
    }
    let target = args[2].as_str();
    if !target.is_empty() && target.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(target)
    } else {
        None
    }
}

fn to_claude_candidate(entry: &PaneProcessInfoProcess) -> ProcessCandidate {
    ProcessCandidate {
        name: Some(entry.name.clone()),
        argv0: entry.argv0.clone(),
        argv: entry.argv.clone(),
    }
}

/// Returns the Claude processes in a pane's foreground, following `hc attach <t>` or
/// foreground job children when the multiplexer reports only the job leader.
///
/// Mirrors `claudeProcesses` in `ovis/server/conversation.ts:1684-1704`.
pub fn claude_processes<P: ProcessProbe>(
    pane_id: &str,
    known: Option<Option<&PaneProcessInfo>>,
    viewed: bool,
    probe: &P,
) -> Vec<PaneProcessInfoProcess> {
    let owned_info: Option<PaneProcessInfo>;
    let info: Option<&PaneProcessInfo> = match known {
        Some(supplied) => supplied,
        None => {
            owned_info = probe.pane_process_info(pane_id);
            owned_info.as_ref()
        }
    };

    let Some(info) = info else {
        return Vec::new();
    };

    let front: Vec<PaneProcessInfoProcess> = info
        .foreground_processes
        .iter()
        .filter(|entry| is_claude_process(&to_claude_candidate(entry)))
        .cloned()
        .collect();

    if viewed && info.pane_id != pane_id {
        return Vec::new();
    }
    if !front.is_empty() {
        return front;
    }
    if probe.foreground_capability() != ForegroundCapability::Leader {
        return Vec::new();
    }
    let Some(leader) = info.foreground_processes.first() else {
        return Vec::new();
    };
    if !viewed && let Some(word) = hc_attach_word(leader.argv.as_deref()) {
        return if probe.reaches_own_core(leader.pid) {
            claude_processes(word, None, true, probe)
        } else {
            Vec::new()
        };
    }
    probe.job_claude(leader.pid)
}

/// Returns the PID of the unique foreground Claude process in `pane`, if any.
///
/// Mirrors `claudePanePid` in `ovis/server/conversation.ts:1706-1709`.
pub fn claude_pane_pid<P: ProcessProbe>(pane: &HerdrPane, probe: &P) -> Option<u64> {
    let processes = claude_processes(&pane.pane_id, None, false, probe);
    if processes.len() == 1 {
        Some(processes[0].pid)
    } else {
        None
    }
}

/// Extracts foreground process roots (`pid`, `cwd`, `environ`) for a supported agent pane.
///
/// Mirrors `paneProcessRoots` in `ovis/server/conversation.ts:1562-1621` (with pruned engines omitted).
pub fn pane_process_roots<P: ProcessProbe>(
    pane_id: &str,
    agent: Option<&str>,
    probe: &P,
) -> Result<PaneProcessRoots> {
    let processes = probe.pane_process_info(pane_id);
    let matched = match agent {
        Some(name) if !name.is_empty() => {
            let engine = SupportedEngine::parse(name)
                .map_err(|_| ConvDispatcherError::UnsupportedEngine(name.to_string()))?;
            let foreground = processes
                .as_ref()
                .map(|p| p.foreground_processes.as_slice())
                .unwrap_or(&[]);
            agent_processes(foreground, engine.as_str())
                .into_iter()
                .next()
                .cloned()
        }
        _ => None,
    };

    let environ = matched
        .as_ref()
        .and_then(|entry| probe.process_environ(entry.pid));
    let pid = matched.as_ref().map(|entry| entry.pid);
    let cwd = matched
        .as_ref()
        .and_then(|entry| entry.cwd.as_deref())
        .filter(|s| !s.is_empty())
        .map(String::from);

    Ok(PaneProcessRoots {
        environ,
        pid,
        cwd,
        processes,
    })
}

/// Convenience helper checking whether `agent_process_in_front` matches a supported engine.
pub fn supported_agent_process_in_front<'a>(
    info: Option<&'a PaneProcessInfo>,
    agent: Option<&str>,
    bound: Option<u64>,
    held: Option<u64>,
) -> Result<Option<&'a PaneProcessInfoProcess>> {
    if let Some(name) = agent.filter(|a| !a.is_empty()) {
        let engine = SupportedEngine::parse(name)
            .map_err(|_| ConvDispatcherError::UnsupportedEngine(name.to_string()))?;
        return Ok(agent_process_in_front(
            info,
            Some(engine.as_str()),
            bound,
            held,
        ));
    }
    Ok(agent_process_in_front(info, None, bound, held))
}
