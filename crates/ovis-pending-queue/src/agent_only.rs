//! Agent-only foreground process verification rules (`runsAgentProgram`, `runsOtherProgram`,
//! `agentRuns`, `processName`, `withoutEscapes` from `server/core/pending.ts`).
//!
//! Strictly scoped to the 12 retained engines (`agy`, `claude`, `codex`, `copilot`, `devin`,
//! `grok`, `kimi`, `muse`, `omp`, `opencode`, `pi`, `zcode`) + `gemini` exception.

use std::sync::OnceLock;

use js_blank::js_trim;
use ovis_claude_store::cli::is_claude_process;
use ovis_claude_store::types::ProcessCandidate;
use ovis_core_connections::engines::is_supported_engine;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_launch_process_utils::agent_process::agent_processes;
use ovis_pi_omp_stores::pi::is_pi_process;
use ovis_workspace_readers::shell_agent::{is_shell_agent_kind, is_shell_agent_process};
use pending_input::PendingIdentity;
use regex::Regex;

/// Returns `true` if `agent` is one of the 12 retained engines or the `gemini` exception.
#[must_use]
pub fn is_retained_agent(agent: &str) -> bool {
    is_supported_engine(agent)
}

/// Returns `true` when `entry` runs `agent`'s own program (`runsAgentProgram` in `pending.ts`).
///
/// Pruned/unsupported engine names always return `false`.
/// Handles:
/// - Native/interpreter matching via [`agent_processes`] (covers `codex`, `copilot`, `devin`,
///   `muse`, `grok`, `agy`, `kimi`, `omp`, `opencode`, `zcode`, `gemini`, etc.)
/// - Shell-launched agent kinds via [`is_shell_agent_kind`] / [`is_shell_agent_process`]
/// - Claude native builds titled `Claude` or by semver version on macOS via [`is_claude_process`]
/// - Pi npm CLI entry via [`is_pi_process`]
#[must_use]
pub fn runs_agent_program(entry: &PaneProcessInfoProcess, agent: Option<&str>) -> bool {
    let Some(agent) = agent else {
        return false;
    };
    if !is_retained_agent(agent) {
        return false;
    }
    if !agent_processes(std::slice::from_ref(entry), agent).is_empty() {
        return true;
    }
    let argv = entry.argv.as_deref().unwrap_or(&[]);
    if is_shell_agent_kind(agent) && is_shell_agent_process(agent, argv) {
        return true;
    }
    if agent == "claude" {
        let candidate = ProcessCandidate {
            name: if entry.name.is_empty() {
                None
            } else {
                Some(entry.name.clone())
            },
            argv0: entry.argv0.clone(),
            argv: entry.argv.clone(),
        };
        return is_claude_process(&candidate);
    }
    agent == "pi" && is_pi_process(argv)
}

/// Returns `true` when `entry` runs a program other than `agent` (`runsOtherProgram` in `pending.ts`).
///
/// Interpreters with no `argv`/`argv0` (`node`, `bun`, `python`, `python3`) are not treated as
/// positively "other" because the agent script may be hosted inside them.
#[must_use]
pub fn runs_other_program(entry: &PaneProcessInfoProcess, agent: Option<&str>) -> bool {
    if runs_agent_program(entry, agent) {
        return false;
    }
    let has_argv = entry.argv.as_deref().is_some_and(|a| !a.is_empty());
    let has_argv0 = entry.argv0.as_deref().is_some_and(|a| !a.is_empty());
    if has_argv || has_argv0 {
        return true;
    }
    let name = js_trim(&entry.name);
    !name.is_empty() && !matches!(name, "node" | "bun" | "python" | "python3")
}

/// Returns `true` when `identity` names an agent, has a foreground PID, and that PID was
/// positively recognized as running the agent's own program (`agentRuns` in `pending.ts`).
#[must_use]
pub fn agent_runs(identity: &PendingIdentity, recognized: bool) -> bool {
    identity.agent.is_some() && identity.process_pid.is_some() && recognized
}

/// Looks up the foreground process name for `pid` in `processes` (`processName` in `pending.ts`).
#[must_use]
pub fn process_name(processes: Option<&PaneProcessInfo>, pid: Option<i64>) -> Option<String> {
    let pid = pid.and_then(|p| u64::try_from(p).ok())?;
    processes?
        .foreground_processes
        .iter()
        .find(|entry| entry.pid == pid)
        .map(|entry| entry.name.clone())
}

fn csi_escape_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").ok())
        .as_ref()
}

/// Strips ANSI CSI escape sequences (`withoutEscapes` in `pending.ts`).
#[must_use]
pub fn without_escapes(screen: &str) -> String {
    match csi_escape_re() {
        Some(re) => re.replace_all(screen, "").into_owned(),
        None => screen.to_owned(),
    }
}
