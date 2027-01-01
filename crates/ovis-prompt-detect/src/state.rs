//! Prompt state-machine types, per-asking identity fingerprinting, and bounded LRU caches.
//!
//! All state is encapsulated inside [`PromptTracker`] (zero global mutable state) with an
//! injectable [`PromptClock`] so both detection (`ovis-prompt-detect`) and answer routing
//! (`ovis-prompt-answer`) share deterministic, testable state transitions.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::{IndexMap, IndexSet};
use ovis_approvals_hub::CommandEvent;
use ovis_conversation_and_ledgers::codex_queue::QueueFront;
use ovis_dialogs_core::shared::{public_prompt, InteractivePrompt, ParsedPrompt};
use ovis_dialogs_omp_form::omp_ask::OmpAskCall;
use ovis_dialogs_registry_records::agy::{agy_card_pending, AgyCardPending};
use ovis_outcome::CommandReservations;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::commands::PaneCommandSend;
use crate::opencode_card::OpenCodeFormMeta;

/// How long a held-message candidate with invisible characters is remembered (10 minutes).
pub const HELD_WINDOW_MS: u64 = 10 * 60_000;
/// Maximum wait for pending process bindings during command outcome polling.
pub const BINDING_WAIT_MS: u64 = 250;
/// How long a send waiting for its own session after a restart may adopt the next session.
pub const STALE_SESSION_LAG_MS: u64 = 60_000;
/// Maximum panes tracked in the fallback-logged set.
pub const FALLBACK_LOGGED_MAX: usize = 256;
/// Settling window after answering a form or trust dialog (3 seconds).
pub const FORM_SETTLE_MS: u64 = 3_000;
/// Cache TTL for Codex queue rollout path resolution (15 seconds).
pub const QUEUE_ROLLOUT_MS: u64 = 15_000;
/// Maximum wait for a partial Antigravity question to finish drawing before fallback (1.5 seconds).
pub const AGY_DRAW_MS: u64 = 1_500;
/// Consecutive OMP transcript lookup failures before discarding the cached binding.
pub const OMP_LOOKUP_FAILURES: u32 = 3;
/// Maximum hook-heard commands retained per pane.
pub const HOOK_HEARD_MAX: usize = 8;
/// How long an unmatched hook-heard command waits for its send to be noted (30 seconds).
pub const HOOK_HEARD_MS: u64 = 30_000;
/// Maximum panes in `chat_sent` and `hook_heard` LRU maps.
pub const CHAT_SENT_MAX: usize = 128;
/// Maximum panes in `forms_answered`, `trusts_answered`, `opencode_closed`, `queue_rollouts`,
/// `queue_fronts`, and `omp_lookups` LRU maps.
pub const SMALL_LRU_MAX: usize = 64;

/// Clock abstraction for deterministic timestamps in tests and diff-testing.
pub trait PromptClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Real wall-clock implementation backed by [`SystemTime`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemPromptClock;

impl PromptClock for SystemPromptClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0)
    }
}

/// Manual deterministic clock for unit tests and differential testing.
#[derive(Debug, Clone)]
pub struct ManualPromptClock {
    now: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ManualPromptClock {
    #[must_use]
    pub fn new(initial_ms: u64) -> Self {
        Self {
            now: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(initial_ms)),
        }
    }

    pub fn set(&self, ms: u64) {
        self.now.store(ms, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn advance(&self, delta_ms: u64) -> u64 {
        self.now
            .fetch_add(delta_ms, std::sync::atomic::Ordering::SeqCst)
            + delta_ms
    }
}

impl PromptClock for ManualPromptClock {
    fn now_ms(&self) -> u64 {
        self.now.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Record of a waiting card that was just answered, retained for [`FORM_SETTLE_MS`] so a periodic
/// `waiting_card` read seeing the tearing-down card recognizes the same asking without reopening
/// it to duplicate answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnsweredAsking {
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    pub at: u64,
}

/// Per-pane asking occurrence state (`Asking` in `server/prompt.ts`, pruned of `gjcCall` and `letta` `picked`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asking {
    pub content: Option<String>,
    pub n: u64,
    pub queued: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered: Option<AnsweredAsking>,
}

/// Immutable snapshot of an [`Asking`] taken before an async read for race-safe `waiting_asking_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskingSnapshot {
    pub asking_n: u64,
    pub content: Option<String>,
    pub call: Option<String>,
}

/// A public [`InteractivePrompt`] stamped with its per-asking hashed ID, alongside its parsed
/// metadata and occurrence number for downstream answer routing.
#[derive(Clone)]
pub struct StampedPrompt {
    pub prompt: InteractivePrompt,
    pub parsed: ParsedPrompt,
    pub asking_n: u64,
    pub opencode_form: Option<OpenCodeFormMeta>,
}

/// Held-message candidate with invisible characters for a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldCandidate {
    pub text: String,
    pub at: u64,
}

