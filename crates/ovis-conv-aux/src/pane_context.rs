use std::path::PathBuf;

use ovis_herdr_client::client::HerdrError;
use ovis_launch_process_utils::agent_version::{
    ByteReader, OpenCodeVersionStore, VersionSource, store_agent_version,
};
use ovis_pane_state::HerdrPane;
use ovis_pi_omp_stores::common::labelled_agent;
use serde::{Deserialize, Serialize};

use crate::conversation_monitor::NativeTranscript;
use crate::error::{ConvAuxError, Result};

/// Resolved agent identifier and optional store-derived version string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedAgent {
    pub agent: Option<String>,
    pub version: Option<String>,
}

/// Resolved pane context (canonical agent label, working directory, and pane metadata).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneContextInfo {
    pub agent: Option<String>,
    pub cwd: String,
    pub pane: HerdrPane,
}

/// Resolves the canonical agent label for `pane` (from `pane.agent` or `pane.agent_session.agent`)
/// and optionally looks up its store version.
#[must_use]
pub fn resolve_agent(
    pane: &HerdrPane,
    store: Option<&VersionSource>,
    reader: &dyn ByteReader,
    opencode: Option<&dyn OpenCodeVersionStore>,
) -> ResolvedAgent {
    let raw_label = pane
        .agent
        .as_deref()
        .or_else(|| pane.agent_session.as_ref().map(|s| s.agent.as_str()));
    let agent = labelled_agent(raw_label).map(str::to_string);
    let version = store_agent_version(agent.as_deref(), store, reader, opencode);
    ResolvedAgent { agent, version }
}

/// Maps a [`NativeTranscript`] to a [`VersionSource`] for agents whose store records their version.
#[must_use]
pub fn version_source_of(transcript: &NativeTranscript) -> Option<VersionSource> {
    match transcript {
        NativeTranscript::OpenCode { path, session } => Some(VersionSource {
            path: PathBuf::from(path),
            session_id: Some(session.clone()),
        }),
        NativeTranscript::Codex { path } => Some(VersionSource {
            path: PathBuf::from(path),
            session_id: None,
        }),
        NativeTranscript::File { source, path } if source == "claude-transcript" => {
            Some(VersionSource {
                path: PathBuf::from(path),
                session_id: None,
            })
        }
        _ => None,
    }
}

/// Resolves the canonical agent label and working directory for `pane_id` using an injectable pane fetcher.
pub fn pane_context<F>(pane_id: &str, pane_get: F) -> Result<PaneContextInfo>
where
    F: FnOnce(&str) -> Result<HerdrPane>,
{
    let pane = pane_get(pane_id)?;
    let cwd = pane
        .foreground_cwd
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| pane.cwd.as_deref().filter(|s| !s.is_empty()))
        .ok_or_else(|| {
            ConvAuxError::from(HerdrError::new(
                "cwd_not_found",
                format!("pane {pane_id} has no working directory"),
            ))
        })?
        .to_string();
    let raw_label = pane
        .agent
        .as_deref()
        .or_else(|| pane.agent_session.as_ref().map(|s| s.agent.as_str()));
    let agent = labelled_agent(raw_label).map(str::to_string);
    Ok(PaneContextInfo { agent, cwd, pane })
}

/// Convenience helper returning only the resolved agent label for `pane_id`.
pub fn pane_agent_of<F>(pane_id: &str, pane_get: F) -> Result<Option<String>>
where
    F: FnOnce(&str) -> Result<HerdrPane>,
{
    Ok(pane_context(pane_id, pane_get)?.agent)
}
