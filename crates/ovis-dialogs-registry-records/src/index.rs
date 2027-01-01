use crate::agy;
use crate::core_compat::shared::DialogReader;
use crate::core_compat::{claude, codex, fallback};
use crate::opencode;

/// Supported 9 engines in this crate.
pub const SUPPORTED_ENGINES: &[&str] = &[
    "agy", "claude", "codex", "grok", "kimi", "omp", "opencode", "pi", "zcode",
];

/// Returns all built-in readers registered for the 9 supported engines plus generic fallback readers.
/// Pruned: excludes `fallback-gjc-menu` and all unsupported engines (`hermes`, `dsh`, `kiro`,
/// `letta`, `cmd`, `devin`, `omo*`, `muse`, `copilot`, `gjc`).
pub fn readers() -> Vec<DialogReader> {
    readers_with_extra(&[])
}

/// Returns all built-in readers plus optional injected readers (e.g. for `omp`, `omp-form`, `pi`).
pub fn readers_with_extra(extra: &[DialogReader]) -> Vec<DialogReader> {
    let mut out = Vec::new();
    out.extend(claude::readers());
    out.extend(codex::readers());
    out.extend(extra.iter().cloned());
    out.extend(opencode::readers());
    out.extend(agy::readers());
    out.extend(fallback::readers());
    out
}
