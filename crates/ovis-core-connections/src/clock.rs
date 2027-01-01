//! Injectable deterministic clock abstraction for timers, backoffs, and deadlines.

use std::sync::atomic::{AtomicI64, Ordering};

/// Injectable monotonic/wall millisecond clock.
pub trait Clock {
    /// Current timestamp in milliseconds.
    fn now_ms(&self) -> i64;
}

/// Deterministic in-memory clock controlled explicitly by callers and tests.
#[derive(Debug, Default)]
pub struct ManualClock {
    now: AtomicI64,
}

impl ManualClock {
    /// Creates a new manual clock initialized to `start_ms`.
    #[must_use]
    pub const fn new(start_ms: i64) -> Self {
        Self {
            now: AtomicI64::new(start_ms),
        }
    }

    /// Sets the current clock timestamp to `now_ms`.
    pub fn set(&self, now_ms: i64) {
        self.now.store(now_ms, Ordering::SeqCst);
    }

    /// Advances the clock by `delta_ms` and returns the new timestamp.
    pub fn advance(&self, delta_ms: i64) -> i64 {
        self.now.fetch_add(delta_ms, Ordering::SeqCst) + delta_ms
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}