/// Recently answered folder-trust dialog (for `agy-trust` settling).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustAnswered {
    pub content: String,
    pub at: u64,
}

/// Recently closed OpenCode permission or form session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeClosed {
    pub session_id: String,
    pub at: u64,
}

/// Cached Codex rollout path for collapsed question queue reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRollout {
    pub path: Option<String>,
    pub at: u64,
}

/// Remembered front question of a Codex queue bound to a specific rollout file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredQueueFront {
    pub front: QueueFront,
    pub rollout: String,
}

/// Cached OMP transcript ask lookup for a pane (`OmpLookups` entry).
#[derive(Debug, Clone)]
pub struct OmpLookupEntry {
    pub path: String,
    pub open: Vec<OmpAskCall>,
    pub failures: u32,
}

/// Type alias matching Ovis `OmpLookups`.
pub type OmpLookups = IndexMap<String, OmpLookupEntry>;

/// A command reported by an agent hook before its chat send was noted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeardCommand {
    pub event: CommandEvent,
    pub agent: String,
    pub at: u64,
}

/// Per-pane chat submission and command outcome tracking entry.
#[derive(Debug)]
pub struct ChatSentEntry {
    pub text: String,
    pub commands: Vec<PaneCommandSend>,
    pub reservations: CommandReservations,
}

/// Whether `entry` describes the same card as `(content, call)` (mirroring `sameAskingCard` in `prompt.ts`).
#[must_use]
pub fn same_asking_card(
    entry_content: Option<&str>,
    entry_call: Option<&str>,
    content: &str,
    call: Option<&str>,
) -> bool {
    entry_content == Some(content)
        && match (call, entry_call) {
            (Some(c), Some(ec)) => ec == c,
            _ => true,
        }
}

