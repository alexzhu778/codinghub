use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::posix_path::posix_basename;

pub const OPENCODE_LAST_SEEN_SOURCE: &str = "ovis:opencode-last-seen";
pub const OPENCODE_UNTITLED_TITLE: &str = "OpenCode";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatalogPlatform {
    Macos,
    Linux,
    Windows,
}

pub const CATALOG_PLATFORMS: &[CatalogPlatform] = &[
    CatalogPlatform::Macos,
    CatalogPlatform::Linux,
    CatalogPlatform::Windows,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgramPlatform {
    Macos,
    Linux,
    Windows,
    Posix,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LauncherInfo {
    pub argv: Vec<String>,
    #[serde(default)]
    pub pid: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PaneFacts {
    #[serde(default)]
    pub reported: Option<String>,
    #[serde(default)]
    pub foreground: Option<Vec<String>>,
    #[serde(default, rename = "foregroundPid")]
    pub foreground_pid: Option<i64>,
    #[serde(default)]
    pub launcher: Option<LauncherInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    Working,
    Blocked,
    Idle,
    Done,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TitleStatus {
    Working,
    Idle,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInfo {
    pub agent: String,
    pub source: String,
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UntitledShown {
    pub id: String,
    pub untitled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionFacts {
    #[serde(default)]
    pub named: Option<Vec<String>>,
    #[serde(default)]
    pub titled: Option<Vec<String>>,
    #[serde(default, rename = "untitledShown")]
    pub untitled_shown: Option<Vec<UntitledShown>>,
    #[serde(default)]
    pub pending: Option<Vec<String>>,
}

struct CatalogDetectEntry {
    id: &'static str,
    binaries: &'static [&'static str],
    unreliable_on: &'static [CatalogPlatform],
}

/// Single source of truth for the 12 retained Ovis engines (D-083) plus `gemini` name recognition.
pub const RETAINED_ENGINES: &[&str] = &[
    "claude",
    "codex",
    "copilot",
    "opencode",
    "devin",
    "grok",
    "agy",
    "gemini",
    "omp",
    "pi",
    "muse",
    "kimi",
    "zcode",
];

const AGENT_CATALOG_DETECT: &[CatalogDetectEntry] = &[
    CatalogDetectEntry {
        id: "claude",
        binaries: &["claude"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "codex",
        binaries: &["codex"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "copilot",
        binaries: &["copilot"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "opencode",
        binaries: &["opencode"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "devin",
        binaries: &["devin"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "grok",
        binaries: &["grok"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "agy",
        binaries: &["agy"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "gemini",
        binaries: &["gemini"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "omp",
        binaries: &["omp"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "pi",
        binaries: &["pi"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "muse",
        binaries: &["muse"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "kimi",
        binaries: &["kimi"],
        unreliable_on: &[],
    },
    CatalogDetectEntry {
        id: "zcode",
        binaries: &["zcode"],
        unreliable_on: &[],
    },
];

const INTERPRETERS: &[&str] = &["node", "bun", "python", "python3"];
const NOT_A_SCRIPT: &[&str] = &["-e", "--eval", "-p", "--print", "-c", "-m", "-"];

fn candidates_of(platform: Option<ProgramPlatform>) -> &'static [CatalogPlatform] {
    match platform {
        None => CATALOG_PLATFORMS,
        Some(ProgramPlatform::Posix) => &[CatalogPlatform::Linux, CatalogPlatform::Macos],
        Some(ProgramPlatform::Macos) => &[CatalogPlatform::Macos],
        Some(ProgramPlatform::Linux) => &[CatalogPlatform::Linux],
        Some(ProgramPlatform::Windows) => &[CatalogPlatform::Windows],
    }
}

fn strip_suffix_ci<'a>(s: &'a str, suffixes: &[&str]) -> &'a str {
    for suffix in suffixes {
        if s.len() >= suffix.len() {
            let split = s.len() - suffix.len();
            if s.is_char_boundary(split) && s[split..].eq_ignore_ascii_case(suffix) {
                return &s[..split];
            }
        }
    }
    s
}

pub fn program_name(word: &str) -> String {
    let normalized = word.replace('\\', "/");
    let base = posix_basename(&normalized);
    strip_suffix_ci(base, &[".exe", ".cmd", ".js", ".mjs", ".cjs"]).to_string()
}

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

fn file_name(word: &str, platform: CatalogPlatform, program: bool) -> String {
    if platform != CatalogPlatform::Windows {
        return posix_basename(word).to_string();
    }
    let normalized = word.replace('\\', "/");
    let name = posix_basename(&normalized).to_lowercase();
    if program {
        if let Some(stripped) = name
            .strip_suffix(".exe")
            .or_else(|| name.strip_suffix(".cmd"))
        {
            return stripped.to_string();
        }
    }
    name
}

fn script_of<S: AsRef<str>>(argv: &[S]) -> Option<&str> {
    for word in argv.iter().skip(1).map(AsRef::as_ref) {
        if NOT_A_SCRIPT.contains(&word) || word == "--" {
            return None;
        }
        if !word.starts_with('-') {
            return Some(word);
        }
    }
    None
}

fn agent_on<S: AsRef<str>>(argv: &[S], platform: CatalogPlatform) -> Option<&'static str> {
    let first = file_name(argv.first().map_or("", AsRef::as_ref), platform, true);
    let program = if INTERPRETERS.contains(&first.as_str()) {
        file_name(script_of(argv).unwrap_or(""), platform, false)
    } else {
        first
    };
    if program.is_empty() {
        return None;
    }
    AGENT_CATALOG_DETECT
        .iter()
        .find(|candidate| {
            candidate.binaries.contains(&program.as_str())
                && !candidate.unreliable_on.contains(&platform)
        })
        .map(|entry| entry.id)
}

pub fn process_agent<S: AsRef<str>>(
    argv: &[S],
    platform: Option<ProgramPlatform>,
) -> Option<String> {
    let named: HashSet<Option<&'static str>> = candidates_of(platform)
        .iter()
        .map(|&candidate| agent_on(argv, candidate))
        .collect();
    if named.len() == 1 {
        named.into_iter().next().flatten().map(str::to_string)
    } else {
        None
    }
}

pub fn reported_status(state: Option<&str>) -> AgentStatus {
    match state {
        Some("working") => AgentStatus::Working,
        Some("blocked") => AgentStatus::Blocked,
        Some("idle") => AgentStatus::Idle,
        Some("done") => AgentStatus::Done,
        _ => AgentStatus::Unknown,
    }
}

pub fn title_status(_agent: Option<&str>, _title: Option<&str>) -> Option<TitleStatus> {
    None
}

pub fn pane_session(agent: Option<&str>, facts: &SessionFacts) -> Option<AgentSessionInfo> {
    if agent != Some("opencode") {
        return None;
    }
    let titled = facts.titled.as_deref().unwrap_or(&[]);
    let named = facts.named.as_deref().unwrap_or(&[]);
    if titled.len() == 1 && named.iter().any(|item| item == &titled[0]) {
        return Some(AgentSessionInfo {
            agent: "opencode".to_string(),
            source: "herdr:opencode".to_string(),
            kind: "id".to_string(),
            value: titled[0].clone(),
        });
    }
    let newest = facts.untitled_shown.as_deref().and_then(|list| list.last());
    let pending_len = facts.pending.as_deref().map_or(0, <[String]>::len);
    let newest = newest?;
    if pending_len > 1 || !newest.untitled {
        return None;
    }
    Some(AgentSessionInfo {
        agent: "opencode".to_string(),
        source: OPENCODE_LAST_SEEN_SOURCE.to_string(),
        kind: "id".to_string(),
        value: newest.id.clone(),
    })
}

fn started_in_front(front: Option<i64>, started: Option<i64>) -> bool {
    matches!((front, started), (Some(f), Some(s)) if f > 0 && f == s)
}

pub fn pane_agent(facts: &PaneFacts, platform: Option<ProgramPlatform>) -> Option<String> {
    if let Some(reported) = reported_agent(facts.reported.as_deref()) {
        return Some(reported);
    }
    if let Some(fg) = facts.foreground.as_deref() {
        if !fg.is_empty() {
            return process_agent(fg, platform);
        }
    }
    let launcher = facts.launcher.as_ref()?;
    if launcher.argv.is_empty() || !started_in_front(facts.foreground_pid, launcher.pid) {
        return None;
    }
    process_agent(&launcher.argv, platform)
}
