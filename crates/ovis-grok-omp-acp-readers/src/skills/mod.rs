//! Agent skill and slash-command discovery for the 9 supported engines (`server/skills/*`).
//!
//! `agy`, `claude`, `codex`, `omp`, `opencode`, and `pi` are delegated to the canonical
//! `ovis-skills-scanner` crate; `grok` and the 9-engine registry (`index`) live here.

pub mod grok;
pub mod index;
pub mod walk;
