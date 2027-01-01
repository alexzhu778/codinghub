//! Command-send preparation, Pi command classification, hook matching, and process-ownership
//! checks (9-engine scoped).

use std::sync::OnceLock;

use js_blank::js_trim;
use ovis_approvals_hub::CommandEvent;
use ovis_dialogs_core::shared::cached_regex;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_launch_process_utils::agent_process::{agent_process_in_front, agent_processes};
use ovis_outcome::{
    command_invocations, CommandFormMatch, CommandOutcomeState, CommandSend, CommandSource,
    SlashCommand, WINDOW_MS,
};
use ovis_pi_codex_readers::pi_delivery::pi_record_text;
use ovis_pi_omp_stores::pi::is_pi_process;
use ovis_workspace_readers::shell_agent::plain_posix_shell;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Process identity recorded when binding a command send to a foreground agent process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundProcess {
    pub pid: u64,
    pub started: Option<u64>,
}

/// Visibility state tracking which session and process a chat command send belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneCommandVisibility {
    pub terminal_id: String,
    pub discovering: bool,
    pub identity: String,
    pub process: Option<BoundProcess>,
    pub unmatched: bool,
    pub label: Option<String>,
    pub stale: Option<String>,
    pub misses: u32,
    pub replaced: bool,
}

/// Session-change metadata for `/clear`, `/new`, `/reset`, and `/resume` builtin commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneSessionChange {
    pub terminal_id: String,
    pub identity: Option<String>,
}

/// Extended command send record tracked per pane (`PaneCommandSend` in `server/prompt.ts`).
#[derive(Debug, Clone)]
pub struct PaneCommandSend {
    pub send: CommandSend,
    pub store: Option<String>,
    pub visibility: Option<PaneCommandVisibility>,
    pub session_change: Option<PaneSessionChange>,
}

/// Computes the canonical outcome identity string `JSON.stringify([terminal_id, agent_session])`.
#[must_use]
pub fn outcome_identity(terminal_id: &str, agent_session: Option<&Value>) -> String {
    let session_val = agent_session.cloned().unwrap_or(Value::Null);
    serde_json::to_string(&(terminal_id, session_val)).unwrap_or_default()
}

/// Returns `true` when two process descriptors refer to the same OS process (`sameProcess`).
#[must_use]
pub fn same_process(a: &BoundProcess, b: &BoundProcess) -> bool {
    a.pid == b.pid
        && match (a.started, b.started) {
            (Some(sa), Some(sb)) => sa == sb,
            _ => true,
        }
}

fn command_trigger_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?:^|\s)[/$@]\S")
}

/// Returns `true` if `text` contains a slash/dollar/at command trigger (`prepareCommandSend` guard).
#[must_use]
pub fn has_command_trigger(text: &str) -> bool {
    command_trigger_re().is_some_and(|re| re.is_match(text))
}

fn slash_name_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^/(\S+)(?:\s|$)")
}

fn session_change_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^/(?:clear|new|reset|resume)(?:\s|$)")
}

/// Whether Pi runs `text` as a builtin command or `!shell` escape without recording a user
/// transcript entry (`piRunsCommand` in `server/prompt.ts`).
#[must_use]
pub fn pi_runs_command(text: &str, commands: &[SlashCommand]) -> bool {
    let typed = pi_record_text(text);
    if let Some(rest) = typed.strip_prefix('!') {
        let shell = rest.strip_prefix('!').unwrap_or(rest);
        return !js_trim(shell).is_empty();
    }
    let Some(name) = slash_name_re()
        .and_then(|re| re.captures(&typed))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
    else {
        return false;
    };
    commands.iter().any(|row| {
        if row.trigger.is_some() || row.source != CommandSource::Builtin || row.name != name {
            return false;
        }
        if typed == format!("/{name}") {
            return true;
        }
        typed.starts_with(&format!("/{name} "))
            && row
                .forms
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .any(|form| form.match_kind != CommandFormMatch::Bare)
    })
}

/// Whether `text` matches a non-builtin, non-skill template listed in Pi's cached commands
/// (`piListsTemplate` in `server/prompt.ts`).
#[must_use]
pub fn pi_lists_template(text: &str, cached_pi_commands: Option<&[SlashCommand]>) -> bool {
    let Some(commands) = cached_pi_commands else {
        return false;
    };
    let typed = pi_record_text(text);
    let Some(name) = slash_name_re()
        .and_then(|re| re.captures(&typed))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
    else {
        return false;
    };
    commands.iter().any(|row| {
        row.trigger.is_none()
            && row.source != CommandSource::Builtin
            && row.source != CommandSource::Skill
            && row.name == name
    })
}

