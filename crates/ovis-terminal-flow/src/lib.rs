#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod attach_batch;
pub mod attach_output;
pub mod attach_session;
pub mod output_window;

/// Overloaded output stops this connection; automatic replay could conceal lost ANSI state.
pub const OUTPUT_STALLED_CLOSE_CODE: u16 = 4008;

/// Lines a herdr-core attach replays first and xterm keeps for its pane (`ServerFeature` `terminal-history`).
pub const TERMINAL_HISTORY_LINES: usize = 2000;
