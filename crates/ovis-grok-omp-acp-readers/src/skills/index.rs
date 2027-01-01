//! 9-engine command source registry (`server/skills/index.ts`).
//!
//! Strictly enforces the 9-engine pruning boundary: only `agy`, `claude`, `codex`, `grok`,
//! `kimi`, `omp`, `opencode`, `pi`, and `zcode` are accepted. All other engines (`hermes`, `dsh`,
//! `kiro`, `letta`, `cmd`, `devin`, `omo*`, `muse`, `copilot`, `gjc`, etc.) are rejected with
//! [`ReaderError::UnsupportedEngine`].
//!
//! The 6 scanners owned by `ovis-skills-scanner` (`agy`, `claude`, `codex`, `omp`, `opencode`,
//! `pi`) are delegated directly to `ovis_skills_scanner` without local copies.

use crate::error::ReaderError;
use crate::protocol::{CommandForm, SlashCommand, SupportedEngine};
use crate::skills::grok;
use indexmap::IndexMap;
use std::collections::HashMap;
use std::path::PathBuf;

/// Optional process-derived directories and environment (`ProcessRoots`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessRoots {
    pub agent_dir: Option<String>,
    pub plugin_dir: Option<String>,
    pub environ: Option<Vec<String>>,
}

/// Discovery context passed to [`AgentCommandSource::discover`] (`AgentCommandContext`).
#[derive(Debug, Clone)]
pub struct AgentCommandContext {
    pub home: PathBuf,
    pub cwd: Option<PathBuf>,
    pub repo_root: Option<PathBuf>,
    pub env: Option<Vec<String>>,
    pub roots: ProcessRoots,
    pub version: Option<String>,
    pub server_env: Option<HashMap<String, String>>,
}

/// Static catalog + discovery hook for one supported engine (`AgentCommandSource`).
pub struct AgentCommandSource {
    pub builtins: Vec<String>,
    pub descriptions: IndexMap<String, String>,
    pub forms: IndexMap<String, Vec<CommandForm>>,
    pub terminal_bound: Vec<String>,
    pub agent_hidden: Vec<String>,
    pub chat_palette_hidden: Vec<String>,
    pub pins: Vec<String>,
    pub skills_override_builtins: bool,
    pub discover_fn: fn(&AgentCommandContext) -> Vec<SlashCommand>,
}

impl AgentCommandSource {
    /// Runs filesystem skill/command discovery for this engine.
    #[must_use]
    pub fn discover(&self, ctx: &AgentCommandContext) -> Vec<SlashCommand> {
        (self.discover_fn)(ctx)
    }
}

fn to_scanner_ctx(ctx: &AgentCommandContext) -> ovis_skills_scanner::AgentCommandContext {
    ovis_skills_scanner::AgentCommandContext {
        home: ctx.home.to_string_lossy().into_owned(),
        cwd: ctx.cwd.as_ref().map(|p| p.to_string_lossy().into_owned()),
        repo_root: ctx
            .repo_root
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        env: ctx.env.clone(),
        roots: ovis_skills_scanner::ProcessRoots {
            agent_dir: ctx.roots.agent_dir.clone(),
            plugin_dir: ctx.roots.plugin_dir.clone(),
            environ: ctx.roots.environ.clone(),
        },
        version: ctx.version.clone(),
        server_env: ctx.server_env.clone(),
    }
}

fn convert_commands(cmds: Vec<ovis_skills_scanner::SlashCommand>) -> Vec<SlashCommand> {
    cmds.into_iter()
        .filter_map(|cmd| {
            serde_json::to_value(cmd)
                .ok()
                .and_then(|v| serde_json::from_value::<SlashCommand>(v).ok())
        })
        .collect()
}

fn convert_forms(
    forms: std::collections::BTreeMap<String, Vec<ovis_skills_scanner::CommandForm>>,
) -> IndexMap<String, Vec<CommandForm>> {
    forms
        .into_iter()
        .filter_map(|(k, v)| {
            let converted: Vec<CommandForm> = v
                .into_iter()
                .filter_map(|f| {
                    serde_json::to_value(f)
                        .ok()
                        .and_then(|val| serde_json::from_value::<CommandForm>(val).ok())
                })
                .collect();
            Some((k, converted))
        })
        .collect()
}

