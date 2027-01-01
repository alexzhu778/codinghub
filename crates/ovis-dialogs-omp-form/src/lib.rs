#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod ask_questions;
pub use ovis_dialogs_core as core_compat;
pub mod js_blank;
pub mod markdown;
pub mod omp_ask;
pub mod omp_form;
pub mod omp_form_html;
