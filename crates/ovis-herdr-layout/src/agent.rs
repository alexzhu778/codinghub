//! Agent identity detection and catalog trimmed strictly to the 9 supported engines.

use std::sync::OnceLock;

use regex::Regex;

use crate::types::{CatalogPlatform, CoreHost, ProgramPlatform};

/// The 9 supported agent engines retained after trimming.
pub const SUPPORTED_ENGINES: [&str; 9] = [
    "agy", "claude", "codex", "grok", "kimi", "omp", "opencode", "pi", "zcode",
];

/// Minimal catalog entry for one of the 9 supported engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupportedAgentSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub binaries: &'static [&'static str],
}

/// Catalog of the 9 supported engines.
pub const SUPPORTED_AGENT_CATALOG: [SupportedAgentSpec; 9] = [
    SupportedAgentSpec {
        id: "agy",
        name: "Antigravity",
        binaries: &["agy"],
    },
    SupportedAgentSpec {
        id: "claude",
        name: "Claude Code",
        binaries: &["claude"],
    },
    SupportedAgentSpec {
        id: "codex",
        name: "Codex",
        binaries: &["codex"],
    },
    SupportedAgentSpec {
        id: "grok",
        name: "Grok Build",
        binaries: &["grok"],
    },
    SupportedAgentSpec {
        id: "kimi",
        name: "Kimi Code",
        binaries: &["kimi"],
    },
    SupportedAgentSpec {
        id: "omp",
        name: "Oh My Pi",
        binaries: &["omp"],
    },
    SupportedAgentSpec {
        id: "opencode",
        name: "OpenCode",
        binaries: &["opencode"],
    },
    SupportedAgentSpec {
        id: "pi",
        name: "pi",
        binaries: &["pi"],
    },
    SupportedAgentSpec {
        id: "zcode",
        name: "ZCode",
        binaries: &["zcode"],
    },
];

/// Maps a Node.js `process.platform` string (`darwin`, `linux`, `win32`) to a `CatalogPlatform`.
#[must_use]
pub fn catalog_platform(platform: &str) -> Option<CatalogPlatform> {
    match platform {
        "darwin" => Some(CatalogPlatform::Macos),
        "linux" => Some(CatalogPlatform::Linux),
        "win32" => Some(CatalogPlatform::Windows),
        _ => None,
    }
}

/// Resolves the `CoreHost` for either another machine or a local Node/Rust platform string.
#[must_use]
pub fn core_host(other_machine: bool, platform: &str) -> CoreHost {
    if other_machine {
        return CoreHost::Elsewhere;
    }
    match catalog_platform(platform) {
        Some(CatalogPlatform::Macos) => CoreHost::Macos,
        Some(CatalogPlatform::Linux) => CoreHost::Linux,
        Some(CatalogPlatform::Windows) => CoreHost::Windows,
        None => CoreHost::Unknown,
    }
}

/// Normalizes a reported OSC 7501 `app` name for the 9 supported engines, with pass-through fallback.
#[must_use]
pub fn reported_agent(app: Option<&str>) -> Option<String> {
    let app = app?;
    if app.is_empty() {
        return None;
    }
    let mapped = match app {
        "claude-code" => "claude",
        "antigravity" => "agy",
        "kimi-code" => "kimi",
        "grok-build" => "grok",
        other => other,
    };
    Some(mapped.to_string())
}

/// Maps a reported OSC 7501 `state` word into herdr's narrower status vocabulary.
#[must_use]
pub fn reported_status(state: Option<&str>) -> &'static str {
    match ovis_agent_rules::agent_identity::reported_status(state) {
        ovis_agent_rules::agent_identity::AgentStatus::Working => "working",
        ovis_agent_rules::agent_identity::AgentStatus::Blocked => "blocked",
        ovis_agent_rules::agent_identity::AgentStatus::Idle => "idle",
        ovis_agent_rules::agent_identity::AgentStatus::Done => "done",
        ovis_agent_rules::agent_identity::AgentStatus::Unknown => "unknown",
    }
}

/// Facts about a pane used to identify which agent is running in it.
#[derive(Debug, Clone, Default)]
pub struct PaneFacts<'a> {
    pub reported: Option<&'a str>,
    pub foreground: Option<&'a [String]>,
    pub foreground_pid: Option<i64>,
    pub launcher_argv: Option<&'a [String]>,
    pub launcher_pid: Option<i64>,
}

fn to_rules_platform(
    platform: Option<ProgramPlatform>,
) -> Option<ovis_agent_rules::agent_identity::ProgramPlatform> {
    platform.map(|p| match p {
        ProgramPlatform::Posix => ovis_agent_rules::agent_identity::ProgramPlatform::Posix,
        ProgramPlatform::Macos => ovis_agent_rules::agent_identity::ProgramPlatform::Macos,
        ProgramPlatform::Linux => ovis_agent_rules::agent_identity::ProgramPlatform::Linux,
        ProgramPlatform::Windows => ovis_agent_rules::agent_identity::ProgramPlatform::Windows,
    })
}

/// Identifies a supported catalog agent from a process `argv` and inferred `ProgramPlatform`.
#[must_use]
pub fn process_agent(argv: &[String], platform: Option<ProgramPlatform>) -> Option<String> {
    let detected =
        ovis_agent_rules::agent_identity::process_agent(argv, to_rules_platform(platform))?;
    if SUPPORTED_AGENT_CATALOG.iter().any(|s| s.id == detected) {
        Some(detected)
    } else {
        None
    }
}

fn started_in_front(front: Option<i64>, started: Option<i64>) -> bool {
    matches!((front, started), (Some(f), Some(s)) if f > 0 && f == s)
}

/// Resolves which agent a pane is running from reported status, foreground argv, or launcher argv.
#[must_use]
pub fn pane_agent(facts: &PaneFacts<'_>, platform: Option<ProgramPlatform>) -> Option<String> {
    if let Some(reported) = reported_agent(facts.reported) {
        return Some(reported);
    }
    if let Some(fg) = facts.foreground
        && !fg.is_empty()
    {
        return process_agent(fg, platform);
    }
    let launcher_argv = facts.launcher_argv?;
    if launcher_argv.is_empty() || !started_in_front(facts.foreground_pid, facts.launcher_pid) {
        return None;
    }
    process_agent(launcher_argv, platform)
}

fn non_alnum_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^\p{L}\p{N}]").ok())
        .as_ref()
}

/// Normalizes a tab/agent display name by lowercasing and stripping non-letter/non-number chars.
#[must_use]
pub fn name_key(name: &str) -> String {
    let lower = name.to_lowercase();
    match non_alnum_regex() {
        Some(re) => re.replace_all(&lower, "").into_owned(),
        None => lower
            .chars()
            .filter(|c| c.is_alphabetic() || c.is_numeric())
            .collect(),
    }
}

/// Returns true if `tab_name` matches the agent ID or catalog display name of `agent`.
#[must_use]
pub fn matches_agent_name(tab_name: &str, agent: &str) -> bool {
    let key = name_key(tab_name);
    if name_key(agent) == key {
        return true;
    }
    SUPPORTED_AGENT_CATALOG
        .iter()
        .find(|spec| spec.id == agent)
        .is_some_and(|spec| name_key(spec.name) == key)
}
