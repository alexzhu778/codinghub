//! CodingHub short-lived pure-Rust command line (`codinghub`).
//!
//! Multi-call binary: `codinghub` / `chub` run the main CLI,
//! `codinghub-auth` enters the auth subcommand directly. Local commands
//! (help/version/lang/mcp/auth/health-probe/claude-statusline and D-091
//! plugin forwarding) work entirely offline; everything else forwards to
//! the core over UDS NDJSON using the frozen `codinghub-rpc-types`
//! contract. No async runtime: `std::os::unix::net::UnixStream` only.

pub mod auth;
pub mod claude_hooks;
pub mod codex_helpers;
pub mod format;
pub mod gen_engines;
pub mod health;
pub mod help;
pub mod lang;
pub mod locales;
pub mod mcp;
pub mod parse;
pub mod plugin;
pub mod rpc_client;
pub mod run;
pub mod scaffold;
pub mod util;
pub mod watch_once;

pub use codinghub_rpc_types::CORE_PROTOCOL_VERSION;

/// Returns this crate's name (kept from the M0a shell).
pub fn crate_name() -> &'static str {
    "codinghub-cli"
}