/// Constructs a [`PaneCommandSend`] from `text` and the pane's command catalog
/// (`commandSendFrom` in `server/prompt.ts`).
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn command_send_from(
    terminal_id: &str,
    pane_agent: Option<&str>,
    has_agent_session: bool,
    identity: String,
    agent: &str,
    commands: &[SlashCommand],
    text: &str,
    screen: &str,
    id: String,
    now_ms: u64,
) -> Option<PaneCommandSend> {
    let invocations = command_invocations(agent, text, commands);
    if invocations.is_empty() {
        return None;
    }
    let first_name = invocations[0].name.as_str();
    let is_session_change = session_change_re().is_some_and(|re| re.is_match(js_trim(text)))
        && commands
            .iter()
            .any(|row| row.source == CommandSource::Builtin && row.name == first_name);
    let form = invocations[0].form.clone();
    let send = CommandSend {
        id,
        text: text.to_owned(),
        at: now_ms.min(i64::MAX as u64) as i64,
        agent: agent.to_owned(),
        identity: identity.clone(),
        screen: screen.to_owned(),
        top: None,
        form,
        invocations,
        result_echoes: None,
        result_echo_limit: None,
        outcome: None,
        note: None,
        unattached: None,
        counted_cut: None,
        dialog_id: None,
        dialog_observed: None,
        closed_at: None,
        transcript_closed_at: None,
        transcript_store: None,
        transcript_echo: None,
        transcript_evidence: None,
        transcript_ambiguous: None,
        waiting_since: None,
        settled: None,
    };
    Some(PaneCommandSend {
        send,
        store: None,
        visibility: Some(PaneCommandVisibility {
            terminal_id: terminal_id.to_owned(),
            discovering: !has_agent_session,
            identity,
            process: None,
            unmatched: false,
            label: pane_agent.map(ToOwned::to_owned),
            stale: None,
            misses: 0,
            replaced: false,
        }),
        session_change: is_session_change.then(|| PaneSessionChange {
            terminal_id: terminal_id.to_owned(),
            identity: None,
        }),
    })
}

/// Checks whether a hook-reported command event at `at` corresponds to `sent` (`hookRan` in `prompt.ts`).
#[must_use]
pub fn hook_ran(sent: &PaneCommandSend, agent: &str, event: &CommandEvent, at: u64) -> bool {
    let at_i64 = at.min(i64::MAX as u64) as i64;
    if sent.send.agent != agent
        || at_i64 <= sent.send.at
        || at_i64 >= sent.send.at.saturating_add(WINDOW_MS)
        || sent
            .send
            .outcome
            .as_ref()
            .is_some_and(|o| o.state == CommandOutcomeState::ResultObserved)
        || sent.visibility.as_ref().is_some_and(|v| v.replaced)
    {
        return false;
    }
    let Some(invocation) = sent.send.invocations.first() else {
        return false;
    };
    if event.builtin && event.name == "clear" {
        return sent.session_change.is_some() && invocation.name != "resume";
    }
    sent.session_change.is_none()
        && invocation.name == event.name
        && match event.args.as_deref() {
            None => true,
            Some(args) => js_trim(&invocation.argument) == js_trim(args),
        }
}

/// Returns `true` when `info` shows an OMP process in the pane's foreground (`ompOwnsInput`).
///
/// On Windows, foreground process groups are unavailable, so OMP panes remain readable (`true`).
#[must_use]
pub fn omp_owns_input_from_info(info: Option<&PaneProcessInfo>, is_windows: bool) -> bool {
    if is_windows {
        return true;
    }
    let Some(info) = info else {
        return false;
    };
    !agent_processes(&info.foreground_processes, "omp").is_empty()
}

/// Returns `true` when `info` shows a Pi process in the pane's foreground (`piOwnsInput`, pruned of `omo`).
#[must_use]
pub fn pi_owns_input_from_info(info: Option<&PaneProcessInfo>, is_windows: bool) -> bool {
    if is_windows {
        return true;
    }
    let Some(info) = info else {
        return false;
    };
    info.foreground_processes.iter().any(|entry| {
        let argv = entry.argv.as_deref().unwrap_or(&[]);
        is_pi_process(argv) || !agent_processes(std::slice::from_ref(entry), "pi").is_empty()
    })
}

/// Returns `true` when `info` shows an idle POSIX shell holding the pane's foreground input
/// (`idleShellHoldsInput` in `prompt.ts`, used for `agy` guard).
#[must_use]
pub fn idle_shell_holds_input_from_info(info: Option<&PaneProcessInfo>) -> bool {
    let Some(info) = info else {
        return false;
    };
    let Some(shell_pid) = info.shell_pid else {
        return false;
    };
    if info.foreground_process_group_id != Some(shell_pid) {
        return false;
    }
    if info.foreground_processes.len() != 1 {
        return false;
    }
    let only = &info.foreground_processes[0];
    only.pid == shell_pid && plain_posix_shell(only.argv.as_deref().unwrap_or(&[]))
}

/// Resolves the foreground agent process for outcome binding (`outcomeProcess` in `prompt.ts`,
/// pruned of OmO `held`).
#[must_use]
pub fn outcome_process<'a>(
    info: Option<&'a PaneProcessInfo>,
    agent: &str,
    bound: Option<u64>,
) -> Option<&'a PaneProcessInfoProcess> {
    let running = agent_process_in_front(info, Some(agent), bound, None)?;
    if let Some(bound_pid) = bound {
        if running.pid != bound_pid
            || agent_processes(std::slice::from_ref(running), agent).is_empty()
        {
            return None;
        }
    }
    Some(running)
}
