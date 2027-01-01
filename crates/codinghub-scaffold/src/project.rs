//! Opening an existing project (port of `initializer/src/project.mjs`,
//! 28 lines): read initialization state + roster + key-file presence.
//!
//! JS `readProject(dir)` -> [`read_project`]. When `ledger/roster.md` is
//! absent the JS returns `{initialized: false}` and nothing else; the
//! Rust struct carries that as `initialized: false` with empty/default
//! fields (see [`ProjectInfo`]).

use crate::render::parse_roster_text;
use crate::roster::{RoleDef, RosterMember, SeatEnv, SubcliConfig, SubcliRow};
use std::path::{Path, PathBuf};

/// Existence flags for the three governance files `readProject` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProjectFiles {
    /// `AGENTS.md` exists at the project root.
    pub agents_md: bool,
    /// `CLAUDE.md` exists at the project root.
    pub claude_md: bool,
    /// `work/stages/_template/contract.md` exists.
    pub stages_template: bool,
}

/// JS `readProject` return value.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectInfo {
    /// Whether `ledger/roster.md` exists.
    pub initialized: bool,
    /// Project dir (only set when initialized, like the JS object).
    pub dir: Option<PathBuf>,
    /// Roster `mode:` (`None` when absent — JS `null` from
    /// `parseRosterText` defaults).
    pub mode: Option<String>,
    /// Roster `full_access:`.
    pub full_access: bool,
    /// Parsed `## 成员` rows (human excluded, engine required — the
    /// `parseRosterText` option set).
    pub members: Vec<RosterMember>,
    /// Parsed `## 角色定义` blocks.
    pub role_defs: Vec<RoleDef>,
    /// Parsed `## subcli` parameters.
    pub subcli_config: SubcliConfig,
    /// Parsed `## subcli` rows.
    pub subclis: Vec<SubcliRow>,
    /// Parsed `## 席位环境` rows.
    pub seat_envs: Vec<SeatEnv>,
    /// Key-file presence flags (all `false` when uninitialized).
    pub files: ProjectFiles,
}

impl ProjectInfo {
    fn uninitialized() -> Self {
        Self {
            initialized: false,
            dir: None,
            mode: None,
            full_access: true,
            members: Vec::new(),
            role_defs: Vec::new(),
            subcli_config: SubcliConfig::default(),
            subclis: Vec::new(),
            seat_envs: Vec::new(),
            files: ProjectFiles::default(),
        }
    }
}

/// Path of the roster file inside a project (`<dir>/ledger/roster.md`).
pub fn roster_path(dir: &Path) -> PathBuf {
    dir.join("ledger").join("roster.md")
}

/// JS `readProject(dir)`.
pub fn read_project(dir: &Path) -> anyhow::Result<ProjectInfo> {
    let rp = roster_path(dir);
    if !rp.exists() {
        return Ok(ProjectInfo::uninitialized());
    }
    let text = std::fs::read_to_string(&rp)?;
    let roster = parse_roster_text(&text);
    Ok(ProjectInfo {
        initialized: true,
        dir: Some(dir.to_path_buf()),
        mode: roster.mode,
        full_access: roster.full_access,
        members: roster.members,
        role_defs: roster.role_defs,
        subcli_config: roster.subcli_config,
        subclis: roster.subclis,
        seat_envs: roster.seat_envs,
        files: ProjectFiles {
            agents_md: dir.join("AGENTS.md").exists(),
            claude_md: dir.join("CLAUDE.md").exists(),
            stages_template: dir
                .join("work")
                .join("stages")
                .join("_template")
                .join("contract.md")
                .exists(),
        },
    })
}
