//! 1:1 Rust port of Ovis `server/codex-turn-ends.ts`.
//!
//! Tracks how each Codex pane's turn ended using either the Codex app server's
//! authoritative status or bounded reads of the pane's Codex rollout file.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::time_util::now_epoch_ms;

/// Milliseconds a failed initial rollout lookup waits before its single retry.
pub const CODEX_TURN_END_RETRY_MS: i64 = 2000;

/// Outcome reported by `lastTurnEnd` when reading a Codex rollout file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexTurnEnd {
    /// Turn is still running.
    Running,
    /// Turn completed with an answer.
    Answered,
    /// Turn ended in failure.
    Failed,
    /// No conclusive turn-end marker found.
    Unknown,
}

/// Authoritative turn status reported by an Ovis-managed Codex app server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServedTurnState {
    /// Turn is still running.
    Running,
    /// Turn answered.
    Answered,
    /// Turn failed.
    Failed,
}

/// Terminal turn-end event emitted via [`CodexTurnEndsDeps::ended`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnEndOutcome {
    /// Turn answered.
    Answered,
    /// Turn failed.
    Failed,
}

/// Supported 9-engine transcript source kinds (strictly pruned to the 9 retained engines).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TranscriptSource {
    /// `codex-transcript`
    CodexTranscript,
    /// `pi-transcript`
    PiTranscript,
    /// `claude-transcript`
    ClaudeTranscript,
    /// `omp-transcript`
    OmpTranscript,
    /// `grok-transcript`
    GrokTranscript,
    /// `agy-transcript`
    AgyTranscript,
    /// `kimi-transcript`
    KimiTranscript,
    /// `opencode-transcript`
    OpencodeTranscript,
    /// `zcode-transcript`
    ZcodeTranscript,
}

/// Pane transcript resolution returned by [`CodexTurnEndsDeps::transcript`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneTranscriptInfo {
    /// Recognized transcript source.
    pub source: TranscriptSource,
    /// Path to the transcript file.
    pub path: PathBuf,
}

/// Minimal agent session metadata on a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSession {
    /// Agent identifier (e.g. `"codex"`, `"pi"`, `"claude"`, `"omp"`, `"grok"`, `"agy"`, `"kimi"`, `"opencode"`, `"zcode"`).
    pub agent: String,
    /// Session value/identifier.
    pub value: String,
}

/// Minimal pane representation required by [`CodexTurnEnds`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrPane {
    /// Unique pane identifier.
    pub pane_id: String,
    /// Active agent name in this pane, if any.
    pub agent: Option<String>,
    /// Active agent session in this pane, if any.
    pub agent_session: Option<AgentSession>,
}

/// Minimal session snapshot containing panes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Panes present in the snapshot.
    pub panes: Vec<HerdrPane>,
}

/// Injectable dependencies for [`CodexTurnEnds`].
pub trait CodexTurnEndsDeps {
    /// Current wall-clock time in epoch milliseconds (defaults to system clock).
    fn now_ms(&self) -> i64 {
        now_epoch_ms()
    }

    /// Authoritative status from an Ovis-managed Codex app server, if any.
    fn served(&self, pane_id: &str) -> Option<ServedTurnState>;

    /// Fetches a fresh session snapshot when none was supplied to `rest`.
    fn snapshot(&mut self) -> Result<SessionSnapshot>;

    /// Resolves the transcript for `pane_id` from `seen`.
    fn transcript(&mut self, pane_id: &str, seen: &SessionSnapshot) -> Result<PaneTranscriptInfo>;

    /// Reads the last turn end from a Codex rollout file at `path`.
    fn last_turn_end(&mut self, path: &Path) -> Result<CodexTurnEnd>;

    /// Notifies the hub when a pane's turn end is determined.
    fn ended(&mut self, pane_id: &str, end: TurnEndOutcome);
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LookedRollout {
    path: PathBuf,
    size: u64,
    pending: bool,
}

/// Ticket returned by [`CodexTurnEnds::begin_look`] representing an in-flight rollout read,
/// allowing deterministic testing of turn-generation races without an async runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookTicket {
    /// Pane being inspected.
    pub pane_id: String,
    /// Turn generation when the look began.
    pub turn: u64,
    /// Rollout path to read.
    pub path: PathBuf,
    /// File size observed before reading.
    pub size: u64,
    /// Previously cached `pending` flag, if any.
    pub previous_pending: Option<bool>,
}

/// Tracks per-pane Codex turn end states, failure read-epochs, rollout caching, and pane moves.
#[derive(Debug)]
pub struct CodexTurnEnds<D: CodexTurnEndsDeps> {
    deps: D,
    failed_panes: HashSet<String>,
    failed_at: HashMap<String, u64>,
    looked: HashMap<String, Option<LookedRollout>>,
    retry_at: HashMap<String, i64>,
    turns: HashMap<String, u64>,
    sessions: HashMap<String, String>,
    turn: u64,
    reads: u64,
}