fn adapt_scanner_source(
    src: ovis_skills_scanner::AgentCommandSource,
    discover_fn: fn(&AgentCommandContext) -> Vec<SlashCommand>,
) -> AgentCommandSource {
    AgentCommandSource {
        builtins: src.builtins,
        descriptions: src.descriptions.into_iter().collect(),
        forms: convert_forms(src.forms),
        terminal_bound: src.terminal_bound,
        agent_hidden: src.agent_hidden,
        chat_palette_hidden: src.chat_palette_hidden,
        pins: src
            .pin
            .map(|p| p.as_slice().into_iter().map(str::to_string).collect())
            .unwrap_or_default(),
        skills_override_builtins: src.skills_override_builtins,
        discover_fn,
    }
}

fn discover_agy(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    ovis_skills_scanner::agent_source("agy")
        .map(|s| convert_commands(s.discover(&to_scanner_ctx(ctx))))
        .unwrap_or_default()
}

fn discover_claude(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    ovis_skills_scanner::agent_source("claude")
        .map(|s| convert_commands(s.discover(&to_scanner_ctx(ctx))))
        .unwrap_or_default()
}

fn discover_codex(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    ovis_skills_scanner::agent_source("codex")
        .map(|s| convert_commands(s.discover(&to_scanner_ctx(ctx))))
        .unwrap_or_default()
}

fn discover_omp(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    ovis_skills_scanner::agent_source("omp")
        .map(|s| convert_commands(s.discover(&to_scanner_ctx(ctx))))
        .unwrap_or_default()
}

fn discover_opencode(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    ovis_skills_scanner::agent_source("opencode")
        .map(|s| convert_commands(s.discover(&to_scanner_ctx(ctx))))
        .unwrap_or_default()
}

fn discover_pi(ctx: &AgentCommandContext) -> Vec<SlashCommand> {
    ovis_skills_scanner::agent_source("pi")
        .map(|s| convert_commands(s.discover(&to_scanner_ctx(ctx))))
        .unwrap_or_default()
}

/// Returns the [`AgentCommandSource`] for a [`SupportedEngine`], or `None` for supported engines
/// that have no static skill catalog in Ovis (`kimi`, `zcode`).
#[must_use]
pub fn source_for_engine(engine: SupportedEngine) -> Option<AgentCommandSource> {
    match engine {
        SupportedEngine::Agy => {
            ovis_skills_scanner::agent_source("agy").map(|s| adapt_scanner_source(s, discover_agy))
        }
        SupportedEngine::Claude => ovis_skills_scanner::agent_source("claude")
            .map(|s| adapt_scanner_source(s, discover_claude)),
        SupportedEngine::Codex => ovis_skills_scanner::agent_source("codex")
            .map(|s| adapt_scanner_source(s, discover_codex)),
        SupportedEngine::Grok => Some(grok::source()),
        SupportedEngine::Omp => {
            ovis_skills_scanner::agent_source("omp").map(|s| adapt_scanner_source(s, discover_omp))
        }
        SupportedEngine::OpenCode => ovis_skills_scanner::agent_source("opencode")
            .map(|s| adapt_scanner_source(s, discover_opencode)),
        SupportedEngine::Pi => {
            ovis_skills_scanner::agent_source("pi").map(|s| adapt_scanner_source(s, discover_pi))
        }
        // Kimi and Zcode are in the 9 supported engines but have no `server/skills/*.ts` catalog in Ovis v0.5.16.
        SupportedEngine::Kimi | SupportedEngine::Zcode => None,
    }
}

/// Looks up an engine by name strictly against the 9 supported engines.
///
/// # Errors
/// Returns [`ReaderError::UnsupportedEngine`] for any engine outside the 9-engine set
/// (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).
pub fn lookup_agent_source(agent: &str) -> Result<Option<AgentCommandSource>, ReaderError> {
    let engine = SupportedEngine::from_name(agent)?;
    Ok(source_for_engine(engine))
}

/// Returns the canonical names of the 7 registered skill catalog sources within the 9-engine set.
#[must_use]
pub fn registered_source_names() -> &'static [&'static str] {
    &["agy", "claude", "codex", "grok", "omp", "opencode", "pi"]
}