/// Computes the 12-hex-char public prompt ID for an asking occurrence:
/// `sha256(JSON.stringify([raw_id, server_run, asking_n])).slice(0, 12)`.
#[must_use]
pub fn hash_asking_id(raw_id: &str, server_run: &str, asking_n: u64) -> String {
    let payload = serde_json::to_string(&(raw_id, server_run, asking_n)).unwrap_or_default();
    let digest = Sha256::digest(payload.as_bytes());
    let mut hex = String::with_capacity(12);
    for b in &digest[..6] {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Returns the stable per-asking identity carried to `CardWaits` (`promptAskingId` in `prompt.ts`).
#[must_use]
pub fn prompt_asking_id(
    parsed: &ParsedPrompt,
    opencode_form: Option<&OpenCodeFormMeta>,
    asking_n: Option<u64>,
) -> Option<String> {
    if let Some(perm) = &parsed.open_code_permission {
        return Some(format!(
            "opencode-permission:{}:{}",
            perm.session_id, perm.request_id
        ));
    }
    if let Some(form) = opencode_form {
        return Some(format!(
            "opencode-form:{}:{}",
            form.session_id, form.form_id
        ));
    }
    asking_n.map(|n| format!("asking:{n}"))
}

fn lru_insert<V>(map: &mut IndexMap<String, V>, key: String, value: V, max: usize) {
    map.shift_remove(&key);
    map.insert(key, value);
    while map.len() > max {
        map.shift_remove_index(0);
    }
}

/// Encapsulates all per-pane prompt detection and asking-lifecycle state (zero globals).
///
/// Designed to be owned by the prompt service and shared between `ovis-prompt-detect` and
/// `ovis-prompt-answer`.
pub struct PromptTracker {
    pub server_run: String,
    pub askings: IndexMap<String, Asking>,
    pub asking_count: u64,
    pub applied_claude_reads: IndexMap<String, u64>,
    pub claude_reads: u64,
    pub answers_under_way: HashSet<String>,
    pub answer_turns: IndexMap<String, u64>,
    pub fallback_logged: IndexSet<String>,
    pub held_candidates: IndexMap<String, HeldCandidate>,
    pub forms_answered: IndexMap<String, u64>,
    pub trusts_answered: IndexMap<String, TrustAnswered>,
    pub opencode_closed: IndexMap<String, OpenCodeClosed>,
    pub agy_ask_seen: IndexMap<String, u64>,
    pub queue_rollouts: IndexMap<String, QueueRollout>,
    pub queue_fronts: IndexMap<String, StoredQueueFront>,
    pub omp_lookups: OmpLookups,
    pub chat_sent: IndexMap<String, ChatSentEntry>,
    pub hook_heard: IndexMap<String, Vec<HeardCommand>>,
}

impl Default for PromptTracker {
    fn default() -> Self {
        Self::new("000000000000")
    }
}

impl PromptTracker {
    /// Creates a new tracker with an explicit `server_run` salt (12 hex chars in production,
    /// deterministic constant in tests and diff-testing).
    #[must_use]
    pub fn new(server_run: impl Into<String>) -> Self {
        Self {
            server_run: server_run.into(),
            askings: IndexMap::new(),
            asking_count: 0,
            applied_claude_reads: IndexMap::new(),
            claude_reads: 0,
            answers_under_way: HashSet::new(),
            answer_turns: IndexMap::new(),
            fallback_logged: IndexSet::new(),
            held_candidates: IndexMap::new(),
            forms_answered: IndexMap::new(),
            trusts_answered: IndexMap::new(),
            opencode_closed: IndexMap::new(),
            agy_ask_seen: IndexMap::new(),
            queue_rollouts: IndexMap::new(),
            queue_fronts: IndexMap::new(),
            omp_lookups: IndexMap::new(),
            chat_sent: IndexMap::new(),
            hook_heard: IndexMap::new(),
        }
    }

    /// Returns the current answer-turn counter for `pane_id`.
    #[must_use]
    pub fn answer_turn(&self, pane_id: &str) -> u64 {
        self.answer_turns.get(pane_id).copied().unwrap_or(0)
    }

    /// Returns `true` if an answer is currently being typed/routed to `pane_id`.
    #[must_use]
    pub fn is_answer_under_way(&self, pane_id: &str) -> bool {
        self.answers_under_way.contains(pane_id)
    }

    /// Marks an answer as in-flight for `pane_id` and increments its answer turn.
    pub fn begin_answer(&mut self, pane_id: &str) -> u64 {
        self.answers_under_way.insert(pane_id.to_owned());
        let next = self.answer_turn(pane_id) + 1;
        self.answer_turns.insert(pane_id.to_owned(), next);
        next
    }

    /// Marks an answer as finished for `pane_id` and increments its answer turn.
    pub fn end_answer(&mut self, pane_id: &str) -> u64 {
        self.answers_under_way.remove(pane_id);
        let next = self.answer_turn(pane_id) + 1;
        self.answer_turns.insert(pane_id.to_owned(), next);
        next
    }

    /// Allocates the next monotonic Claude read sequence number.
    pub fn next_claude_read(&mut self) -> u64 {
        self.claude_reads += 1;
        self.claude_reads
    }

    /// Checks whether a Claude read is obsolete and publishes it if current.
    ///
    /// Mirrors lines 863–877 of Ovis `server/prompt.ts`. Returns `true` if the read is obsolete
    /// (stale) and must be discarded.
    pub fn check_and_publish_claude_read(
        &mut self,
        pane_id: &str,
        claude_read: u64,
        occurrence: Option<u64>,
        turns: u64,
        shown_raw_id: Option<&str>,
        aborted: bool,
    ) -> bool {
        if claude_read == 0 {
            return false;
        }
        let mut obsolete = aborted;
        let applied = self.applied_claude_reads.get(pane_id).copied().unwrap_or(0);
        if !obsolete && claude_read < applied {
            let asking = self.askings.get(pane_id);
            obsolete = shown_raw_id.is_none()
                || asking.is_none()
                || asking.map(|a| a.n) != occurrence
                || asking.and_then(|a| a.content.as_deref()) != shown_raw_id
                || self.answer_turn(pane_id) != turns;
        } else if !obsolete
            && !self.answers_under_way.contains(pane_id)
            && self.answer_turn(pane_id) == turns
        {
            self.applied_claude_reads
                .insert(pane_id.to_owned(), claude_read);
        }
        obsolete
    }

    /// Snapshots the current asking state for `pane_id` before an async read.
    #[must_use]
    pub fn snapshot_asking(&self, pane_id: &str) -> Option<AskingSnapshot> {
        self.askings.get(pane_id).map(|a| AskingSnapshot {
            asking_n: a.n,
            content: a.content.clone(),
            call: a.call.clone(),
        })
    }

    /// Advances the per-pane asking occurrence state and stamps `parsed` with its public hashed ID.
    ///
    /// Mirrors `asked()` in Ovis `server/prompt.ts` (pruned of `gjcCall` and `letta` `picked`).
    pub fn asked(
        &mut self,
        pane_id: &str,
        parsed: Option<ParsedPrompt>,
        opencode_form: Option<OpenCodeFormMeta>,
        turns: u64,
    ) -> Option<StampedPrompt> {
        let settled =
            !self.answers_under_way.contains(pane_id) && self.answer_turn(pane_id) == turns;
        if settled {
            let Some(ref p) = parsed else {
                if let Some(asking) = self.askings.get_mut(pane_id) {
                    asking.content = None;
                    asking.answered = None;
                }
                return None;
            };
            let raw_id = p.prompt.id.as_str();
            let call = p.omp_call.as_deref();
            let needs_new = match self.askings.get(pane_id) {
                None => true,
                Some(asking) => {
                    asking.content.as_deref() != Some(raw_id)
                        || match (call, asking.call.as_deref()) {
                            (Some(c), Some(ac)) => ac != c,
                            _ => false,
                        }
                }
            };
            if needs_new {
                self.asking_count += 1;
                let asking = Asking {
                    content: Some(raw_id.to_owned()),
                    n: self.asking_count,
                    queued: p.prompt.queued.is_some(),
                    call: call.map(ToOwned::to_owned),
                    answered: None,
                };
                self.askings.insert(pane_id.to_owned(), asking);
            } else if let Some(c) = call {
                if let Some(asking) = self.askings.get_mut(pane_id) {
                    asking.call = Some(c.to_owned());
                }
            }
        }
        let parsed = parsed?;
        let asking_n = self.askings.get(pane_id).map(|a| a.n).unwrap_or(0);
        let mut pub_prompt = public_prompt(&parsed);
        pub_prompt.id = hash_asking_id(&pub_prompt.id, &self.server_run, asking_n);
        Some(StampedPrompt {
            prompt: pub_prompt,
            parsed,
            asking_n,
            opencode_form,
        })
    }

    /// Ends the current asking for `pane_id` without deleting its occurrence counter.
    pub fn asking_ended(&mut self, pane_id: &str) {
        if let Some(asking) = self.askings.get_mut(pane_id) {
            asking.content = None;
            asking.answered = None;
        }
    }

    /// Marks the current asking for `pane_id` as answered, retaining its raw content id for
    /// [`FORM_SETTLE_MS`] so periodic `waiting_card` polls do not mint a fresh asking while the
    /// card tears down.
    pub fn asking_answered(
        &mut self,
        pane_id: &str,
        asking_n: u64,
        parsed: &ParsedPrompt,
        alt_content: Option<&str>,
        now_ms: u64,
    ) {
        self.asking_ended(pane_id);
        if let Some(asking) = self.askings.get_mut(pane_id) {
            if asking.n == asking_n {
                let raw_id = parsed.prompt.id.clone();
                let alt = alt_content
                    .filter(|alt| *alt != raw_id.as_str())
                    .map(ToOwned::to_owned);
                asking.answered = Some(AnsweredAsking {
                    content: raw_id,
                    alt_content: alt,
                    call: parsed.omp_call.clone(),
                    at: now_ms,
                });
            }
        }
    }

    /// Forgets all asking history for a closed pane (`forgetPromptAsking`).
    pub fn forget_prompt_asking(&mut self, pane_id: &str) {
        self.askings.shift_remove(pane_id);
    }

    /// Notifies that the pane's agent resumed working (`promptWaitEnded`).
    ///
    /// Does not end a queued Codex question, which Codex asks while continuing to work.
    pub fn prompt_wait_ended(&mut self, pane_id: &str) {
        if !self.askings.get(pane_id).is_some_and(|a| a.queued) {
            self.asking_ended(pane_id);
        }
    }

    /// Resolves or mints the per-asking identity for a `waiting_card` read (`waitingAskingId`).
    pub fn waiting_asking_id(
        &mut self,
        pane_id: &str,
        parsed: &ParsedPrompt,
        opencode_form: Option<&OpenCodeFormMeta>,
        turns: u64,
        before: Option<&AskingSnapshot>,
        now_ms: u64,
    ) -> Option<String> {
        if let Some(perm) = &parsed.open_code_permission {
            return Some(format!(
                "opencode-permission:{}:{}",
                perm.session_id, perm.request_id
            ));
        }
        if let Some(form) = opencode_form {
            return Some(format!(
                "opencode-form:{}:{}",
                form.session_id, form.form_id
            ));
        }
        let content = parsed.prompt.id.as_str();
        let call = parsed.omp_call.as_deref();
        let settled =
            !self.answers_under_way.contains(pane_id) && self.answer_turn(pane_id) == turns;

        if let Some(asking) = self.askings.get_mut(pane_id) {
            if same_asking_card(
                asking.content.as_deref(),
                asking.call.as_deref(),
                content,
                call,
            ) {
                if settled {
                    if let Some(c) = call {
                        asking.call = Some(c.to_owned());
                    }
                }
                return Some(format!("asking:{}", asking.n));
            }
            if let Some(ref answered) = asking.answered {
                let fresh = now_ms.saturating_sub(answered.at) < FORM_SETTLE_MS;
                let matches_primary = same_asking_card(
                    Some(answered.content.as_str()),
                    answered.call.as_deref(),
                    content,
                    call,
                );
                let matches_alt = answered.alt_content.as_deref().is_some_and(|alt| {
                    same_asking_card(Some(alt), answered.call.as_deref(), content, call)
                });
                if fresh && (matches_primary || matches_alt) {
                    return Some(format!("asking:{}", asking.n));
                }
                if !fresh && settled {
                    asking.answered = None;
                }
            }
        }

        if !settled {
            if let Some(b) = before {
                let current_n = self.askings.get(pane_id).map(|a| a.n);
                if same_asking_card(b.content.as_deref(), b.call.as_deref(), content, call)
                    && (current_n.is_none() || current_n == Some(b.asking_n))
                {
                    return Some(format!("asking:{}", b.asking_n));
                }
            }
            return None;
        }

        self.asking_count += 1;
        let n = self.asking_count;
        self.askings.insert(
            pane_id.to_owned(),
            Asking {
                content: Some(content.to_owned()),
                n,
                queued: parsed.prompt.queued.is_some(),
                call: call.map(ToOwned::to_owned),
                answered: None,
            },
        );
        Some(format!("asking:{n}"))
    }

    /// Clears a pane's `answered` marker if no answer is under way and turns have not advanced.
    pub fn clear_answered_if_settled(&mut self, pane_id: &str, turns: u64) {
        if !self.answers_under_way.contains(pane_id) && self.answer_turn(pane_id) == turns {
            if let Some(asking) = self.askings.get_mut(pane_id) {
                asking.answered = None;
            }
        }
    }

    /// Records that a form was just answered on `pane_id`.
    pub fn form_answered(&mut self, pane_id: &str, now_ms: u64) {
        lru_insert(
            &mut self.forms_answered,
            pane_id.to_owned(),
            now_ms,
            SMALL_LRU_MAX,
        );
    }

    /// Returns `true` if `pane_id` is within the bounded post-answer form settling window.
    #[must_use]
    pub fn is_form_settling(&self, pane_id: &str, now_ms: u64) -> bool {
        self.forms_answered
            .get(pane_id)
            .is_some_and(|&at| now_ms.saturating_sub(at) < FORM_SETTLE_MS)
    }

    /// Records that a folder-trust dialog (`agy-trust`) was just answered on `pane_id`.
    pub fn note_trust_answered(&mut self, pane_id: &str, content: String, now_ms: u64) {
        lru_insert(
            &mut self.trusts_answered,
            pane_id.to_owned(),
            TrustAnswered {
                content,
                at: now_ms,
            },
            SMALL_LRU_MAX,
        );
    }

    /// Checks whether a parsed trust card is still settling from a recent answer; clears stale
    /// entries when the dialog changed or the window elapsed.
    pub fn check_trust_settling(&mut self, pane_id: &str, content_id: &str, now_ms: u64) -> bool {
        if let Some(answered) = self.trusts_answered.get(pane_id) {
            if answered.content == content_id && now_ms.saturating_sub(answered.at) < FORM_SETTLE_MS
            {
                return true;
            }
        }
        self.trusts_answered.shift_remove(pane_id);
        false
    }

    /// Notes that an OpenCode permission or form closed on `pane_id`.
    pub fn note_opencode_closed(&mut self, pane_id: &str, session_id: String, now_ms: u64) {
        lru_insert(
            &mut self.opencode_closed,
            pane_id.to_owned(),
            OpenCodeClosed {
                session_id,
                at: now_ms,
            },
            SMALL_LRU_MAX,
        );
    }

    /// Returns `true` if `pane_id`'s OpenCode `session_id` recently closed a card within
    /// [`FORM_SETTLE_MS`].
    #[must_use]
    pub fn is_opencode_closed_settling(
        &self,
        pane_id: &str,
        session_id: &str,
        now_ms: u64,
    ) -> bool {
        self.opencode_closed.get(pane_id).is_some_and(|closed| {
            closed.session_id == session_id && now_ms.saturating_sub(closed.at) < FORM_SETTLE_MS
        })
    }

    /// Tracks whether an Antigravity question is still mid-draw before allowing a fallback card
    /// (`agyAwaitsDraw` in `prompt.ts`).
    pub fn agy_awaits_draw(&mut self, pane_id: &str, screen: &str, now_ms: u64) -> bool {
        let pending = agy_card_pending(screen);
        if pending != Some(AgyCardPending::Ask) {
            self.agy_ask_seen.shift_remove(pane_id);
            return pending == Some(AgyCardPending::Box);
        }
        let since = *self
            .agy_ask_seen
            .entry(pane_id.to_owned())
            .or_insert(now_ms);
        now_ms.saturating_sub(since) < AGY_DRAW_MS
    }

    /// Returns the held-message candidate for `pane_id` if still within [`HELD_WINDOW_MS`].
    pub fn held_candidate(&mut self, pane_id: &str, now_ms: u64) -> Option<String> {
        let entry = self.held_candidates.get(pane_id)?;
        if now_ms.saturating_sub(entry.at) > HELD_WINDOW_MS {
            self.held_candidates.shift_remove(pane_id);
            return None;
        }
        Some(entry.text.clone())
    }

    /// Records a message with invisible characters as a held-message candidate for `pane_id`.
    pub fn note_held_candidate(&mut self, pane_id: &str, text: String, now_ms: u64) {
        self.held_candidates
            .insert(pane_id.to_owned(), HeldCandidate { text, at: now_ms });
    }

    /// Clears any held-message candidate for `pane_id`.
    pub fn clear_held_candidate(&mut self, pane_id: &str) {
        self.held_candidates.shift_remove(pane_id);
    }

    /// Records a fallback-logged pane (returning `true` on first log up to [`FALLBACK_LOGGED_MAX`]).
    pub fn record_fallback_logged(&mut self, pane_id: &str) -> bool {
        if !self.fallback_logged.contains(pane_id)
            && self.fallback_logged.len() < FALLBACK_LOGGED_MAX
        {
            self.fallback_logged.insert(pane_id.to_owned());
            return true;
        }
        false
    }

    /// Clears the fallback-logged marker for `pane_id`.
    pub fn clear_fallback_logged(&mut self, pane_id: &str) {
        self.fallback_logged.shift_remove(pane_id);
    }

    /// Returns the last chat text submitted to `pane_id`.
    #[must_use]
    pub fn last_chat_submitted(&self, pane_id: &str) -> Option<&str> {
        self.chat_sent.get(pane_id).map(|e| e.text.as_str())
    }

    /// Notes a chat submission and optional slash-command send for `pane_id`, updating held
    /// candidates and command reservations (`noteSubmitted` in `prompt.ts`).
    pub fn note_submitted(
        &mut self,
        pane_id: &str,
        text: String,
        command: Option<PaneCommandSend>,
        now_ms: u64,
    ) {
        let (mut commands, mut reservations) = match self.chat_sent.shift_remove(pane_id) {
            Some(prev) => (prev.commands, prev.reservations),
            None => (Vec::new(), CommandReservations::new()),
        };
        let close_text = command
            .as_ref()
            .map(|c| c.send.text.as_str())
            .unwrap_or(text.as_str());
        let close_at = command
            .as_ref()
            .map(|c| c.send.at)
            .unwrap_or_else(|| now_ms.min(i64::MAX as u64) as i64);
        reservations.close(close_text, close_at);
        if let Some(cmd) = command {
            let readers = crate::registry::default_registry().readers_for(&cmd.send.agent);
            reservations.add(cmd.send.clone(), &readers);
            commands.push(cmd);
            if commands.len() > 5 {
                let excess = commands.len() - 5;
                commands.drain(0..excess);
            }
        }
        let has_invisible =
            ovis_dialogs_core::claude::invisible_char_re().is_some_and(|re| re.is_match(&text));
        if has_invisible {
            self.note_held_candidate(pane_id, text.clone(), now_ms);
        } else {
            self.clear_held_candidate(pane_id);
        }
        lru_insert(
            &mut self.chat_sent,
            pane_id.to_owned(),
            ChatSentEntry {
                text,
                commands,
                reservations,
            },
            CHAT_SENT_MAX,
        );
    }

    /// Records a hook-reported command event (`noteHookCommand` in `prompt.ts`), matching an open
    /// send or buffering it for up to [`HOOK_HEARD_MS`]. Returns the matched command ID if matched.
    pub fn note_hook_command(
        &mut self,
        pane_id: &str,
        agent: &str,
        event: CommandEvent,
        at: u64,
    ) -> Option<String> {
        if let Some(entry) = self.chat_sent.get(pane_id) {
            if let Some(sent) = entry
                .commands
                .iter()
                .find(|s| crate::commands::hook_ran(s, agent, &event, at))
            {
                return Some(sent.send.id.clone());
            }
        }
        let mut heard: Vec<HeardCommand> = self
            .hook_heard
            .shift_remove(pane_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| at.saturating_sub(e.at) < HOOK_HEARD_MS)
            .collect();
        heard.push(HeardCommand {
            event,
            agent: agent.to_owned(),
            at,
        });
        if heard.len() > HOOK_HEARD_MAX {
            let excess = heard.len() - HOOK_HEARD_MAX;
            heard.drain(0..excess);
        }
        lru_insert(
            &mut self.hook_heard,
            pane_id.to_owned(),
            heard,
            CHAT_SENT_MAX,
        );
        None
    }

    /// Removes per-pane state for panes no longer present in `live_pane_ids` (lines 845–851 of `prompt.ts`).
    pub fn prune_panes(&mut self, live_pane_ids: &[&str]) {
        let live: HashSet<&str> = live_pane_ids.iter().copied().collect();
        self.fallback_logged.retain(|id| live.contains(id.as_str()));
        self.askings.retain(|id, _| live.contains(id.as_str()));
        self.applied_claude_reads
            .retain(|id, _| live.contains(id.as_str()));
        self.answer_turns.retain(|id, _| live.contains(id.as_str()));
        self.held_candidates
            .retain(|id, _| live.contains(id.as_str()));
        self.chat_sent.retain(|id, _| live.contains(id.as_str()));
        self.agy_ask_seen.retain(|id, _| live.contains(id.as_str()));
    }
}