impl<D: CodexTurnEndsDeps> CodexTurnEnds<D> {
    /// Creates a new tracker wired to `deps`.
    #[must_use]
    pub fn new(deps: D) -> Self {
        Self {
            deps,
            failed_panes: HashSet::new(),
            failed_at: HashMap::new(),
            looked: HashMap::new(),
            retry_at: HashMap::new(),
            turns: HashMap::new(),
            sessions: HashMap::new(),
            turn: 0,
            reads: 0,
        }
    }

    /// Borrows the underlying dependencies.
    #[must_use]
    pub fn deps(&self) -> &D {
        &self.deps
    }

    /// Mutably borrows the underlying dependencies.
    pub fn deps_mut(&mut self) -> &mut D {
        &mut self.deps
    }

    /// Marks the start of a snapshot read; failures recorded from here on are newer than this read.
    pub fn begin_read(&mut self) -> u64 {
        self.reads += 1;
        self.reads
    }

    /// Records that `pane_id` began working as a Codex (`began == true`) or cleared its Codex turn.
    pub fn working(&mut self, pane_id: &str, began: bool) {
        self.failed_panes.remove(pane_id);
        self.failed_at.remove(pane_id);
        self.looked.remove(pane_id);
        self.retry_at.remove(pane_id);
        self.sessions.remove(pane_id);
        if began {
            self.turn += 1;
            self.turns.insert(pane_id.to_string(), self.turn);
        } else {
            self.turns.remove(pane_id);
        }
    }

    /// Notes the Codex session running in `pane`; if it changed mid-turn, clears the tracked turn.
    pub fn note_session(&mut self, pane: &HerdrPane) {
        let Some(session) = &pane.agent_session else {
            return;
        };
        if session.agent != "codex" || !self.turns.contains_key(&pane.pane_id) {
            return;
        }
        if let Some(before) = self.sessions.get(&pane.pane_id) {
            if before != &session.value {
                self.working(&pane.pane_id, false);
            }
        } else {
            self.sessions
                .insert(pane.pane_id.clone(), session.value.clone());
        }
    }

    /// Returns the current tracked turn generation for `pane_id`, if any.
    #[must_use]
    pub fn turn_of(&self, pane_id: &str) -> Option<u64> {
        self.turns.get(pane_id).copied()
    }

    /// Returns whether `pane_id` currently has an active failure flag.
    #[must_use]
    pub fn failed(&self, pane_id: &str) -> bool {
        self.failed_panes.contains(pane_id)
    }

    /// Returns whether any pane currently has an active failure flag.
    #[must_use]
    pub fn any_failed(&self) -> bool {
        !self.failed_panes.is_empty()
    }

    /// Returns whether any failure recorded for `pane_id` was recorded before snapshot read `read`.
    #[must_use]
    pub fn failed_before(&self, pane_id: &str, read: u64) -> bool {
        self.failed_at
            .get(pane_id)
            .is_none_or(|&recorded| recorded < read)
    }

    /// Returns whether the last look found the turn still pending or scheduled a retry.
    #[must_use]
    pub fn unsettled(&self, pane_id: &str) -> bool {
        self.looked
            .get(pane_id)
            .and_then(Option::as_ref)
            .is_some_and(|l| l.pending)
            || self.retry_at.contains_key(pane_id)
    }

    /// Marks `pane_id` as failed at the current snapshot read epoch.
    pub fn fail(&mut self, pane_id: &str) {
        self.failed_panes.insert(pane_id.to_string());
        self.failed_at.insert(pane_id.to_string(), self.reads);
    }

    /// Clears a failure on `pane_id`, returning `true` if a failure was previously set.
    pub fn answer(&mut self, pane_id: &str) -> bool {
        self.failed_at.remove(pane_id);
        self.failed_panes.remove(pane_id)
    }

    fn mark_unavailable(&mut self, pane_id: &str, turn: u64, had_known: bool) {
        if self.turns.get(pane_id).copied() != Some(turn) {
            return;
        }
        if had_known || self.retry_at.contains_key(pane_id) {
            self.looked.insert(pane_id.to_string(), None);
            self.retry_at.remove(pane_id);
        } else {
            let now = self.deps.now_ms();
            self.retry_at
                .insert(pane_id.to_string(), now + CODEX_TURN_END_RETRY_MS);
        }
    }

