//! Slash-command catalog builder, pane command cache, and unclaimed scan cache (`server/commands.ts`).
//!
//! Enforces the 9-engine boundary: passing an engine outside (`agy`, `claude`, `codex`, `grok`,
//! `kimi`, `omp`, `opencode`, `pi`, `zcode`) returns [`ReaderError::UnsupportedEngine`].

use crate::error::ReaderError;
use crate::protocol::{
    CommandForm, CommandMatch, CommandProvenance, PaneIdentity, SlashCommand, SupportedEngine,
};
use crate::skills::index::{
    AgentCommandContext, AgentCommandSource, ProcessRoots, lookup_agent_source,
};
use crate::skills::walk::ancestors_to_repo_root;
use indexmap::{IndexMap, IndexSet};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Default request wait timeout in milliseconds (`COMMANDS_WAIT_MS = 45_000`).
pub const COMMANDS_WAIT_MS: u64 = 45_000;
/// Default unclaimed scan retention window in milliseconds (`UNCLAIMED_SCAN_MS = 35_000`).
pub const UNCLAIMED_SCAN_MS: u64 = 35_000;
/// Maximum pane catalogs kept in [`PaneCommandCache`] (LRU cap `128`).
pub const MAX_PANE_CATALOGS: usize = 128;

const FALLBACK_DESCRIPTIONS: &[(&str, &str)] = &[
    ("clear", "Clear the conversation"),
    ("compact", "Compact conversation context"),
    ("config", "Open configuration"),
    ("cost", "Show token usage and cost"),
    ("help", "Show available commands"),
    ("init", "Initialize project instructions"),
    ("memory", "Edit agent memory"),
    ("model", "Choose a model"),
    ("permissions", "Manage tool permissions"),
    ("review", "Review changes"),
    ("status", "Show session status"),
    ("doctor", "Check the installation"),
    ("login", "Sign in"),
    ("logout", "Sign out"),
    ("pr-comments", "Fetch pull request comments"),
    ("release-notes", "Show release notes"),
    ("terminal-setup", "Configure terminal integration"),
    ("vim", "Toggle Vim mode"),
    ("new", "Start a new session"),
    ("sessions", "List sessions"),
    ("exit", "Exit the agent"),
    ("diff", "Show the current diff"),
    ("quit", "Exit the agent"),
    (
        "goal",
        "[condition|clear] — Keep working until a condition is met",
    ),
    ("effort", "Set effort level for model usage"),
];

fn fallback_description(name: &str) -> Option<&'static str> {
    FALLBACK_DESCRIPTIONS
        .iter()
        .find_map(|&(k, v)| (k == name).then_some(v))
}

fn unknown_forms() -> Vec<CommandForm> {
    vec![CommandForm::new(CommandMatch::bare(), "unknown")]
}

fn major_minor(version: Option<&str>) -> Option<String> {
    let v = version?;
    let mut parts = v.split('.');
    let major = parts.next()?;
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let rest = parts.next()?;
    let minor: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if minor.is_empty() {
        return None;
    }
    // Verify next char after minor digits (if any) is non-digit (already guaranteed by take_while)
    Some(format!("{major}.{minor}"))
}

fn visibility(source: &AgentCommandSource, name: &str) -> &'static str {
    if source.terminal_bound.iter().any(|s| s == name) {
        "terminal"
    } else if source.agent_hidden.iter().any(|s| s == name) {
        "agent-hidden"
    } else {
        "offered"
    }
}

/// Returns the static builtin commands for one of the 9 supported engines (`builtinCommands`).
///
/// For supported engines without a static catalog (`kimi`, `zcode`), returns `Ok(vec![])`.
///
/// # Errors
/// Returns [`ReaderError::UnsupportedEngine`] if `agent` is not one of the 9 supported engines.
pub fn builtin_commands(
    agent: &str,
    version: Option<&str>,
) -> Result<Vec<SlashCommand>, ReaderError> {
    let Some(source) = lookup_agent_source(agent)? else {
        return Ok(Vec::new());
    };
    Ok(builtin_commands_from_source(&source, version))
}

/// Builds builtin commands from an already-resolved [`AgentCommandSource`].
#[must_use]
pub fn builtin_commands_from_source(
    source: &AgentCommandSource,
    version: Option<&str>,
) -> Vec<SlashCommand> {
    let running = major_minor(version);
    let verified = running.as_deref().is_some_and(|r| {
        source
            .pins
            .iter()
            .any(|pin| major_minor(Some(pin)).as_deref() == Some(r))
    });
    let mut names: IndexSet<String> = IndexSet::new();
    for n in &source.builtins {
        names.insert(n.clone());
    }
    for n in &source.terminal_bound {
        names.insert(n.clone());
    }
    for n in &source.agent_hidden {
        names.insert(n.clone());
    }

    names
        .into_iter()
        .map(|name| {
            let desc = source
                .descriptions
                .get(&name)
                .cloned()
                .or_else(|| fallback_description(&name).map(ToString::to_string))
                .unwrap_or_else(|| format!("Run /{name}"));
            let forms = source
                .forms
                .get(&name)
                .cloned()
                .unwrap_or_else(unknown_forms);
            let vis = visibility(source, &name).to_string();
            SlashCommand {
                name,
                description: desc,
                source: "builtin".to_string(),
                trigger: None,
                origin: None,
                forms: Some(forms),
                visibility: Some(vis),
                chat_palette_hidden: None,
                provenance: Some(CommandProvenance {
                    transport: "static".to_string(),
                    verified,
                }),
                shadows: None,
                id: None,
            }
        })
        .collect()
}

