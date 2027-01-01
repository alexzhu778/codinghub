//! Portal-side records: the registered-projects file and workspace
//! creation params (Stage 186 reserved surface).

use crate::common::{ExtraFields, double_option};
use serde::{Deserialize, Serialize};

/// One registered project entry in the projects registry file
/// (`~/.config/codinghub/projects.json` entries: `{dir, mode, time,
/// registeredAt, updatedAt}`; see `initializer/src/server.mjs`
/// `readWatchdogRegistry` consumers).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProjectEntry {
    /// Project root directory.
    pub dir: String,
    /// Roster mode (`S`/`M`).
    pub mode: String,
    /// Legacy display time.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub time: Option<Option<String>>,
    /// Registration timestamp.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub registered_at: Option<Option<String>>,
    /// Last-update timestamp.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The registered-projects file (`~/.config/codinghub/projects.json`:
/// `{version, projects}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProjectsFile {
    /// Registry schema version.
    pub version: u32,
    /// Registered project entries.
    #[serde(default)]
    pub projects: Vec<ProjectEntry>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Workspace creation params (Stage 186 reserved boundary: portal-side
/// workspace provisioning inputs, kept permissive until that wave lands).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkspaceCreateParams {
    /// Workspace display name.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<String>>,
    /// Workspace (project) directory.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub dir: Option<Option<String>>,
    /// Roster mode for the new workspace.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode: Option<Option<String>>,
    /// Workspace kind (`project` observed in the portal).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub kind: Option<Option<String>>,
    /// Scaffold template selector.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub template: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}