    /// Phase 1 of [`Self::rest`]: resolves whether a rollout read is needed and returns a
    /// [`LookTicket`] if `last_turn_end` should be invoked.
    pub fn begin_look(
        &mut self,
        pane_id: &str,
        snapshot: Option<&SessionSnapshot>,
    ) -> Option<LookTicket> {
        let turn = self.turns.get(pane_id).copied().unwrap_or(0);
        let served = if turn == 0 {
            None
        } else {
            self.deps.served(pane_id)
        };
        match served {
            Some(ServedTurnState::Answered) => {
                self.deps.ended(pane_id, TurnEndOutcome::Answered);
                return None;
            }
            Some(ServedTurnState::Failed) => {
                self.deps.ended(pane_id, TurnEndOutcome::Failed);
                return None;
            }
            Some(ServedTurnState::Running) | None => {}
        }

        let known_entry = self.looked.get(pane_id).cloned();
        let retry_deadline = self.retry_at.get(pane_id).copied().unwrap_or(0);
        if turn == 0 || matches!(known_entry, Some(None)) || retry_deadline > self.deps.now_ms() {
            return None;
        }

        let known = known_entry.flatten();
        let had_known = known.is_some();

        let (path, size, previous_pending) = if let Some(ref k) = known {
            let Ok(meta) = std::fs::metadata(&k.path) else {
                self.mark_unavailable(pane_id, turn, had_known);
                return None;
            };
            let current_size = meta.len();
            if k.size == current_size {
                return None;
            }
            (k.path.clone(), current_size, Some(k.pending))
        } else {
            let owned_snap;
            let seen = match snapshot {
                Some(s) => s,
                None => match self.deps.snapshot() {
                    Ok(s) => {
                        owned_snap = s;
                        &owned_snap
                    }
                    Err(_) => {
                        self.mark_unavailable(pane_id, turn, had_known);
                        return None;
                    }
                },
            };
            if self.turns.get(pane_id).copied() != Some(turn) {
                return None;
            }
            if let Some(pane) = seen.panes.iter().find(|p| p.pane_id == pane_id)
                && pane.agent.as_deref() == Some("codex")
            {
                self.note_session(pane);
            }
            if self.turns.get(pane_id).copied() != Some(turn) {
                return None;
            }
            let Ok(transcript) = self.deps.transcript(pane_id, seen) else {
                self.mark_unavailable(pane_id, turn, had_known);
                return None;
            };
            if transcript.source != TranscriptSource::CodexTranscript {
                if self.turns.get(pane_id).copied() == Some(turn) {
                    self.looked.insert(pane_id.to_string(), None);
                    self.retry_at.remove(pane_id);
                }
                return None;
            }
            let Ok(meta) = std::fs::metadata(&transcript.path) else {
                self.mark_unavailable(pane_id, turn, had_known);
                return None;
            };
            (transcript.path, meta.len(), None)
        };

        if self.turns.get(pane_id).copied() != Some(turn) {
            return None;
        }
        self.retry_at.remove(pane_id);

        Some(LookTicket {
            pane_id: pane_id.to_string(),
            turn,
            path,
            size,
            previous_pending,
        })
    }

    /// Phase 2 of [`Self::rest`]: applies the result of `last_turn_end` for `ticket`,
    /// ignoring stale results if the pane's turn generation changed while the read was in flight.
    pub fn complete_look(&mut self, ticket: &LookTicket, end: CodexTurnEnd) {
        if self.turns.get(&ticket.pane_id).copied() != Some(ticket.turn) {
            return;
        }
        let pending = matches!(end, CodexTurnEnd::Running)
            || (matches!(end, CodexTurnEnd::Unknown) && ticket.previous_pending.unwrap_or(true));
        self.looked.insert(
            ticket.pane_id.clone(),
            Some(LookedRollout {
                path: ticket.path.clone(),
                size: ticket.size,
                pending,
            }),
        );
        let outcome = match end {
            CodexTurnEnd::Answered => Some(TurnEndOutcome::Answered),
            CodexTurnEnd::Failed => Some(TurnEndOutcome::Failed),
            CodexTurnEnd::Running | CodexTurnEnd::Unknown => None,
        };
        if let Some(final_end) = outcome
            && self.deps.served(&ticket.pane_id) != Some(ServedTurnState::Failed)
        {
            self.deps.ended(&ticket.pane_id, final_end);
        }
    }

    /// Checks how `pane_id`'s turn ended once the pane is at rest.
    pub fn rest(&mut self, pane_id: &str, snapshot: Option<&SessionSnapshot>) {
        let Some(ticket) = self.begin_look(pane_id, snapshot) else {
            return;
        };
        if let Ok(end) = self.deps.last_turn_end(&ticket.path) {
            self.complete_look(&ticket, end);
        }
    }

    /// Transfers all tracked state when a pane changes ID from `from` to `to`.
    pub fn moved(&mut self, from: &str, to: &str) {
        if let Some(v) = self.failed_at.remove(from) {
            self.failed_at.insert(to.to_string(), v);
        }
        if let Some(v) = self.turns.remove(from) {
            self.turns.insert(to.to_string(), v);
        }
        if let Some(v) = self.looked.remove(from) {
            self.looked.insert(to.to_string(), v);
        }
        if let Some(v) = self.sessions.remove(from) {
            self.sessions.insert(to.to_string(), v);
        }
        if let Some(v) = self.retry_at.remove(from) {
            self.retry_at.insert(to.to_string(), v);
        }
        if self.failed_panes.remove(from) {
            self.failed_panes.insert(to.to_string());
        }
    }
}