/// Scans builtin + discovered slash commands and skills for one of the 9 supported engines (`paneCommands`).
///
/// # Errors
/// Returns [`ReaderError::UnsupportedEngine`] if `agent` is not one of the 9 supported engines.
pub fn pane_commands(
    agent: &str,
    cwd: Option<&Path>,
    home: &Path,
    process: &ProcessRoots,
    version: Option<&str>,
    server_env: Option<HashMap<String, String>>,
) -> Result<Vec<SlashCommand>, ReaderError> {
    let Some(source) = lookup_agent_source(agent)? else {
        return Ok(Vec::new());
    };
    Ok(pane_commands_from_source(
        &source, cwd, home, process, version, server_env,
    ))
}

/// Scans builtin + discovered slash commands from an explicit [`AgentCommandSource`].
#[must_use]
pub fn pane_commands_from_source(
    source: &AgentCommandSource,
    cwd: Option<&Path>,
    home: &Path,
    process: &ProcessRoots,
    version: Option<&str>,
    server_env: Option<HashMap<String, String>>,
) -> Vec<SlashCommand> {
    let mut builtins: IndexMap<String, SlashCommand> =
        builtin_commands_from_source(source, version)
            .into_iter()
            .map(|c| (c.name.clone(), c))
            .collect();
    let ancestors = cwd
        .map(|c| ancestors_to_repo_root(c, Some(home)))
        .unwrap_or_default();
    let ctx = AgentCommandContext {
        home: home.to_path_buf(),
        cwd: cwd.map(Path::to_path_buf),
        repo_root: ancestors.last().cloned(),
        env: process.environ.clone(),
        roots: process.clone(),
        version: version.map(ToString::to_string),
        server_env,
    };
    let discovered = source.discover(&ctx);

    let mut commands = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for found in discovered {
        let trigger_owned = found.trigger.clone();
        let trigger = trigger_owned.as_deref().unwrap_or("/");
        if let Some(ref id) = found.id {
            let key = serde_json::to_string(&(trigger, &found.name, id)).unwrap_or_default();
            if !seen.insert(key) {
                continue;
            }
        }
        let mut command = found;
        if command.forms.is_none() {
            command.forms = Some(unknown_forms());
        }
        if command.visibility.is_none() {
            command.visibility = Some("offered".to_string());
        }
        if command.provenance.is_none() {
            command.provenance = Some(CommandProvenance {
                transport: "scan".to_string(),
                verified: false,
            });
        }
        if trigger == "/"
            && source.skills_override_builtins
            && builtins.shift_remove(&command.name).is_some()
        {
            command.shadows = Some("builtin".to_string());
        }
        commands.push(command);
    }

    let mut all: Vec<SlashCommand> = builtins.into_values().chain(commands).collect();
    for cmd in &mut all {
        if cmd.source == "builtin" && source.chat_palette_hidden.iter().any(|h| h == &cmd.name) {
            cmd.chat_palette_hidden = Some(true);
        }
    }
    // Sort matching JS `left.name.localeCompare(right.name) || left.source.localeCompare(right.source)`
    all.sort_by(|a, b| locale_cmp(&a.name, &b.name).then_with(|| locale_cmp(&a.source, &b.source)));
    all
}

/// Locale-like case-insensitive comparison matching JS default `localeCompare` on ASCII/command names.
fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let al = a.to_lowercase();
    let bl = b.to_lowercase();
    al.cmp(&bl).then_with(|| a.cmp(b))
}

/// Cached pane command catalog entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedPaneCatalog {
    pub agent: Option<SupportedEngine>,
    pub commands: Vec<SlashCommand>,
}

#[derive(Debug, Clone)]
struct PaneCatalogEntry {
    identity: String,
    agent: Option<SupportedEngine>,
    commands: Vec<SlashCommand>,
}

fn catalog_identity(pane: &PaneIdentity) -> String {
    let dir = pane.foreground_cwd.as_deref().or(pane.cwd.as_deref());
    serde_json::to_string(&(&pane.terminal_id, &pane.agent_session, &pane.agent, dir))
        .unwrap_or_default()
}

/// LRU cache (cap 128) mapping pane IDs to their latest command catalog (`rememberPaneCommands` / `cachedPaneCommands`).
#[derive(Debug, Default)]
pub struct PaneCommandCache {
    entries: IndexMap<String, PaneCatalogEntry>,
}

