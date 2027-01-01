//! OMP startup report waiting (`ompWaits`, `ompUnknown`, `ompStarts`, `waitForOmp`, `awaitsOmp`)
//! and Claude dialog close polling (`claudeDialogWaits`, `waitForClaudeDialog`).

use std::collections::HashMap;

use ovis_core_composer_input::CLAUDE_DIALOG_WAIT_MS;
use ovis_pending_queue::{AgentStatus, OmpStartTracker, PendingOwner};

/// Active OMP startup wait entry for a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OmpWaitEntry {
    /// Deadline ms (`None` when herdr failed to answer and we retry once after poll interval).
    pub until: Option<u64>,
}

/// Active Claude dialog close wait entry for a pane (`claudeDialogWaits`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeDialogWait {
    pub owner: PendingOwner,
    pub item_id: String,
    pub before: AgentStatus,
    pub mark: u64,
    pub deadline: u64,
}

/// Tracks OMP startup polling state and Claude dialog polling state.
#[derive(Debug, Default)]
pub struct WaitTracker {
    pub omp_waits: HashMap<String, OmpWaitEntry>,
    pub omp_unknown: HashMap<String, u64>,
    pub omp_tracker: OmpStartTracker,
    pub claude_dialog_waits: HashMap<String, ClaudeDialogWait>,
}

impl WaitTracker {
    /// Creates an empty [`WaitTracker`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `pane_id` currently has an active OMP startup wait loop.
    #[must_use]
    pub fn has_omp_wait(&self, pane_id: &str) -> bool {
        self.omp_waits.contains_key(pane_id)
    }

    /// Returns `true` if `pane_id` currently has an active Claude dialog wait loop.
    #[must_use]
    pub fn has_claude_dialog_wait(&self, pane_id: &str) -> bool {
        self.claude_dialog_waits.contains_key(pane_id)
    }

    /// Registers or updates a Claude dialog wait for `pane_id`, keeping the original `deadline`
    /// if a wait is already running. Returns `true` if a new wait was started.
    pub fn register_claude_dialog_wait(
        &mut self,
        pane_id: &str,
        owner: PendingOwner,
        item_id: String,
        before: AgentStatus,
        mark: u64,
        now_ms: u64,
    ) -> bool {
        let running = self.claude_dialog_waits.get(pane_id);
        let deadline = running
            .map(|w| w.deadline)
            .unwrap_or_else(|| now_ms.saturating_add(CLAUDE_DIALOG_WAIT_MS));
        let was_running = running.is_some();
        self.claude_dialog_waits.insert(
            pane_id.to_owned(),
            ClaudeDialogWait {
                owner,
                item_id,
                before,
                mark,
                deadline,
            },
        );
        !was_running
    }

    /// Clears OMP state when a pane ends or moves.
    pub fn clear_pane_omp(&mut self, pane_id: &str) {
        self.omp_waits.remove(pane_id);
        self.omp_unknown.remove(pane_id);
        self.omp_tracker.forget(pane_id);
    }
}
