use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};

use crate::types::{AgentStatus, HerdrPane, SessionSnapshot};

/// Reads in a row that find no card before a wait ends, unless an answer went to the pane.
pub const EMPTY_READS_END: usize = 2;
/// Reads in a row that say nothing before a wait ends.
pub const FAILED_READS_END: usize = 10;
pub const READS_AT_ONCE: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WaitingKind {
    Permission,
    Question,
}

impl WaitingKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
        }
    }
}

/// A card found on screen by a reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundCard {
    pub kind: Option<WaitingKind>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asking: Option<String>,
}

/// What one read found: the agent's asking, none (`null`), or nothing to go by (`undefined`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardRead {
    Found(FoundCard),
    None,
    Unknown,
}

/// The agent a read or a wait is for: its name, and its session where the pane says one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Asker {
    agent: String,
    session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Wait {
    kind: Option<WaitingKind>,
    id: String,
    asking: Option<String>,
    generation: u64,
    lifetime: u64,
    asker: Asker,
    empty: usize,
    failed: usize,
}

/// An asking whose answer was delivered before a wait for it existed, bound to the pane's lifetime and read count at delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AnsweredAsking {
    asking: String,
    lifetime: u64,
    at_read: u64,
}

/// One pane picked for a read: whose it was, and under which count of its agents, as the tick began.
#[derive(Debug, Clone)]
struct Picked {
    pane: HerdrPane,
    asker: Asker,
    lifetime: u64,
}

/// The panes as their agents' reports and the newest snapshot make them now.
pub trait Roster {
    fn all(&self) -> Vec<HerdrPane>;
    fn pane(&self, pane_id: &str) -> Option<HerdrPane>;
    fn lifetime(&self, pane_id: &str) -> u64;
}

fn asker_of(pane: &HerdrPane) -> Option<Asker> {
    let agent = pane.agent.as_deref().filter(|a| !a.is_empty())?;
    let session = pane
        .agent_session
        .as_ref()
        .filter(|s| s.agent == agent)
        .map(|s| s.value.clone());
    Some(Asker {
        agent: agent.to_string(),
        session,
    })
}

/// Another name is another agent, and so is another session of it; a session not known on one side tells nothing.
fn same_asker(one: &Asker, other: &Asker) -> bool {
    one.agent == other.agent
        && match (&one.session, &other.session) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
}

/// Whether the agent told for a pane now is not the one told before: another name, another session of it, or none any more.
pub fn changed_hands(before: &HerdrPane, now: &HerdrPane) -> bool {
    let Some(ran) = asker_of(before) else {
        return false;
    };
    match asker_of(now) {
        None => true,
        Some(runs) => !same_asker(&ran, &runs),
    }
}

/// State of an in-progress tick, chunked into batches of `READS_AT_ONCE`.
#[derive(Debug, Clone)]
pub struct TickPlan {
    panes: Vec<HerdrPane>,
    candidates: Vec<Picked>,
    cursor: usize,
}

impl TickPlan {
    pub fn panes(&self) -> &[HerdrPane] {
        &self.panes
    }
}

/// A batch of panes currently being read, allowing callers to interleave mutations before `finish_batch`.
#[derive(Debug, Clone)]
pub struct InFlightBatch {
    picked: Vec<Picked>,
    batch: Vec<(Picked, u64)>,
}