impl PaneCommandCache {
    /// Creates an empty pane command cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores `commands` for `pane` with LRU eviction at `MAX_PANE_CATALOGS` (128).
    ///
    /// # Errors
    /// Returns [`ReaderError::UnsupportedEngine`] if `agent` is `Some` and not one of the 9 supported engines.
    pub fn remember(
        &mut self,
        pane: &PaneIdentity,
        agent: Option<&str>,
        commands: Vec<SlashCommand>,
    ) -> Result<(), ReaderError> {
        let parsed_agent = match agent {
            Some(a) => Some(SupportedEngine::from_name(a)?),
            None => None,
        };
        let identity = catalog_identity(pane);
        self.entries.shift_remove(&pane.pane_id);
        self.entries.insert(
            pane.pane_id.clone(),
            PaneCatalogEntry {
                identity,
                agent: parsed_agent,
                commands,
            },
        );
        while self.entries.len() > MAX_PANE_CATALOGS {
            self.entries.shift_remove_index(0);
        }
        Ok(())
    }

    /// Returns the cached catalog if `pane`'s identity matches, else `None`.
    #[must_use]
    pub fn get(&self, pane: &PaneIdentity) -> Option<CachedPaneCatalog> {
        let entry = self.entries.get(&pane.pane_id)?;
        if entry.identity == catalog_identity(pane) {
            Some(CachedPaneCatalog {
                agent: entry.agent,
                commands: entry.commands.clone(),
            })
        } else {
            None
        }
    }

    /// Returns the number of cached pane catalogs.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no pane catalogs are cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Bounds for [`UnclaimedScanCache`] (`UNCLAIMED_LIMITS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnclaimedLimits {
    pub entries: usize,
    pub chars: usize,
}

impl Default for UnclaimedLimits {
    fn default() -> Self {
        Self {
            entries: 16,
            chars: 8 * 1024 * 1024,
        }
    }
}

#[derive(Debug)]
struct UnclaimedEntry {
    commands: Vec<SlashCommand>,
    size: usize,
    stored_at_ms: u64,
}

/// Bounded TTL cache for completed scans whose waiters timed out (`keepUnclaimed` / `dropUnclaimed`).
#[derive(Debug)]
pub struct UnclaimedScanCache {
    limits: UnclaimedLimits,
    total_chars: usize,
    entries: IndexMap<String, UnclaimedEntry>,
}

impl Default for UnclaimedScanCache {
    fn default() -> Self {
        Self::new(UnclaimedLimits::default())
    }
}

impl UnclaimedScanCache {
    /// Creates an unclaimed scan cache with the given bounds.
    #[must_use]
    pub fn new(limits: UnclaimedLimits) -> Self {
        Self {
            limits,
            total_chars: 0,
            entries: IndexMap::new(),
        }
    }

    /// Updates cache limits and clears existing entries (`setUnclaimedLimits`).
    pub fn set_limits(&mut self, limits: UnclaimedLimits) {
        self.limits = limits;
        self.entries.clear();
        self.total_chars = 0;
    }

    /// Stores an unclaimed scan result if it fits within `limits.chars`, evicting oldest entries as needed.
    pub fn keep(&mut self, key: String, commands: Vec<SlashCommand>, now_ms: u64) {
        self.drop_key(&key);
        let size: usize = commands
            .iter()
            .map(|c| serde_json::to_string(c).map_or(0, |s| s.len()))
            .sum();
        if size > self.limits.chars || self.limits.entries == 0 {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.limits.entries
                || self.total_chars + size > self.limits.chars)
        {
            if let Some((_, evicted)) = self.entries.shift_remove_index(0) {
                self.total_chars = self.total_chars.saturating_sub(evicted.size);
            }
        }
        self.total_chars += size;
        self.entries.insert(
            key,
            UnclaimedEntry {
                commands,
                size,
                stored_at_ms: now_ms,
            },
        );
    }

    /// Claims and removes a non-expired scan result for `key`, returning `None` if absent or expired.
    pub fn take(&mut self, key: &str, now_ms: u64) -> Option<Vec<SlashCommand>> {
        let entry = self.entries.shift_remove(key)?;
        self.total_chars = self.total_chars.saturating_sub(entry.size);
        if now_ms.saturating_sub(entry.stored_at_ms) >= UNCLAIMED_SCAN_MS {
            None
        } else {
            Some(entry.commands)
        }
    }

    /// Drops an entry by key without claiming it.
    pub fn drop_key(&mut self, key: &str) -> Option<Vec<SlashCommand>> {
        let entry = self.entries.shift_remove(key)?;
        self.total_chars = self.total_chars.saturating_sub(entry.size);
        Some(entry.commands)
    }

    /// Returns the number of currently retained unclaimed scans.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no unclaimed scans are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Computes the deterministic scan cache key for a command scan request.
#[must_use]
pub fn scan_cache_key(
    agent: &str,
    cwd: Option<&Path>,
    home: &Path,
    version: Option<&str>,
) -> String {
    serde_json::to_string(&(
        "commands",
        agent,
        cwd.map(Path::to_string_lossy),
        home.to_string_lossy(),
        version,
    ))
    .unwrap_or_default()
}
