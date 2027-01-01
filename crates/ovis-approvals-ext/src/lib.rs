#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod codex_models;
pub mod codex_status;
pub mod extension;
pub mod js_blank;
pub mod omp;
pub mod pi;
pub mod types;
