//! Birth-guard and foreground-identity resolution state machine
//! (`currentIdentity`, `stillInFront`, `sameStart`, `noMaskedPrompt`, `learn`, `targetChanged`,
//! `launchGone`, `piSession`, `pinPiSession` from `server/core/pending.ts`).

use ovis_core_composer_input::{
    PaneReadFormat, PaneReadSource, PromptSet, pending_identity, secret_prompt,
};
use ovis_dialogs_registry_records::registry::agent_picker_waits;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_launch_process_utils::agent_process::agent_process_in_front;
use ovis_pane_state::types::AgentStatus as PaneAgentStatus;
use ovis_prompt_detect::parse_prompt_full;
use pending_input::{Fault, PendingIdentity, PiSession, same_pending_identity, same_process_birth};

use crate::agent_only::{agent_runs, process_name, runs_agent_program, runs_other_program};
use crate::codex_screen::{HerdrBlockState, codex_screen_refusal};
use crate::error::{
    PendingQueueError, agent_not_ready_fault, agent_picker_refusal, pi_session_unknown_fault,
    target_changed_fault,
};
use crate::host::{CurrentIdentityResult, PendingQueueHost, PiTranscriptLookup};

fn to_u64_pid(pid: Option<i64>) -> Option<u64> {
    pid.and_then(|p| u64::try_from(p).ok())
}

fn to_i64_pid(pid: Option<u64>) -> Option<i64> {
    pid.and_then(|p| i64::try_from(p).ok())
}

fn pick_foreground_pid(
    info: Option<&PaneProcessInfo>,
    agent: Option<&str>,
    bound: Option<i64>,
) -> Option<i64> {
    let bound_u64 = to_u64_pid(bound);
    let foreground = info
        .map(|i| i.foreground_processes.as_slice())
        .unwrap_or(&[]);
    let shell_pid = info.and_then(|i| i.shell_pid);

    let pid = agent_process_in_front(info, agent, bound_u64, None)
        .map(|e| e.pid)
        .or_else(|| {
            foreground
                .iter()
                .find(|entry| Some(entry.pid) != shell_pid && runs_agent_program(entry, agent))
                .map(|entry| entry.pid)
        })
        .or_else(|| foreground.first().map(|entry| entry.pid));
    to_i64_pid(pid)
}

fn pid_in_front(info: Option<&PaneProcessInfo>, pid: Option<i64>) -> bool {
    let foreground = info
        .map(|i| i.foreground_processes.as_slice())
        .unwrap_or(&[]);
    match to_u64_pid(pid) {
        None => foreground.is_empty(),
        Some(target) => foreground.iter().any(|entry| entry.pid == target),
    }
}

