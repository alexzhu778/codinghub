#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub use ovis_dialogs_core as core_compat;
pub mod js_blank;
pub mod omp;
pub mod omp_input;
