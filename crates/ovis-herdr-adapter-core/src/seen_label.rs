//! Full port of `server/herdr-core/seen-label.ts` (`SeenMarker`).
//!
//! Keeps `herdr.seen` synchronized across Herdr clients so a turn read in Ovis is also marked read
//! in the Herdr app, and supports explicit "Mark unread" (`unread`).

use std::collections::HashMap;

use indexmap::IndexMap;
use ovis_herdr_layout::snapshot::{seen_turn_of, SEEN_LABEL};
use ovis_herdr_layout::types::HcTerminal;

use crate::error::HcError;

/// Minimal `hc` RPC surface required by [`SeenMarker`].
pub trait SeenHcClient {
    /// Calls `terminal.get` for `terminal`.
    fn terminal_get(&self, terminal: &str) -> Result<HcTerminal, HcError>;

    /// Calls `terminal.label` for `terminal` with `labels`.
    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError>;
}

/// Tracks the highest turn known to be read per terminal and updates `herdr.seen` labels.
#[derive(Debug, Default, Clone)]
pub struct SeenMarker {
    /// Highest turn each terminal is known to be read at (`None` corresponds to `-1` in TS).
    read: HashMap<String, u64>,
}

impl SeenMarker {
    /// Creates an empty [`SeenMarker`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            read: HashMap::new(),
        }
    }

    /// Returns the highest turn recorded as read for `address`, if any.
    #[must_use]
    pub fn known_read(&self, address: &str) -> Option<u64> {
        self.read.get(address).copied()
    }

    /// Records a terminal's turn and labels reported by the core.
    ///
    /// A `herdr.seen` label past `turn` only marks `turn` as read, never a later turn.
    pub fn observe(&mut self, address: &str, turn: u64, labels: Option<&IndexMap<String, String>>) {
        if let Some(seen) = seen_turn_of(labels) {
            self.raise(address, seen.min(turn));
        }
    }

    /// Marks `address` as read up to `min(record.turn ?? 0, looked ?? ∞)`.
    ///
    /// When `again` is `false`, skips writing if `turn` is not strictly greater than the already
    /// known read turn. Never lowers `herdr.seen`.
    pub fn mark<H: SeenHcClient + ?Sized>(
        &mut self,
        hc: &H,
        address: &str,
        again: bool,
        looked: Option<u64>,
    ) -> Result<bool, HcError> {
        let asked = self.read.get(address).copied();
        let record = hc.terminal_get(address)?;
        self.finish_mark(hc, address, asked, &record, again, looked)
    }

    /// Completes a `mark` operation given a pre-fetched `record` and the `asked` watermark captured
    /// before `terminal.get` was dispatched.
    ///
    /// Useful for callers or tests that simulate concurrent `observe` calls arriving while
    /// `terminal.get` is in flight.
    pub fn finish_mark<H: SeenHcClient + ?Sized>(
        &mut self,
        hc: &H,
        address: &str,
        asked: Option<u64>,
        record: &HcTerminal,
        again: bool,
        looked: Option<u64>,
    ) -> Result<bool, HcError> {
        if record.state != "live" {
            return Ok(false);
        }
        let record_turn = record.turn.unwrap_or(0);
        let turn = match looked {
            Some(l) => record_turn.min(l),
            None => record_turn,
        };
        let read = self.read.get(address).copied();
        // A read past this turn observed while `terminal.get` was in flight is newer than the reply:
        // the label left by that read stands, even when `again` is true.
        if gt_opt(read, asked) && read.is_some_and(|r| r > turn) {
            return Ok(false);
        }
        if !again && read.is_some_and(|r| turn <= r) {
            return Ok(false);
        }
        let seen = seen_turn_of(record.labels.as_ref());
        let wrote = if seen.is_none_or(|s| s < turn) {
            let mut labels = IndexMap::new();
            labels.insert(SEEN_LABEL.to_owned(), turn.to_string());
            hc.terminal_label(address, &labels)?;
            true
        } else {
            false
        };
        self.raise(address, turn);
        Ok(wrote)
    }

    /// Marks `address` unread by setting `herdr.seen` to `turn - 1`.
    ///
    /// Does nothing if the terminal is not `live`, is at turn `0`, or already has `herdr.seen < turn`.
    pub fn unread<H: SeenHcClient + ?Sized>(
        &mut self,
        hc: &H,
        address: &str,
    ) -> Result<bool, HcError> {
        let record = hc.terminal_get(address)?;
        let turn = record.turn.unwrap_or(0);
        let seen = seen_turn_of(record.labels.as_ref());
        if record.state != "live" || turn == 0 || seen.is_some_and(|s| s < turn) {
            return Ok(false);
        }
        let mut labels = IndexMap::new();
        labels.insert(SEEN_LABEL.to_owned(), (turn - 1).to_string());
        hc.terminal_label(address, &labels)?;
        Ok(true)
    }

    fn raise(&mut self, address: &str, turn: u64) {
        let current = self.read.get(address).copied();
        if current.is_none_or(|c| turn > c) {
            self.read.insert(address.to_owned(), turn);
        }
    }
}

/// Compares two optional watermarks where `None` represents `-1` (strictly less than `Some(0)`).
fn gt_opt(lhs: Option<u64>, rhs: Option<u64>) -> bool {
    match (lhs, rhs) {
        (Some(a), Some(b)) => a > b,
        (Some(_), None) => true,
        (None, _) => false,
    }
}