/// Resolves the pane's current foreground process, birth timestamp, and agent identity
/// (`currentIdentity` in `server/core/pending.ts`).
///
/// Retries up to 3 times if the foreground process changes between reading its birth timestamp
/// and re-checking `pane_process_info`, so a replacement process is never paired with an old
/// process's birth timestamp.
///
/// # Errors
/// Returns `pane_not_found` if `pane_id` is absent from `client_snapshot`, or propagates
/// Herdr RPC errors.
pub fn current_identity<H: PendingQueueHost>(
    host: &mut H,
    pane_id: &str,
    bound: Option<i64>,
    kind: Option<&str>,
) -> Result<CurrentIdentityResult, PendingQueueError> {
    let pane = host
        .client_snapshot()?
        .into_iter()
        .find(|candidate| candidate.pane_id == pane_id)
        .ok_or_else(|| {
            PendingQueueError::herdr("pane_not_found", format!("pane {pane_id} not found"))
        })?;

    if let Some(child) = host.acp_for_pane(pane_id) {
        let mut acp_pane = pane;
        acp_pane.agent = Some(child.harness.clone());
        acp_pane.agent_status = match child.status.as_str() {
            "working" => PaneAgentStatus::Working,
            "idle" => PaneAgentStatus::Idle,
            "done" => PaneAgentStatus::Done,
            "blocked" => PaneAgentStatus::Blocked,
            _ => PaneAgentStatus::Unknown,
        };
        let identity = PendingIdentity::new(
            Some(child.harness),
            pane_id.to_owned(),
            Some(format!("acp:{}:{}", child.id, child.session)),
        );
        return Ok(CurrentIdentityResult {
            pane: acp_pane,
            identity,
            shell_pid: None,
            processes: None,
            recognized: true,
        });
    }

    let base = pending_identity(&pane);
    let effective_agent = base.agent.as_deref().or(kind);
    let mut info = host.pane_process_info(pane_id)?;

    for attempt in 1..=3 {
        let pid = pick_foreground_pid(info.as_ref(), effective_agent, bound);
        let process_birth = pid.and_then(|p| host.process_started_at(p));
        let claude_session = if base.agent.as_deref() == Some("claude") {
            let fg = info
                .as_ref()
                .map(|i| i.foreground_processes.as_slice())
                .unwrap_or(&[]);
            host.claude_foreground_session(fg)
        } else {
            None
        };
        let after = host.pane_process_info(pane_id)?;
        let settled = pid_in_front(after.as_ref(), pid);
        if settled || attempt == 3 {
            let process_pid = if settled {
                pid
            } else {
                pick_foreground_pid(after.as_ref(), effective_agent, bound)
            };
            let process_pid_u64 = to_u64_pid(process_pid);
            let entry = after.as_ref().and_then(|i| {
                process_pid_u64
                    .and_then(|target| i.foreground_processes.iter().find(|c| c.pid == target))
            });
            let after_shell_pid = after.as_ref().and_then(|i| i.shell_pid);
            // Only positive evidence of the agent's own program counts.
            // On Windows, the pane's shell itself is no proof of what takes input.
            let recognized = entry.is_some_and(|e| {
                runs_agent_program(e, base.agent.as_deref())
                    && (host.platform() != "win32" || Some(e.pid) != after_shell_pid)
            });
            let mut identity = base;
            identity.process_pid = process_pid;
            identity.process_birth = if settled { process_birth } else { None };
            identity.omo_session = None;
            identity.claude_session = if settled { claude_session } else { None };
            return Ok(CurrentIdentityResult {
                pane,
                shell_pid: to_i64_pid(after_shell_pid),
                processes: after,
                recognized,
                identity,
            });
        }
        info = after;
    }

    Err(PendingQueueError::Other(
        "current_identity exhausted attempts".to_owned(),
    ))
}

/// Verifies that the bound process at `pinned.process_pid` still has a matching OS start
/// timestamp (`sameStart` in `server/core/pending.ts`).
///
/// Fails closed (`pending_target_changed`) if the birth timestamp changed or can no longer be read.
///
/// # Errors
/// Returns `pending_target_changed` when the process birth no longer matches.
pub fn same_start<H: PendingQueueHost>(
    host: &mut H,
    pinned: Option<&PendingIdentity>,
) -> Result<(), PendingQueueError> {
    let Some(pinned) = pinned else {
        return Ok(());
    };
    let (Some(pid), Some(_)) = (pinned.process_pid, pinned.process_birth) else {
        return Ok(());
    };
    let birth = host.process_started_at(pid);
    let mut after = pinned.clone();
    after.process_birth = birth;
    if !same_pending_identity(pinned, &after, Some(host.platform())) {
        return Err(PendingQueueError::from_fault(target_changed_fault()));
    }
    Ok(())
}

