//! Foreground agent process selection (1:1 port of `server/agent-process.ts`).
//!
//! Reuses [`ovis_herdr_client::PaneProcessInfo`], [`ovis_herdr_client::PaneProcessInfoProcess`],
//! and [`ovis_agent_rules::agent_identity::program_name`].

use std::sync::OnceLock;

use ovis_agent_rules::agent_identity::program_name;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use regex::Regex;

fn omp_npm_entry_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(
            r"(?i)(^|[\\/])node_modules[\\/]@oh-my-pi[\\/]pi-coding-agent[\\/]dist[\\/]cli\.js$",
        )
        .expect("static omp regex")
    })
}

fn pi_npm_entry_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(
            r"(?i)(^|[\\/])node_modules[\\/]@earendil-works[\\/]pi-coding-agent[\\/]dist[\\/]bundle[\\/]cli\.js$",
        )
        .expect("static pi regex")
    })
}

fn npm_entry_matches(agent: &str, script: &str) -> bool {
    match agent {
        "omp" => omp_npm_entry_re().is_match(script),
        "pi" => pi_npm_entry_re().is_match(script),
        _ => false,
    }
}

/// Selects processes matching `agent`: native binaries first, then interpreter-hosted scripts
/// (`node`/`bun`/`python`/`python3` running `<agent>`, or `node`/`bun` running `omp`/`pi` npm entries).
///
/// Matches `server/conversation.ts:agentProcesses`.
#[must_use]
pub fn agent_processes<'a>(
    processes: &'a [PaneProcessInfoProcess],
    agent: &str,
) -> Vec<&'a PaneProcessInfoProcess> {
    let mut native_indices = Vec::new();
    let mut result = Vec::new();

    for (idx, entry) in processes.iter().enumerate() {
        let first = entry
            .argv
            .as_deref()
            .and_then(|argv| argv.first())
            .map(String::as_str)
            .or(entry.argv0.as_deref())
            .unwrap_or(entry.name.as_str());
        if program_name(first) == agent {
            native_indices.push(idx);
            result.push(entry);
        }
    }

    for (idx, entry) in processes.iter().enumerate() {
        if native_indices.contains(&idx) {
            continue;
        }
        let argv = entry.argv.as_deref().unwrap_or(&[]);
        let arg0 = argv.first().map(String::as_str).unwrap_or("");
        let arg1 = argv.get(1).map(String::as_str).unwrap_or("");
        let runtime = program_name(arg0);
        let is_interp_match = matches!(runtime.as_str(), "node" | "bun" | "python" | "python3")
            && program_name(arg1) == agent;
        let is_npm_match =
            matches!(runtime.as_str(), "node" | "bun") && npm_entry_matches(agent, arg1);
        if is_interp_match || is_npm_match {
            result.push(entry);
        }
    }

    result
}

/// Returns the foreground process representing the agent:
/// 1. `bound` PID while still listed in `info.foreground_processes`,
/// 2. else `held` PID while still listed in `info.foreground_processes`,
/// 3. else the first process matched by [`agent_processes`] for `agent`,
/// 4. else `None`. Never falls back to the shell.
#[must_use]
pub fn agent_process_in_front<'a>(
    info: Option<&'a PaneProcessInfo>,
    agent: Option<&str>,
    bound: Option<u64>,
    held: Option<u64>,
) -> Option<&'a PaneProcessInfoProcess> {
    let foreground = info
        .map(|i| i.foreground_processes.as_slice())
        .unwrap_or(&[]);
    let find_pid = |pid: Option<u64>| {
        pid.and_then(|target| foreground.iter().find(|entry| entry.pid == target))
    };

    if let Some(entry) = find_pid(bound) {
        return Some(entry);
    }
    if let Some(entry) = find_pid(held) {
        return Some(entry);
    }
    let agent_name = agent.filter(|a| !a.is_empty())?;
    agent_processes(foreground, agent_name).into_iter().next()
}