impl InFlightBatch {
    pub fn panes_to_read(&self) -> Vec<&HerdrPane> {
        self.batch.iter().map(|(c, _)| &c.pane).collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct CardWaits {
    waits: IndexMap<String, Wait>,
    /// Panes a card's answer went to since their last read that found no card, at the read count when delivered.
    answered: IndexMap<String, u64>,
    /// Per-asking answers delivered before any wait for that asking existed.
    answered_askings: IndexMap<String, AnsweredAsking>,
    /// Panes picked for a read under way or still queued, that still count.
    reading: IndexSet<String>,
    generations: u64,
    /// Monotonic count of reads begun, so a read begun before `answer()` never ends an answered wait on a pre-answer repaint.
    reads: u64,
}

impl CardWaits {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn waiting(&self, pane_id: &str) -> bool {
        self.waits.contains_key(pane_id)
    }

    /// Returns `None` if the pane is not waiting, `Some(None)` if waiting with no kind,
    /// or `Some(Some(kind))` if waiting with a specific kind.
    pub fn kind_of(&self, pane_id: &str) -> Option<Option<WaitingKind>> {
        self.waits.get(pane_id).map(|w| w.kind)
    }

    /// The wait generation the pane is currently in, if any.
    pub fn generation(&self, pane_id: &str) -> Option<u64> {
        self.waits.get(pane_id).map(|w| w.generation)
    }

    /// The per-asking identity of the wait the pane is in, if any.
    pub fn asking_of(&self, pane_id: &str) -> Option<&str> {
        self.waits.get(pane_id).and_then(|w| w.asking.as_deref())
    }

    /// Records that an answer begun under `generation` was delivered to `asking` in pane `lifetime`.
    pub fn answer(
        &mut self,
        pane_id: &str,
        generation: Option<u64>,
        asking: Option<&str>,
        lifetime: Option<u64>,
        began_asking: Option<&str>,
    ) {
        if let Some(gen_id) = generation {
            if let Some(wait) = self.waits.get(pane_id) {
                if wait.generation == gen_id {
                    self.answered.insert(pane_id.to_string(), self.reads);
                    if let (Some(ask), Some(lt), Some(wait_ask)) =
                        (asking, lifetime, wait.asking.as_deref())
                    {
                        if wait_ask != ask {
                            self.answered_askings.insert(
                                pane_id.to_string(),
                                AnsweredAsking {
                                    asking: ask.to_string(),
                                    lifetime: lt,
                                    at_read: self.reads,
                                },
                            );
                        }
                    }
                    return;
                }
            }
        }
        let (Some(ask), Some(lt)) = (asking, lifetime) else {
            return;
        };
        let same_wait =
            generation.is_some() && (began_asking.is_none() || began_asking == Some(ask));
        if same_wait {
            return;
        }
        if let Some(wait) = self.waits.get(pane_id) {
            if wait.asking.as_deref() == Some(ask) && wait.lifetime == lt {
                self.answered.insert(pane_id.to_string(), self.reads);
            }
            return;
        }
        self.answered_askings.insert(
            pane_id.to_string(),
            AnsweredAsking {
                asking: ask.to_string(),
                lifetime: lt,
                at_read: self.reads,
            },
        );
    }

    /// The pane is gone, or what is reported next tells its status: what it waited on goes, told to nobody.
    pub fn forget(&mut self, pane_id: &str) {
        self.waits.shift_remove(pane_id);
        self.answered.shift_remove(pane_id);
        self.answered_askings.shift_remove(pane_id);
        self.reading.shift_remove(pane_id);
    }

    /// Starts a tick: reconciles unlisted/changed/owned panes and selects candidate panes for reading.
    pub fn begin_tick<R, FReads, FOwned, FChanged>(
        &mut self,
        roster: &R,
        reads: FReads,
        owned: FOwned,
        only: Option<&IndexSet<String>>,
        on_change: &mut FChanged,
    ) -> TickPlan
    where
        R: Roster + ?Sized,
        FReads: Fn(&HerdrPane) -> bool,
        FOwned: Fn(&str) -> bool,
        FChanged: FnMut(&str, bool),
    {
        let panes = roster.all();
        let listed: IndexSet<&str> = panes.iter().map(|p| p.pane_id.as_str()).collect();

        let unlisted_waits: Vec<String> = self
            .waits
            .keys()
            .filter(|id| !listed.contains(id.as_str()))
            .cloned()
            .collect();
        for pane_id in unlisted_waits {
            self.forget(&pane_id);
        }

        let unlisted_answered: Vec<String> = self
            .answered_askings
            .keys()
            .filter(|id| !listed.contains(id.as_str()))
            .cloned()
            .collect();
        for pane_id in unlisted_answered {
            self.answered_askings.shift_remove(&pane_id);
        }

        for pane in &panes {
            let pane_lifetime = roster.lifetime(&pane.pane_id);
            let asker = asker_of(pane);
            let is_owned = owned(&pane.pane_id);

            if let Some(remembered) = self.answered_askings.get(&pane.pane_id) {
                if asker.is_none() || is_owned || remembered.lifetime != pane_lifetime {
                    self.answered_askings.shift_remove(&pane.pane_id);
                }
            }

            let action = if let Some(wait) = self.waits.get(&pane.pane_id) {
                match &asker {
                    None => Some(true),
                    Some(a)
                        if is_owned
                            || !same_asker(&wait.asker, a)
                            || wait.lifetime != pane_lifetime =>
                    {
                        Some(true)
                    }
                    Some(_) if wait.asker.session.is_none() => Some(false),
                    _ => None,
                }
            } else {
                None
            };

            match action {
                Some(true) => self.end(&pane.pane_id, on_change),
                Some(false) => {
                    if let (Some(wait), Some(a)) = (self.waits.get_mut(&pane.pane_id), asker) {
                        wait.asker = a;
                    }
                }
                None => {}
            }
        }

        let mut candidates = Vec::new();
        for pane in &panes {
            if let Some(asker) = asker_of(pane) {
                let in_only = only.is_none_or(|set| set.contains(&pane.pane_id));
                if !owned(&pane.pane_id)
                    && in_only
                    && (self.waits.contains_key(&pane.pane_id) || reads(pane))
                {
                    candidates.push(Picked {
                        lifetime: roster.lifetime(&pane.pane_id),
                        pane: pane.clone(),
                        asker,
                    });
                }
            }
        }

        for candidate in &candidates {
            self.reading.insert(candidate.pane.pane_id.clone());
        }

        TickPlan {
            panes,
            candidates,
            cursor: 0,
        }
    }

    fn still<R, FOwned>(&self, candidate: &Picked, roster: &R, owned: &FOwned) -> bool
    where
        R: Roster + ?Sized,
        FOwned: Fn(&str) -> bool,
    {
        let pane_id = candidate.pane.pane_id.as_str();
        let current = roster.pane(pane_id);
        let runs = current.as_ref().and_then(asker_of);
        self.reading.contains(pane_id)
            && roster.lifetime(pane_id) == candidate.lifetime
            && runs
                .as_ref()
                .is_some_and(|r| same_asker(&candidate.asker, r))
            && !owned(pane_id)
    }

    /// Advances to the next batch of up to `READS_AT_ONCE` reads, incrementing `self.reads` for each active read.
    pub fn next_batch<R, FOwned>(
        &mut self,
        plan: &mut TickPlan,
        roster: &R,
        owned: FOwned,
    ) -> Option<InFlightBatch>
    where
        R: Roster + ?Sized,
        FOwned: Fn(&str) -> bool,
    {
        if plan.cursor >= plan.candidates.len() {
            return None;
        }
        let end = (plan.cursor + READS_AT_ONCE).min(plan.candidates.len());
        let picked = plan.candidates[plan.cursor..end].to_vec();
        plan.cursor = end;

        let mut batch = Vec::new();
        for candidate in &picked {
            if self.still(candidate, roster, &owned) {
                self.reads += 1;
                batch.push((candidate.clone(), self.reads));
            }
        }
        Some(InFlightBatch { picked, batch })
    }

    /// Settles a completed batch of reads, re-checking `still` for each pane and clearing `reading`.
    pub fn finish_batch<R, FOwned, FChanged>(
        &mut self,
        in_flight: InFlightBatch,
        results: Vec<CardRead>,
        roster: &R,
        owned: FOwned,
        on_change: &mut FChanged,
    ) where
        R: Roster + ?Sized,
        FOwned: Fn(&str) -> bool,
        FChanged: FnMut(&str, bool),
    {
        for ((candidate, read_started), read) in in_flight.batch.into_iter().zip(results) {
            if self.still(&candidate, roster, &owned) {
                self.settle(candidate, read, read_started, on_change);
            }
        }
        for candidate in in_flight.picked {
            self.reading.shift_remove(&candidate.pane.pane_id);
        }
    }

    /// Synchronous convenience wrapper running a complete tick end-to-end.
    pub fn tick<R, FReads, FOwned, FRead, FChanged>(
        &mut self,
        roster: &R,
        reads: FReads,
        owned: FOwned,
        only: Option<&IndexSet<String>>,
        mut read_fn: FRead,
        mut on_change: FChanged,
    ) where
        R: Roster + ?Sized,
        FReads: Fn(&HerdrPane) -> bool,
        FOwned: Fn(&str) -> bool,
        FRead: FnMut(&HerdrPane, &[HerdrPane]) -> CardRead,
        FChanged: FnMut(&str, bool),
    {
        let mut plan = self.begin_tick(roster, reads, &owned, only, &mut on_change);
        while let Some(batch) = self.next_batch(&mut plan, roster, &owned) {
            let results: Vec<CardRead> = batch
                .panes_to_read()
                .into_iter()
                .map(|pane| read_fn(pane, plan.panes()))
                .collect();
            self.finish_batch(batch, results, roster, &owned, &mut on_change);
        }
    }

    fn settle<FChanged>(
        &mut self,
        picked: Picked,
        read: CardRead,
        read_started: u64,
        on_change: &mut FChanged,
    ) where
        FChanged: FnMut(&str, bool),
    {
        let pane_id = picked.pane.pane_id;
        let asker = picked.asker;
        let lifetime = picked.lifetime;

        let remembered = self.answered_askings.get(&pane_id).cloned();
        if let Some(ref rem) = remembered {
            if rem.lifetime != lifetime {
                self.answered_askings.shift_remove(&pane_id);
            }
        }

        let matched_remembered = match (&remembered, &read) {
            (Some(rem), CardRead::Found(found)) => {
                rem.lifetime == lifetime && found.asking.as_deref() == Some(rem.asking.as_str())
            }
            _ => false,
        };

        match read {
            CardRead::Unknown => {
                let should_end = if let Some(wait) = self.waits.get_mut(&pane_id) {
                    wait.failed += 1;
                    wait.failed >= FAILED_READS_END
                } else {
                    false
                };
                if should_end {
                    self.end(&pane_id, on_change);
                }
            }
            CardRead::None => {
                if let Some(ref rem) = remembered {
                    if read_started > rem.at_read {
                        self.answered_askings.shift_remove(&pane_id);
                    }
                }
                if !self.waits.contains_key(&pane_id) {
                    return;
                }
                let answered_at = self.answered.get(&pane_id).copied();
                let should_end = if let Some(wait) = self.waits.get_mut(&pane_id) {
                    wait.failed = 0;
                    if answered_at.is_some_and(|at| read_started > at) {
                        true
                    } else {
                        wait.empty += 1;
                        wait.empty >= EMPTY_READS_END
                    }
                } else {
                    false
                };
                if should_end {
                    self.end(&pane_id, on_change);
                }
            }
            CardRead::Found(found) => {
                if matched_remembered {
                    let same_id = self.waits.get(&pane_id).is_some_and(|w| w.id == found.id);
                    if same_id {
                        if let Some(wait) = self.waits.get_mut(&pane_id) {
                            wait.empty = 0;
                            wait.failed = 0;
                        }
                        return;
                    }
                    if self.waits.contains_key(&pane_id) {
                        self.end(&pane_id, on_change);
                    }
                    return;
                }

                if let Some(ref rem) = remembered {
                    if read_started > rem.at_read {
                        self.answered_askings.shift_remove(&pane_id);
                    }
                }

                let is_answered = self.answered.contains_key(&pane_id);
                let same_asking = self.waits.get(&pane_id).is_some_and(|wait| {
                    wait.id == found.id
                        && !(is_answered
                            && wait.asking.is_some()
                            && found.asking.is_some()
                            && wait.asking != found.asking)
                });
                if same_asking {
                    if let Some(wait) = self.waits.get_mut(&pane_id) {
                        if !is_answered && found.asking.is_some() {
                            wait.asking = found.asking;
                        }
                        wait.empty = 0;
                        wait.failed = 0;
                    }
                    return;
                }

                if self.waits.contains_key(&pane_id) {
                    self.end(&pane_id, on_change);
                }
                self.generations += 1;
                self.waits.insert(
                    pane_id.clone(),
                    Wait {
                        kind: found.kind,
                        id: found.id,
                        asking: found.asking,
                        generation: self.generations,
                        lifetime,
                        asker,
                        empty: 0,
                        failed: 0,
                    },
                );
                on_change(&pane_id, true);
            }
        }
    }

    fn end<FChanged>(&mut self, pane_id: &str, on_change: &mut FChanged)
    where
        FChanged: FnMut(&str, bool),
    {
        self.waits.shift_remove(pane_id);
        self.answered.shift_remove(pane_id);
        on_change(pane_id, false);
    }

    /// What a status shows as while its pane waits on a card: blocked, unless the agent said so itself.
    pub fn status(&self, pane_id: &str, reported: &AgentStatus) -> AgentStatus {
        if self.waits.contains_key(pane_id) && *reported != AgentStatus::Blocked {
            AgentStatus::Blocked
        } else {
            reported.clone()
        }
    }

    /// A snapshot with each waiting pane blocked, its card's kind where the agent's own report gives none.
    pub fn apply(&self, raw: &SessionSnapshot) -> SessionSnapshot {
        self.with_cards(raw)
    }

    /// Like `apply`, then runs an optional sidebar transform on the resulting snapshot.
    pub fn apply_with_sidebar(
        &self,
        raw: &SessionSnapshot,
        sidebar: impl FnOnce(SessionSnapshot) -> SessionSnapshot,
    ) -> SessionSnapshot {
        sidebar(self.with_cards(raw))
    }

    fn with_cards(&self, snapshot: &SessionSnapshot) -> SessionSnapshot {
        if self.waits.is_empty() {
            return snapshot.clone();
        }
        let panes = snapshot
            .panes
            .iter()
            .map(|pane| {
                if let Some(wait) = self.waits.get(&pane.pane_id) {
                    if pane.agent_status != AgentStatus::Blocked {
                        let mut updated = pane.clone();
                        updated.agent_status = AgentStatus::Blocked;
                        if let Some(kind) = wait.kind {
                            updated.agent_kind = Some(kind.as_str().to_string());
                        }
                        return updated;
                    }
                }
                pane.clone()
            })
            .collect();
        let agents = snapshot
            .agents
            .iter()
            .map(|agent| {
                if self.waits.contains_key(&agent.pane_id)
                    && agent.agent_status != AgentStatus::Blocked
                {
                    let mut updated = agent.clone();
                    updated.agent_status = AgentStatus::Blocked;
                    updated
                } else {
                    agent.clone()
                }
            })
            .collect();
        SessionSnapshot { panes, agents }
    }
}
