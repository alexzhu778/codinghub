//! CodingHub shared project library (`crates/codinghub-project`, Stage 185
//! C1427 erratum 21): the common core downstream crates (mail, lifecycle,
//! subcli integration) build on, extracted from the old JS toolbox scripts
//! and from `codinghub-scaffold`:
//!
//! - [`roster`] — `scripts/roster.mjs` core (moved whole from
//!   `codinghub-scaffold::roster`; scaffold re-exports this module).
//! - [`test_guard`] — `scripts/test-guard.mjs` (all 15 JS exports, plus the
//!   explicit-env `*_with_env` cores; the scaffold-era roster signatures
//!   are compatibility shells delegating here).
//! - [`system_prompts`] — `scripts/system-prompts.mjs` (all 31 specs,
//!   `system-prompts.md` mtime hot-reload, combo rendering).
//! - [`rotate_overlimit`] — `scripts/rotate-overlimit.mjs` (two-tier
//!   reminders, hysteresis, delivery hold; state at
//!   `work/runtime/rotate-overlimit.json`, atomic `0600` writes).
//! - [`path_util`] — shared path helpers (`homedir`, `lexical_resolve`, …).
//!
//! Environment convention: public functions that depend on environment
//! variables take the environment as an explicit map — either a required
//! `&HashMap<String, String>` (`*_with_env` cores) or the JS-shaped
//! `Option<&HashMap<String, String>>` (`None` = process environment thin
//! shell, `Some(map)` = that map only). Library code never reads the
//! process environment except through those documented thin shells.

pub mod path_util;
pub mod roster;
pub mod roster_cutover;
pub mod rotate_overlimit;
pub mod system_prompts;
pub mod test_guard;

/// Re-exported core protocol version from `codinghub-rpc-types`.
pub use codinghub_rpc_types::CORE_PROTOCOL_VERSION;

/// Returns this crate's name.
pub fn crate_name() -> &'static str {
    "codinghub-project"
}
