//! Public terminal read/write facade shared with `codinghub-lifecycle` (`C1419`).
//!
//! Exposes the real implementations of `hc` (`scripts/hc.mjs`), `input::lib`
//! (`scripts/input/lib.mjs`), `input::herdr` (`scripts/input/herdr.mjs`),
//! `input_row` (`scripts/input-row.mjs`), and `pty_lock` (`scripts/pty-lock.mjs`)
//! once `m1b` lands. Zero empty-stub wrappers.

pub use crate::hc;
pub use crate::input;
pub use crate::input_row;
pub use crate::pty_lock;
