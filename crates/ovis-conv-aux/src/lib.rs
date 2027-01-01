#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

pub mod command_data_send;
pub mod completion;
pub mod conversation_metadata;
pub mod conversation_monitor;
pub mod conversation_search;
pub mod error;
pub mod finishes;
pub mod pane_context;
pub mod pane_model;
pub mod record_cards;
pub mod skill_invocations;

pub use error::{ConvAuxError, Result};
