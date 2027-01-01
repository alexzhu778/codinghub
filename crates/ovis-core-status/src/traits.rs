//! Injectable host traits for `ovis-core-status`.
//!
//! Every transport, clock, process, filesystem, push/webhook, browser-token, and
//! Copilot-activity dependency is abstracted behind traits so `StatusHub` runs
//! deterministically with zero network I/O and zero subprocess spawning.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use indexmap::IndexSet;
use serde_json::Value;

use crate::error::{Result, StatusError};
use crate::types::{
    AgentStatus, AgentsMode, CardRead, HerdrPane, MovedRenumber, OrderSequenceState,
    PaneProcessInfo, PendingFault, PlainFileStat, PushEvent, StatusServerMessage,
};

/// Injectable provider decoupling `CopilotActivity` (Task 019) from `ovis-core-status`.
pub trait CopilotActivityProvider {
    /// Drops any cached Copilot processing state for `pane_id`.
    fn forget(&mut self, pane_id: &str);

    /// Returns the cached `copilot_processing` flag for `pane_id`, if any.
    fn processing_of(&self, pane_id: &str) -> Option<bool>;

    /// Runs one periodic activity tick over the current roster.
    ///
    /// Returns `true` if any pane's cached processing state changed (triggering a local
    /// machine roster refresh without emitting a `session-changed` broadcast).
    fn tick(&mut self, panes: &[HerdrPane], herdr_lifetime: Option<&str>, watched: bool) -> bool;

    /// Stops any internal activity state when the hub shuts down.
    fn stop(&mut self);
}

/// No-op [`CopilotActivityProvider`] used when Copilot activity polling is not wired.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopCopilotActivity;

impl CopilotActivityProvider for NoopCopilotActivity {
    fn forget(&mut self, _pane_id: &str) {}

    fn processing_of(&self, _pane_id: &str) -> Option<bool> {
        None
    }

    fn tick(
        &mut self,
        _panes: &[HerdrPane],
        _herdr_lifetime: Option<&str>,
        _watched: bool,
    ) -> bool {
        false
    }

    fn stop(&mut self) {}
}

/// Concrete [`CopilotActivityProvider`] wiring `ovis-core-status` to Task 019's
/// [`ovis_copilot_ops_and_skills::CopilotActivity`].
pub struct CopilotActivityBridge<F>
where
    F: FnMut(&str) -> Option<bool>,
{
    inner: ovis_copilot_ops_and_skills::CopilotActivity,
    read: F,
}

impl<F> CopilotActivityBridge<F>
where
    F: FnMut(&str) -> Option<bool>,
{
    /// Creates a new bridge wrapping a [`ovis_copilot_ops_and_skills::CopilotActivity`] sampler.
    #[must_use]
    pub fn new(inner: ovis_copilot_ops_and_skills::CopilotActivity, read: F) -> Self {
        Self { inner, read }
    }

    /// Returns a reference to the underlying [`ovis_copilot_ops_and_skills::CopilotActivity`].
    #[must_use]
    pub fn inner(&self) -> &ovis_copilot_ops_and_skills::CopilotActivity {
        &self.inner
    }
}

struct SliceRoster<'a> {
    panes: &'a [HerdrPane],
    herdr_lifetime: Option<&'a str>,
}

impl ovis_copilot_ops_and_skills::CopilotRoster for SliceRoster<'_> {
    fn all(&self) -> Vec<ovis_copilot_ops_and_skills::RosterPane> {
        self.panes
            .iter()
            .map(|p| ovis_copilot_ops_and_skills::RosterPane {
                pane_id: p.pane_id.clone(),
                terminal_id: p.pane_id.clone(),
                agent: p.agent.clone(),
            })
            .collect()
    }

    fn pane(&self, id: &str) -> Option<ovis_copilot_ops_and_skills::RosterPane> {
        self.panes
            .iter()
            .find(|p| p.pane_id == id)
            .map(|p| ovis_copilot_ops_and_skills::RosterPane {
                pane_id: p.pane_id.clone(),
                terminal_id: p.pane_id.clone(),
                agent: p.agent.clone(),
            })
    }

    fn lifetime(&self, _id: &str) -> Option<u64> {
        Some(1)
    }

    fn herdr_lifetime(&self) -> Option<String> {
        self.herdr_lifetime.map(ToString::to_string)
    }
}

