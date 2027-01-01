#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod file_pool;
pub mod fs_json;
pub mod transcript_reader;
pub mod user_home;
