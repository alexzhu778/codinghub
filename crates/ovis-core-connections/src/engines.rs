//! Retained engine allowlist for Ovis core state (D-083: 12 engines + `gemini`).

/// Retained agent engines from the single source of truth (`ovis_agent_rules::agent_identity::RETAINED_ENGINES`).
pub const SUPPORTED_ENGINES: &[&str] = ovis_agent_rules::agent_identity::RETAINED_ENGINES;

/// Returns `true` if `engine` is one of the retained engines.
#[must_use]
pub fn is_supported_engine(engine: &str) -> bool {
    SUPPORTED_ENGINES.contains(&engine)
}