impl<F> CopilotActivityProvider for CopilotActivityBridge<F>
where
    F: FnMut(&str) -> Option<bool>,
{
    fn forget(&mut self, pane_id: &str) {
        self.inner.forget(pane_id);
    }

    fn processing_of(&self, pane_id: &str) -> Option<bool> {
        self.inner.processing_of(pane_id)
    }

    fn tick(&mut self, panes: &[HerdrPane], herdr_lifetime: Option<&str>, watched: bool) -> bool {
        let roster = SliceRoster {
            panes,
            herdr_lifetime,
        };
        let mut changed = false;
        let read_fn = &mut self.read;
        self.inner.tick(&roster, |pid| (read_fn)(pid), || changed = true, watched);
        changed
    }

    fn stop(&mut self) {
        self.inner.stop();
    }
}

/// Injectable environment and side-effect host for [`crate::StatusHub`].
///
/// All optional hooks have sensible no-op defaults so callers and tests only override
/// the subsystems they exercise.
pub trait StatusHubHost {
    /// Current wall-clock timestamp in epoch milliseconds.
    fn now_ms(&self) -> i64;

    /// Current runtime agent reporting mode (`Detected` on herdr, `Reported` on herdr-core).
    fn agents_mode(&self) -> AgentsMode {
        AgentsMode::Detected
    }

    /// Current herdr daemon identity, if alive.
    fn herdr_identity(&self) -> Option<String> {
        None
    }

    /// Emits a server message to connected clients / machine bridge.
    fn broadcast(&mut self, _msg: StatusServerMessage) {}

    /// Emits a push/webhook alert event.
    fn push_event(&mut self, _event: PushEvent) {}

    /// Notifies desktop activity tracker that pane/session status changed.
    fn desktop_activity_changed(&mut self) {}

    /// Reports local agent changes to the machine bridge.
    fn local_agents(&mut self, _panes: &[(String, Option<String>)]) {}

    /// Reports reconciled pane roster to the machine bridge.
    fn reconciled_agents(&mut self, _panes: &[HerdrPane]) {}

    /// Triggers a quiet local roster refresh on the machine manager (e.g., Copilot badge update).
    fn refresh_local_machines(&mut self) {}

    /// Returns whether any remote machine watches the local roster.
    fn machines_roster_watched(&self) -> bool {
        false
    }

    /// Returns the pending queue's last known status for `pane_id`.
    fn pending_current(&self, _pane_id: &str) -> Option<AgentStatus> {
        None
    }

    /// Updates the pending queue's status for `pane_id`.
    fn pending_status(&mut self, _pane_id: &str, _status: AgentStatus) {}

    /// Updates the pending queue's baseline status for `pane_id` at `asked_at`.
    fn pending_baseline(&mut self, _pane_id: &str, _status: AgentStatus, _asked_at: i64) {}

    /// Forgets all pending queue state for `pane_id`.
    fn pending_forget(&mut self, _pane_id: &str) {}

    /// Triggers draining queued messages for `pane_id`.
    fn drain_pending(&mut self, _pane_id: &str) {}

    /// Holds pending messages for `pane_id` with the given fault.
    fn hold_pending_pane(&mut self, _pane_id: &str, _fault: PendingFault) {}

    /// Revokes the built-in browser token for `pane_id`.
    fn forget_browser_token(&mut self, _pane_id: &str, _keep_if_restarting: bool) {}

    /// Transfers a built-in browser token from `from` to `to`.
    fn move_browser_token(&mut self, _from: &str, _to: &str) {}

    /// Reconciles built-in browser tokens against a baseline roster.
    fn keep_browser_tokens(
        &mut self,
        _keep_ids: &IndexSet<String>,
        _asked_at: i64,
        _present_ids: &IndexSet<String>,
        _with_agent_ids: &IndexSet<String>,
    ) {
    }

    /// Whether Claude's transcript indicates `pane_id` is resting under a background subagent.
    fn claude_rests_on(&self, _pane_id: &str) -> bool {
        false
    }

