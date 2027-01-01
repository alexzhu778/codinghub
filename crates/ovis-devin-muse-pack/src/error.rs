//! Strong typed errors for Devin and Muse transcript readers, session resolvers, and stores.

use ovis_conversation_and_ledgers::conversation_shared::ConversationUnavailable;
use thiserror::Error;

/// Error returned by Devin conversation reading (`server/devin.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DevinError {
    /// The Devin conversation history changed or cursor no longer matches.
    #[error("Devin history changed")]
    HistoryChanged,
    /// The Devin history store or session is unavailable or exceeded safety limits.
    #[error("Devin history is unavailable")]
    HistoryUnavailable,
}

/// Low-level error returned by an injectable [`crate::devin::DevinStore`] implementation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DevinStoreError {
    /// The backing store could not be opened or read.
    #[error("Devin store unavailable: {0}")]
    Unavailable(String),
}

/// Error returned by [`crate::devin_session::devin_lock_proof`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DevinLockError {
    /// No lock could be observed (older Devin, symlinked store, no ACP child, or no lock held yet).
    /// Callers may fall back to an explicitly named session.
    #[error("{0}")]
    Missing(Box<ConversationUnavailable>),
    /// A contradicting or invalid lock/process state was observed; callers must refuse.
    #[error("{0}")]
    Unavailable(Box<ConversationUnavailable>),
}

impl DevinLockError {
    #[must_use]
    pub fn missing() -> Self {
        Self::Missing(Box::new(ConversationUnavailable::new(
            "no_session_id",
            None,
            None,
            None,
        )))
    }

    #[must_use]
    pub fn unavailable() -> Self {
        Self::Unavailable(Box::new(ConversationUnavailable::new(
            "no_session_id",
            None,
            None,
            None,
        )))
    }

    #[must_use]
    pub const fn is_missing(&self) -> bool {
        matches!(self, Self::Missing(_))
    }
}

/// Error returned when a Muse session log is in an unknown or corrupt shape (`server/muse.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("Muse log is in a shape the reader does not know")]
pub struct MuseUnavailable;

/// Error returned when a held Muse session log exists but cannot be read (`server/muse-store.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("Muse session log is unreadable")]
pub struct MuseLogUnreadable;
