#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod claude;
mod claude_approval;
pub mod claude_model_switch;
pub mod codex;
pub mod fallback;
pub mod interaction_plan;
pub mod pi_ask_tabs;
pub mod shared;
pub mod trust;

pub use claude::without_claude_side_panel;
pub use shared::{
    DialogReader, DialogReaderKind, InteractivePrompt, ParsedPrompt, ReaderContext, clean_line,
    strip_ansi,
};