    /// Fresh disk check for whether Claude's transcript indicates `pane_id` is resting.
    fn claude_rests_on_now(&self, pane_id: &str) -> bool {
        self.claude_rests_on(pane_id)
    }

    /// Whether a Claude busy signal holds the queue for `pane_id`.
    fn claude_holds_queue(&self, _pane_id: &str) -> bool {
        false
    }

    /// Whether a Claude self-resumed `/loop` or task notice holds the queue.
    fn claude_loop_holds(&self, _pane_id: &str) -> bool {
        false
    }

    /// Fresh disk check for whether a Claude self-resumed turn holds the queue.
    fn claude_loop_holds_now(&self, pane_id: &str) -> bool {
        self.claude_loop_holds(pane_id)
    }

    /// Whether a Claude loop hold was already told to the hub.
    fn claude_loop_told(&self, _pane_id: &str) -> bool {
        false
    }

    /// Notifies Claude subagent tracker that `pane_id` is busy from `source` (`"herdr"` or `"chat"`).
    fn claude_busy(&mut self, _pane_id: &str, _source: &str, _sent_at: Option<i64>) {}

    /// Notifies Claude subagent tracker that `pane_id` is quiet.
    fn claude_quiet(&mut self, _pane_id: &str, _from_event: bool) {}

    /// Polls Claude subagent tracker for `pane_id`.
    fn claude_poll(&mut self, _pane_id: &str) {}

    /// Returns Claude background subagent count for `pane_id`.
    fn claude_count_of(&self, _pane_id: &str) -> usize {
        0
    }

    /// Returns the live Claude session transcript path for `pane_id`, if any.
    fn claude_session_live_path(&self, _pane_id: &str) -> Option<String> {
        None
    }

    /// Returns whether Claude subagent tracker has a live session for `pane_id`.
    fn claude_session_live(&self, pane_id: &str) -> bool {
        self.claude_session_live_path(pane_id).is_some()
    }

    /// Returns whether OpenCode subagent tracker has a live session for `pane_id`.
    fn opencode_session_live(&self, _pane_id: &str) -> bool {
        false
    }

    /// Returns OpenCode background subagent count for `pane_id`.
    fn opencode_count_of(&self, _pane_id: &str) -> usize {
        0
    }

    /// Polls OpenCode subagent tracker for `pane_id`.
    fn opencode_poll(&mut self, _pane_id: &str) {}

    /// Returns pane IDs currently verified as native OpenCode panes.
    fn opencode_verified_panes(&self) -> Vec<String> {
        Vec::new()
    }

    /// Returns the current OpenCode verification checkpoint.
    fn opencode_verification_checkpoint(&self) -> u64 {
        0
    }

    /// Releases native OpenCode ownership for `pane_id`.
    fn opencode_release_pane(&mut self, _pane_id: &str, _checkpoint: Option<u64>) {}

    /// Forgets OpenCode prompt state for `pane_id`.
    fn opencode_forget_prompt_state(&mut self, _pane_id: &str) {}

    /// Reads foreground process information for `pane_id` (used for OpenCode shell-alone proof).
    fn pane_process_info(&mut self, _pane_id: &str) -> Option<PaneProcessInfo> {
        None
    }

    /// Returns whether `agent` is a stopped (Ctrl+Z) job of `shell_pid`.
    fn stopped_agent_job(&mut self, _shell_pid: u32, _agent: &str, _pane_id: &str) -> bool {
        false
    }

    /// Returns background task count for a task-tracking agent (`agy`, `grok`, `pi`, `kimi`, `muse`).
    fn task_agent_count_of(&self, _pane_id: &str, _agent: &str) -> usize {
        0
    }

    /// Polls task-agent tracker for `pane_id`.
    fn task_agent_poll(&mut self, _pane_id: &str) {}

    /// Forgets task-agent state for `pane_id`.
    fn task_agent_forget(&mut self, _pane_id: &str) {}

    /// Returns cached plan summary JSON for `pane_id`, if any.
    fn plan_summary_of(&self, _pane_id: &str) -> Option<Value> {
        None
    }

    /// Returns cached plan context JSON for `pane_id`, if any.
    fn plan_context_of(&self, _pane_id: &str) -> Option<Value> {
        None
    }

