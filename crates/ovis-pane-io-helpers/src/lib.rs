#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod collector;
pub mod http;
pub mod js_blank;
pub mod mirror;
pub mod paste;
pub mod types;
