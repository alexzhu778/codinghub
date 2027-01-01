//! CodingHub mail office (`crates/codinghub-mail`).
//!
//! 1:1 file-and-function skeleton matching the JS mail subsystem (`C1422`):
//!
//! - Shared contracts:
//!   - [`config`] — typed `scripts/engines.json` `mail` section parameters.
//!   - [`channel`] — unified channel entry (`MailChannel`), context, and outcome.
//!   - [`terminal`] — public terminal read/write facade (reused by `codinghub-lifecycle` / `C1419`).
//! - `m1a`: [`protocol`], [`send`], [`mail`], [`mail_admin`], [`core_send`], [`idempotency`].
//! - `m1b`: [`hc`], [`input`], [`input_row`], [`pty_lock`], [`steps::screen`], [`steps::stash`], [`steps::lock`], [`steps::slash_probe`].
//! - `m1c`: [`channels::claude_socket`], [`channels::claude_stop_hook`], [`channels::codex_app_server`], [`channels::opencode_http`].
//! - `m1d`: [`channels::editor`], [`channels::ext_inbox`], [`channels::opencode_plugin`], [`channels::watch`], [`channels::pty`].
//! - `m1e`: [`constants`], [`flow`], [`courier`], [`steps::identity`], [`steps::dispatch`], [`steps::confirm`].

// Shared interfaces
pub mod channel;
pub mod config;
pub mod terminal;

// m1a
pub mod core_send;
pub mod idempotency;
pub mod mail;
pub mod mail_admin;
pub mod protocol;
pub mod send;

// m1b
pub mod hc;
pub mod input;
pub mod input_row;
pub mod pty_lock;

// m1e
pub mod constants;
pub mod courier;
pub mod flow;

// steps (m1b + m1e) and channels (m1c + m1d)
pub mod channels;
pub mod steps;

pub use channel::{
    ChannelContext, ChannelMeta, ChannelOutcome, ChannelParamSpec, ChannelProbe, HcHook,
    MailChannel, ParamType, PayloadKind,
};
pub use config::{
    ChannelParamsMap, EngineMailConfig, load_engine_mail_config, load_raw_engines_mail_map,
};