    /// Returns hook-reported pane context JSON for `pane_id` and `kind`, if any.
    fn hook_context_of(&self, _pane_id: &str, _kind: Option<&str>) -> Option<Value> {
        None
    }

    /// Observes the agent currently in front of `pane_id` for launch hook ownership.
    fn observe_hook_agent(&mut self, _pane_id: &str, _kind: Option<&str>) {}

    /// Notifies listeners that `pane_id` ended, closed, or moved away.
    fn pane_vacated(&mut self, _pane_id: &str) {}

    /// Notifies seen-state tracker that `from` moved to `to` with `renumber`.
    fn seen_moved(&mut self, _from: &str, _to: &str, _renumber: MovedRenumber) {}

    /// Notifies external listeners that `from` moved to `to`.
    fn pane_moved(&mut self, _from: &str, _to: &str) {}

    /// Marks any pending prompt wait for `pane_id` as ended when the agent returns to `working`.
    fn prompt_wait_ended(&mut self, _pane_id: &str) {}

    /// Forgets prompt asking identity when `pane_id` is gone.
    fn forget_prompt_asking(&mut self, _pane_id: &str) {}

    /// Forgets cached pane transcript state when `pane_id` is gone.
    fn forget_pane_transcript_state(&mut self, _pane_id: &str) {}

    /// Settles freshly launched agent status (`launchedAgents.settle`).
    fn launched_settle(&mut self, _pane_id: &str, status: AgentStatus) -> AgentStatus {
        status
    }

    /// Returns the active Codex app-server thread ID for `pane_id`, if served.
    fn codex_served_thread(&self, _pane_id: &str) -> Option<String> {
        None
    }

    /// Notifies usage-login service that `pane_id` ended; returns invalidated provider if signed in.
    fn usage_login_ended(&mut self, _pane_id: &str) -> Option<String> {
        None
    }

    /// Invalidates usage cache for `provider`.
    fn usage_invalidate(&mut self, _provider: &str) {}

    /// Records a telemetry pane status observation.
    fn telemetry_pane_status(&mut self, _pane_id: &str, _status: &AgentStatus) {}

    /// Notes pane folder paths (`cwd` and `foreground_cwd`) for Windows share rules.
    fn note_pane_folders(&mut self, _folders: &[String]) {}

    /// Reads the current order sequence metadata, if configured.
    fn order_sequence_read(&self) -> Option<OrderSequenceState> {
        None
    }

    /// Stats a plain regular file (returns `None` for non-regular files, symlinks, or missing files).
    fn stat_plain_file(&self, path: &str) -> Option<PlainFileStat> {
        stat_plain_file_fs(Path::new(path))
    }

    /// Reads up to `len` bytes from `path` starting at `offset`.
    fn read_file_slice(&self, path: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        read_file_slice_fs(Path::new(path), offset, len)
    }

    /// Reads whether `pane` is currently showing an unreported waiting card on screen.
    fn waiting_card(&mut self, _pane: &HerdrPane, _all_panes: &[HerdrPane]) -> CardRead {
        CardRead::Unknown
    }
}

/// Safe regular-file stat helper (`plain()` in `server/claude-subagents.ts`).
///
/// Rejects symlinks and non-regular files.
#[must_use]
pub fn stat_plain_file_fs(path: &Path) -> Option<PlainFileStat> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    let id = format!("{}:{}", meta.dev(), meta.ino());
    #[cfg(not(unix))]
    let id = format!("{}", meta.len());
    Some(PlainFileStat {
        id,
        size: meta.len(),
    })
}

/// Safe bounded slice read helper using `libc::O_NONBLOCK | libc::O_NOFOLLOW` on Unix.
pub fn read_file_slice_fs(path: &Path, offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let mut file = opts.open(path).map_err(|e| StatusError::TranscriptRead {
        path: path.display().to_string(),
        reason: e.to_string(),
    })?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| StatusError::TranscriptRead {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
    let mut buf = vec![0u8; len];
    let n = file
        .read(&mut buf)
        .map_err(|e| StatusError::TranscriptRead {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
    buf.truncate(n);
    Ok(buf)
}
