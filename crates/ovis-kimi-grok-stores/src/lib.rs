#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Ovis `v0.5.16` Kimi/Grok session stores, SQLite read-only snapshot reader,
//! and 9-engine conversation turn extractor.
//!
//! # Minimal Example
//!
//! ```
//! use ovis_kimi_grok_stores::grok_store::is_grok_executable;
//! use ovis_kimi_grok_stores::kimi::parse_kimi_transcript;
//! use ovis_kimi_grok_stores::transcript_turns::{PromptChain, StreamSource, turn_starts, turn_starts_for_source};
//!
//! let wire = concat!(
//!     r#"{"type":"context.append_message","message":{"role":"user","content":"Hello"}}"#, "\n",
//!     r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"Hi!"}},"time":1793439031000}"#, "\n"
//! );
//! let turns = parse_kimi_transcript(wire);
//! assert_eq!(turns.len(), 2);
//! assert_eq!(turns[0].role, "user");
//! assert_eq!(turns[1].role, "assistant");
//!
//! let mut chain = PromptChain::default();
//! let starts = turn_starts(wire.as_bytes(), StreamSource::KimiTranscript, &mut chain, None);
//! assert_eq!(starts, vec![0]);
//! assert!(turn_starts_for_source(wire.as_bytes(), "copilot-transcript", &mut chain, None).is_err());
//! assert!(is_grok_executable("/usr/local/bin/grok-1.0.52-linux-x86_64"));
//! ```

pub mod error;
pub mod grok_store;
pub mod kimi;
mod md5;
mod proc_fs;
pub mod sqlite_snapshot;
pub mod transcript_turns;

pub use error::StoreError;
pub use ovis_grok_omp_acp_readers::SupportedEngine;
pub use transcript_turns::{StreamSource, TurnOpen};
