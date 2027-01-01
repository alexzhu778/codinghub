use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::messages::AcpApproval;

pub const ANSWER_TIMEOUT_MS: i64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnswerOutcome {
    Won,
    Lost,
    Gone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AnswerHandle(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerStart {
    Immediate(AnswerOutcome),
    Pending(AnswerHandle),
}

struct Reservation {
    handle: AnswerHandle,
    option_id: Option<String>,
    by: Option<String>,
    deadline_ms: i64,
}

/// Pure state-machine port of `KeeperAnswers` in `server/acp/answers.ts`.
///
/// Time is supplied externally via `now_ms` and `tick(now_ms)`.
#[derive(Default)]
pub struct KeeperAnswers {
    resolved: HashSet<String>,
    reservations: IndexMap<String, Reservation>,
    outcomes: HashMap<AnswerHandle, AnswerOutcome>,
    next_handle: u64,
}

impl KeeperAnswers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn answer(
        &mut self,
        id: &str,
        option_id: &str,
        asked: Option<&AcpApproval>,
        now_ms: i64,
        on_send: impl FnOnce(&AcpApproval, &mut Option<String>),
    ) -> AnswerStart {
        let valid_option =
            asked.is_some_and(|approval| approval.options.iter().any(|o| o.option_id == option_id));
        if !valid_option {
            return AnswerStart::Immediate(if self.resolved.contains(id) {
                AnswerOutcome::Lost
            } else {
                AnswerOutcome::Gone
            });
        }
        let Some(asked_ref) = asked else {
            return AnswerStart::Immediate(AnswerOutcome::Gone);
        };
        self.reserve(id, Some(option_id), now_ms, |by| on_send(asked_ref, by))
    }

    pub fn reserve(
        &mut self,
        id: &str,
        option_id: Option<&str>,
        now_ms: i64,
        on_send: impl FnOnce(&mut Option<String>),
    ) -> AnswerStart {
        if self.resolved.contains(id) || self.reservations.contains_key(id) {
            return AnswerStart::Immediate(AnswerOutcome::Lost);
        }
        let handle = AnswerHandle(self.next_handle);
        self.next_handle = self.next_handle.wrapping_add(1);
        let mut by = None;
        on_send(&mut by);
        self.reservations.insert(
            id.to_owned(),
            Reservation {
                handle,
                option_id: option_id.map(ToOwned::to_owned),
                by,
                deadline_ms: now_ms.saturating_add(ANSWER_TIMEOUT_MS),
            },
        );
        AnswerStart::Pending(handle)
    }

    /// Simulates a subscription callback re-dispatching `send` while `reservation.by` is still `None`.
    pub fn redispatch(&mut self, id: &str, on_send: impl FnOnce(&mut Option<String>)) -> bool {
        let Some(reservation) = self.reservations.get_mut(id) else {
            return false;
        };
        if reservation.by.is_none() {
            on_send(&mut reservation.by);
            true
        } else {
            false
        }
    }

    pub fn acknowledge(&mut self, id: &str, by: Option<&str>, option_id: Option<&str>) {
        let won = self.reservations.get(id).is_some_and(|waiting| {
            by.is_some() && waiting.by.as_deref() == by && waiting.option_id.as_deref() == option_id
        });
        self.resolved.insert(id.to_owned());
        self.settle(
            id,
            if won {
                AnswerOutcome::Won
            } else {
                AnswerOutcome::Lost
            },
        );
    }

    /// `answering`: the keeper dropped it because another client's answer is on its way to the agent.
    pub fn dropped(&mut self, id: &str, by: Option<&str>, answering: bool) {
        let matches = by.is_some()
            && self
                .reservations
                .get(id)
                .is_some_and(|r| r.by.as_deref() == by);
        if matches {
            let outcome = if self.resolved.contains(id) || answering {
                AnswerOutcome::Lost
            } else {
                AnswerOutcome::Gone
            };
            self.settle(id, outcome);
        }
    }

    pub fn settle(&mut self, id: &str, outcome: AnswerOutcome) {
        if let Some(waiting) = self.reservations.shift_remove(id) {
            self.outcomes.insert(waiting.handle, outcome);
        }
    }

    pub fn tick(&mut self, now_ms: i64) {
        let expired: Vec<String> = self
            .reservations
            .iter()
            .filter_map(|(id, r)| {
                if r.deadline_ms <= now_ms {
                    Some(id.clone())
                } else {
                    None
                }
            })
            .collect();
        for id in expired {
            self.settle(&id, AnswerOutcome::Gone);
        }
    }

    pub fn close(&mut self) {
        let ids: Vec<String> = self.reservations.keys().cloned().collect();
        for id in ids {
            self.settle(&id, AnswerOutcome::Gone);
        }
    }

    pub fn outcome(&self, handle: AnswerHandle) -> Option<AnswerOutcome> {
        self.outcomes.get(&handle).copied()
    }

    pub fn pending_count(&self) -> usize {
        self.reservations.len()
    }

    pub fn is_resolved(&self, id: &str) -> bool {
        self.resolved.contains(id)
    }
}