/// Verifies that the process a check passed for is still in front, right before a write
/// (`stillInFront` in `server/core/pending.ts`).
///
/// For `agent_only`, also verifies via [`current_identity`] that the PID still positively runs
/// the agent's own program. For Claude with a pinned `claude_session`, re-verifies the session
/// record (with one retry for transient rewrite) and re-checks foreground membership.
///
/// # Errors
/// Returns `agent_not_ready` (when `agent_only` fails) or `pending_target_changed`.
pub fn still_in_front<H: PendingQueueHost>(
    host: &mut H,
    pane_id: &str,
    current: Option<i64>,
    pinned: Option<&PendingIdentity>,
    agent_only: bool,
) -> Result<(), PendingQueueError> {
    let pid = pinned.and_then(|p| p.process_pid).or(current);
    let claude_session = pinned
        .filter(|p| p.agent.as_deref() == Some("claude"))
        .and_then(|p| p.claude_session.as_deref());

    if pid.is_none() && claude_session.is_none() && !agent_only {
        return Ok(());
    }

    let read_in_front = |host: &mut H| -> Result<Vec<PaneProcessInfoProcess>, PendingQueueError> {
        if agent_only {
            let now = current_identity(host, pane_id, pid, None)?;
            if pid.is_none()
                || now.identity.process_pid != pid
                || !agent_runs(&now.identity, now.recognized)
            {
                return Err(PendingQueueError::from_fault(agent_not_ready_fault()));
            }
            return Ok(now
                .processes
                .map(|p| p.foreground_processes)
                .unwrap_or_default());
        }
        let foreground = host
            .pane_process_info(pane_id)?
            .map(|p| p.foreground_processes)
            .unwrap_or_default();
        if let Some(target_pid) = to_u64_pid(pid)
            && !foreground.iter().any(|entry| entry.pid == target_pid)
        {
            return Err(PendingQueueError::from_fault(target_changed_fault()));
        }
        Ok(foreground)
    };

    let foreground = read_in_front(host)?;
    if let Some(expected_session) = claude_session {
        let seen = host
            .claude_foreground_session(&foreground)
            .or_else(|| host.claude_foreground_session(&foreground));
        if seen.as_deref() != Some(expected_session) {
            return Err(PendingQueueError::from_fault(target_changed_fault()));
        }
        let _ = read_in_front(host)?;
    }
    same_start(host, pinned)
}

/// Looks up Pi's extension-confirmed session identity for `pane_id` (`piSession` in `pending.ts`).
pub fn pi_session<H: PendingQueueHost>(host: &mut H, pane_id: &str) -> Option<PiSession> {
    match host.pi_transcript_path(pane_id, true)? {
        PiTranscriptLookup::Unwritten { path } => Some(PiSession {
            path,
            file_identity: None,
        }),
        PiTranscriptLookup::Existing {
            path,
            file_identity,
        } => Some(PiSession {
            path,
            file_identity,
        }),
    }
}

/// Pins `identity.pi_session` when `agent == "pi"` and neither `session` nor `pi_session` is set
/// (`pinPiSession` in `pending.ts`).
///
/// Returns `Some(pi_session_unknown_fault())` if Pi's session could not be confirmed.
pub fn pin_pi_session<H: PendingQueueHost>(
    host: &mut H,
    pane_id: &str,
    identity: &mut PendingIdentity,
) -> Option<Fault> {
    if identity.agent.as_deref() != Some("pi")
        || identity.session.is_some()
        || identity.pi_session.is_some()
    {
        return None;
    }
    match pi_session(host, pane_id) {
        Some(pi) => {
            identity.pi_session = Some(pi);
            None
        }
        None => Some(pi_session_unknown_fault()),
    }
}

/// Final screen + birth-guard check right before any paste or Enter (`noMaskedPrompt` in `pending.ts`).
///
/// Checks in order:
/// 1. Pi extension session stability + `still_in_front` (when `pinned.pi_session` is set).
/// 2. Live detection screen for masked/secret prompts (`secret_prompt`).
/// 3. Codex own screens (`codex_screen_refusal` with `HerdrBlockState::Unknown`).
/// 4. Unannounced agent pickers (`agent_picker_waits`, e.g., Devin/Copilot folder trust).
/// 5. Bound process start timestamp (`same_start`).
///
/// # Errors
/// Returns `pending_target_changed`, `agent_blocked`, or `CodexOwnScreenRefusal`.
pub fn no_masked_prompt<H: PendingQueueHost>(
    host: &mut H,
    pane_id: &str,
    cols: Option<usize>,
    pinned: Option<&PendingIdentity>,
) -> Result<(), PendingQueueError> {
    if let Some(p) = pinned
        && let Some(ref pi) = p.pi_session
    {
        let now = pi_session(host, pane_id);
        let path_matches = now.as_ref().is_some_and(|n| n.path == pi.path);
        let id_matches = pi.file_identity.is_none()
            || now.as_ref().and_then(|n| n.file_identity.as_deref()) == pi.file_identity.as_deref();
        if !path_matches || !id_matches {
            return Err(PendingQueueError::from_fault(target_changed_fault()));
        }
        still_in_front(host, pane_id, p.process_pid, Some(p), false)?;
    }

    let screen = host.pane_read(
        pane_id,
        PaneReadSource::Detection,
        PaneReadFormat::Text,
        None,
    )?;
    if secret_prompt(&screen, cols, PromptSet::V3).is_some() {
        return Err(PendingQueueError::herdr(
            "agent_blocked",
            "The terminal is waiting for masked input; answer it with the secret-input form first",
        ));
    }
    if pinned.and_then(|p| p.agent.as_deref()) == Some("codex") {
        let parsed = parse_prompt_full("codex", &screen, None, true);
        let card_title = parsed.as_ref().map(|p| p.prompt.title.as_str());
        if let Some(err) = codex_screen_refusal(
            &screen,
            card_title,
            parsed.is_some(),
            HerdrBlockState::Unknown,
        ) {
            return Err(err);
        }
    }
    if let Some(agent) = pinned.and_then(|p| p.agent.as_deref())
        && agent_picker_waits(agent, &screen)
    {
        return Err(agent_picker_refusal());
    }
    same_start(host, pinned)
}

