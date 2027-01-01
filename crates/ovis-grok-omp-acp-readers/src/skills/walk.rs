//! Thin adapter over `ovis-skills-scanner::walk` and `ovis-skills-scanner::toml`
//! for `skills::grok` and `commands`.

use crate::json_order::{JsonObject, JsonValue};
use crate::protocol::{CommandForm, CommandMatch};
use std::path::{Component, Path, PathBuf};

pub use ovis_skills_scanner::walk::{LooseMarkdown, WalkDepth, WalkRules};

/// Helper returning `[{ match: "bare", interaction: "terminal" }]`.
#[must_use]
pub fn bare_terminal() -> Vec<CommandForm> {
    vec![CommandForm::new(CommandMatch::bare(), "terminal")]
}

/// Lexically normalizes a path without touching the filesystem.
#[must_use]
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Returns canonical path if resolvable, else lexically normalized path.
#[must_use]
pub fn canonical_file(path: &Path) -> String {
    ovis_skills_scanner::walk::canonical_file(path)
}

/// Extracts an environment variable value from a `KEY=VALUE` slice.
#[must_use]
pub fn environ_value<'a>(env: Option<&'a [String]>, name: &str) -> Option<&'a str> {
    let entries = env?;
    let prefix = format!("{name}=");
    for entry in entries {
        if let Some(val) = entry.strip_prefix(&prefix) {
            return if val.is_empty() { None } else { Some(val) };
        }
    }
    None
}

/// Parses TOML into a `JsonObject` via `ovis-skills-scanner::toml::parse_toml`.
#[must_use]
pub fn parse_toml_subset(toml: &str) -> Option<JsonObject> {
    let val = ovis_skills_scanner::toml::parse_toml(toml).ok()?;
    let converted: JsonValue = serde_json::from_value(val).ok()?;
    match converted {
        JsonValue::Object(map) => Some(map),
        _ => None,
    }
}

/// Walk budget mirroring `ovis_skills_scanner::walk::WalkBudget` with `usize` fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkBudget {
    pub folders: usize,
    pub entries: usize,
    pub reads: usize,
}

impl Default for WalkBudget {
    fn default() -> Self {
        let b = ovis_skills_scanner::walk::create_walk_budget();
        Self {
            folders: b.folders.max(0) as usize,
            entries: b.entries.max(0) as usize,
            reads: b.reads.max(0) as usize,
        }
    }
}

impl WalkBudget {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// One walked skill record returned by [`walk_skills`].
#[derive(Debug, Clone)]
pub struct WalkedSkill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub fields: JsonObject,
    pub id: String,
}

fn map_to_json_object(map: serde_json::Map<String, serde_json::Value>) -> JsonObject {
    serde_json::from_value::<JsonValue>(serde_json::Value::Object(map))
        .ok()
        .and_then(|v| match v {
            JsonValue::Object(o) => Some(o),
            _ => None,
        })
        .unwrap_or_default()
}

/// Reads YAML frontmatter from `path` via `ovis-skills-scanner::walk::read_frontmatter`.
#[must_use]
pub fn read_frontmatter(path: &Path, budget: Option<&mut WalkBudget>) -> Option<JsonObject> {
    let mut sb = match &budget {
        Some(b) => ovis_skills_scanner::walk::WalkBudget {
            folders: b.folders as isize,
            entries: b.entries as isize,
            reads: b.reads as isize,
        },
        None => ovis_skills_scanner::walk::create_walk_budget(),
    };
    let res = ovis_skills_scanner::walk::read_frontmatter(path, Some(&mut sb));
    if let Some(b) = budget {
        b.folders = sb.folders.max(0) as usize;
        b.entries = sb.entries.max(0) as usize;
        b.reads = sb.reads.max(0) as usize;
    }
    res.map(map_to_json_object)
}

/// Extracts a skill description from markdown via `ovis-skills-scanner::walk::description`.
#[must_use]
pub fn description(markdown: &str) -> String {
    ovis_skills_scanner::walk::description(markdown)
}

/// Walks a skill directory via `ovis-skills-scanner::walk::walk_skills`.
#[must_use]
pub fn walk_skills(
    root: &Path,
    rules: &WalkRules<'_>,
    budget: &mut WalkBudget,
) -> Vec<WalkedSkill> {
    let mut sb = ovis_skills_scanner::walk::WalkBudget {
        folders: budget.folders as isize,
        entries: budget.entries as isize,
        reads: budget.reads as isize,
    };
    let walked = ovis_skills_scanner::walk::walk_skills(root, rules, Some(&mut sb));
    budget.folders = sb.folders.max(0) as usize;
    budget.entries = sb.entries.max(0) as usize;
    budget.reads = sb.reads.max(0) as usize;
    walked
        .into_iter()
        .map(|s| {
            let id = s.id.unwrap_or_else(|| s.path.clone());
            WalkedSkill {
                name: s.name,
                description: s.description,
                path: PathBuf::from(s.path),
                fields: map_to_json_object(s.fields),
                id,
            }
        })
        .collect()
}

/// Returns ancestor directories from `cwd` up to the nearest git root (stopping before `raw_home`),
/// delegated to `ovis-skills-scanner::walk::ancestors_to_repo_root`.
#[must_use]
pub fn ancestors_to_repo_root(cwd: &Path, raw_home: Option<&Path>) -> Vec<PathBuf> {
    let cwd_s = cwd.to_string_lossy();
    let home_s = raw_home.map(|p| p.to_string_lossy().into_owned());
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    ovis_skills_scanner::walk::ancestors_to_repo_root(&cwd_s, home_s.as_deref(), platform)
        .into_iter()
        .map(PathBuf::from)
        .collect()
}
