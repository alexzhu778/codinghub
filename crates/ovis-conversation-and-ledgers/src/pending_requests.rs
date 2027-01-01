//! Port of `ovis/server/pending-requests.ts`.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_PENDING_LIMIT: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingInputErrorCode {
    InvalidSubmitId,
    RetiredSubmitId,
    PendingLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct PendingInputError {
    pub code: PendingInputErrorCode,
    pub message: String,
}

impl PendingInputError {
    #[must_use]
    pub fn invalid_submit_id() -> Self {
        Self {
            code: PendingInputErrorCode::InvalidSubmitId,
            message: "This submit id already belongs to another message".to_string(),
        }
    }

    #[must_use]
    pub fn retired_submit_id() -> Self {
        Self {
            code: PendingInputErrorCode::RetiredSubmitId,
            message: "This submit id is older than the retained receipt history; use a new id"
                .to_string(),
        }
    }

    #[must_use]
    pub fn pending_limit() -> Self {
        Self {
            code: PendingInputErrorCode::PendingLimit,
            message: "Too many pending-message requests are still active on this connection"
                .to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryState<T, E = String> {
    Pending,
    Resolved(T),
    Rejected(E),
}

impl<T, E> EntryState<T, E> {
    #[must_use]
    pub const fn is_resolved(&self) -> bool {
        !matches!(self, Self::Pending)
    }

    #[must_use]
    pub const fn value(&self) -> Option<&T> {
        match self {
            Self::Resolved(v) => Some(v),
            Self::Pending | Self::Rejected(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginOutcome {
    Started,
    Existing,
}

struct Entry<T, E> {
    fingerprint: String,
    state: EntryState<T, E>,
}

/// Bounded idempotency receipt book; retired IDs cannot execute again after eviction.
pub struct PendingRequestBook<T, E = String> {
    entries: IndexMap<i64, Entry<T, E>>,
    retired_through: i64,
    pinned: Box<dyn Fn(&T) -> bool>,
    limit: usize,
}

impl<T, E> Default for PendingRequestBook<T, E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, E> PendingRequestBook<T, E> {
    #[must_use]
    pub fn new() -> Self {
        Self::with_options(|_| false, DEFAULT_PENDING_LIMIT)
    }

    #[must_use]
    pub fn with_options(pinned: impl Fn(&T) -> bool + 'static, limit: usize) -> Self {
        Self {
            entries: IndexMap::new(),
            retired_through: -1,
            pinned: Box::new(pinned),
            limit,
        }
    }

    #[must_use]
    pub fn size(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn has(&self, id: i64) -> bool {
        self.entries.contains_key(&id)
    }

    #[must_use]
    pub const fn retired_through(&self) -> i64 {
        self.retired_through
    }

    /// Looks up an existing receipt for `(id, fingerprint)`, returning an error if `id` belongs
    /// to a different fingerprint or has already been retired.
    pub fn get(
        &self,
        id: i64,
        fingerprint: &str,
    ) -> Result<Option<&EntryState<T, E>>, PendingInputError> {
        if let Some(existing) = self.entries.get(&id) {
            if existing.fingerprint != fingerprint {
                return Err(PendingInputError::invalid_submit_id());
            }
            return Ok(Some(&existing.state));
        }
        if id <= self.retired_through {
            return Err(PendingInputError::retired_submit_id());
        }
        Ok(None)
    }

    /// Begins a new request for `(id, fingerprint)` if not already present, evicting resolved
    /// unpinned receipts in insertion order when at capacity.
    pub fn begin(
        &mut self,
        id: i64,
        fingerprint: impl Into<String>,
    ) -> Result<BeginOutcome, PendingInputError> {
        let fingerprint = fingerprint.into();
        if self.get(id, &fingerprint)?.is_some() {
            return Ok(BeginOutcome::Existing);
        }

        let mut to_evict: Vec<i64> = Vec::new();
        let mut remaining = self.entries.len();
        for (&known, entry) in &self.entries {
            if remaining < self.limit {
                break;
            }
            let is_pinned = entry.state.value().is_some_and(|v| (self.pinned)(v));
            if !entry.state.is_resolved() || is_pinned {
                continue;
            }
            to_evict.push(known);
            remaining -= 1;
        }
        for known in to_evict {
            self.entries.shift_remove(&known);
            if known > self.retired_through {
                self.retired_through = known;
            }
        }

        if self.entries.len() >= self.limit {
            return Err(PendingInputError::pending_limit());
        }

        self.entries.insert(
            id,
            Entry {
                fingerprint,
                state: EntryState::Pending,
            },
        );
        Ok(BeginOutcome::Started)
    }

    /// Marks an in-flight entry as resolved with a value.
    pub fn resolve_ok(&mut self, id: i64, value: T) -> bool {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.state = EntryState::Resolved(value);
            true
        } else {
            false
        }
    }

    /// Marks an in-flight entry as rejected with an error.
    pub fn resolve_err(&mut self, id: i64, error: E) -> bool {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.state = EntryState::Rejected(error);
            true
        } else {
            false
        }
    }

    /// Synchronous convenience wrapper matching `PendingRequestBook.run`: deduplicates by
    /// `(id, fingerprint)` and runs `task` only when a new entry is started.
    pub fn run<F>(
        &mut self,
        id: i64,
        fingerprint: impl Into<String>,
        task: F,
    ) -> Result<&EntryState<T, E>, PendingInputError>
    where
        F: FnOnce() -> Result<T, E>,
    {
        match self.begin(id, fingerprint)? {
            BeginOutcome::Existing => {}
            BeginOutcome::Started => match task() {
                Ok(val) => {
                    self.resolve_ok(id, val);
                }
                Err(err) => {
                    self.resolve_err(id, err);
                }
            },
        }
        match self.entries.get(&id) {
            Some(entry) => Ok(&entry.state),
            None => Err(PendingInputError::pending_limit()),
        }
    }
}
