//! Mail delivery channels (`scripts/mail/channels/*.mjs`).
//!
//! - `m1c`: [`claude_socket`], [`claude_stop_hook`], [`codex_app_server`], [`opencode_http`].
//! - `m1d`: [`editor`], [`ext_inbox`], [`opencode_plugin`], [`watch`], [`pty`].

pub mod claude_socket;
pub mod claude_stop_hook;
pub mod codex_app_server;
pub mod editor;
pub mod ext_inbox;
pub mod opencode_http;
pub mod opencode_plugin;
pub mod pty;
pub mod watch;