/// Fills in previously unknown identity fields for a launch-bound first message (`learn` in `pending.ts`).
///
/// Returns the learned foreground process name if `item_identity.process_pid` matched `identity.process_pid`.
pub fn learn_identity(
    item_identity: &mut PendingIdentity,
    observed: &PendingIdentity,
    shell_pid: Option<i64>,
    processes: Option<&PaneProcessInfo>,
    platform: Option<&str>,
) -> Option<String> {
    if observed.terminal_id != item_identity.terminal_id
        || observed.agent != item_identity.agent
        || !same_pending_identity(item_identity, observed, platform)
    {
        return None;
    }
    if item_identity.session.is_none() {
        item_identity.session = observed.session.clone();
    }
    let mut learned_name = None;
    if observed.process_pid != shell_pid {
        let shell_u64 = to_u64_pid(shell_pid);
        let foreground: Vec<&PaneProcessInfoProcess> = processes
            .map(|p| p.foreground_processes.as_slice())
            .unwrap_or(&[])
            .iter()
            .filter(|entry| Some(entry.pid) != shell_u64)
            .collect();
        let entry = to_u64_pid(observed.process_pid)
            .and_then(|pid| foreground.iter().copied().find(|c| c.pid == pid));
        let can_learn_pid = observed.process_pid.is_none()
            || entry.is_some_and(|e| {
                foreground.len() == 1 || !runs_other_program(e, item_identity.agent.as_deref())
            });
        if can_learn_pid {
            if item_identity.process_pid.is_none() {
                item_identity.process_pid = observed.process_pid;
            }
            if item_identity.process_birth.is_none() {
                item_identity.process_birth = observed.process_birth;
            }
        }
        if observed.process_pid == item_identity.process_pid {
            learned_name = process_name(processes, observed.process_pid);
        }
    }
    if item_identity.claude_session.is_none() {
        item_identity.claude_session = observed.claude_session.clone();
    }
    learned_name
}

/// Returns `true` when `observed` belongs to a different terminal or incompatible agent identity
/// (`targetChanged` in `server/core/pending.ts`).
#[must_use]
pub fn target_changed(
    item_identity: &PendingIdentity,
    observed: &PendingIdentity,
    platform: Option<&str>,
) -> bool {
    observed.terminal_id != item_identity.terminal_id
        || (observed.agent.is_some() && !same_pending_identity(item_identity, observed, platform))
}

/// Returns `true` when the agent process launched for a first message has ended (`launchGone` in `pending.ts`).
#[must_use]
pub fn launch_gone(
    item_identity: &PendingIdentity,
    observed: &PendingIdentity,
    shell_pid: Option<i64>,
    processes: Option<&PaneProcessInfo>,
    launched_name: Option<&str>,
    platform: Option<&str>,
) -> bool {
    let Some(launched) = item_identity.process_pid else {
        return false;
    };
    if observed.terminal_id != item_identity.terminal_id {
        return false;
    }
    let front = process_name(processes, observed.process_pid);
    let shell_back = shell_pid.is_some()
        && observed.process_pid == shell_pid
        && observed.agent == item_identity.agent
        && front.is_some()
        && launched_name.is_some()
        && front.as_deref() != launched_name;
    if observed.agent.is_some() && !shell_back {
        return false;
    }
    if observed.process_pid != Some(launched) {
        return true;
    }
    match (item_identity.process_birth, observed.process_birth) {
        (Some(before), Some(after)) => !same_process_birth(before, after, platform),
        _ => false,
    }
}
