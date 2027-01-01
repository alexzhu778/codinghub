//! High-level layout edits, label planning, and `LayoutStore` (`herdr-core/layout-ops.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::LayoutError;
use crate::layout_doc::{
    OVIS_LAYOUT_DOC, OvisLayout, PaneDirection, SplitDirection, TabLayout, foreign_layout, leaves,
    neighbour, resize_leaf, set_ratio, split_leaf, swap_leaves,
};
use crate::snapshot::{
    FirstTurnFn, LAYOUT_DOC, OTHER_WORKSPACE_ID, PANE_NAME_LABEL, SEEN_LABEL, SPACE_LABEL,
    SessionOfFn, SnapshotOptions, TAB_LABEL, TAB_NAME_LABEL, WORKSPACE_NAME_LABEL, WORKTREE_LABEL,
    build_snapshot, kept_layout, semver_at_least, status_time_supported, worktree_of_labels,
};
use crate::types::{
    CoreHost, HcTerminal, HerdrPane, LogoutWarning, SessionSnapshot, TabInfo, WorkspaceInfo,
};

/// Default terminal colour environment variables outside Windows.
pub const TERMINAL_COLOUR: [(&str, &str); 2] =
    [("TERM", "xterm-256color"), ("COLORTERM", "truecolor")];

/// Default resize delta when caller omits an explicit step size.
pub const RESIZE_STEP: f64 = 0.05;

/// Label identifying who opened a terminal (`user` or `agent`).
pub const OWNER_LABEL: &str = "ovis.owner";

static NEXT_LAYOUT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Returns `true` when Ovis owns the core's layout (the Herdr desktop app document is absent or null).
#[must_use]
pub fn owns_layout(doc: Option<&Value>) -> bool {
    doc.is_none() || doc.is_some_and(Value::is_null)
}

/// Generates a unique `ovis-<hex>` layout ID using monotonic counter + timestamp entropy.
#[must_use]
pub fn new_layout_id() -> String {
    let seq = NEXT_LAYOUT_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(seq.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    format!(
        "ovis-{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0],
        digest[1],
        digest[2],
        digest[3],
        digest[4],
        digest[5],
        digest[6] & 0x0f,
        digest[7],
        (digest[8] & 0x3f) | 0x80,
        digest[9],
        digest[10],
        digest[11],
        digest[12],
        digest[13],
        digest[14],
        digest[15]
    )
}

/// Handshake metadata returned by `herdr-core`'s `hello`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloInfo {
    pub version: String,
    pub methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logout_warning: Option<LogoutWarning>,
}

/// Returns `true` if `hello` advertises `doc.set`.
#[must_use]
pub fn layout_calls(hello: &HelloInfo) -> bool {
    hello.methods.iter().any(|m| m == "doc.set")
}

/// Result of a pure layout edit function.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edited {
    pub layout: Option<OvisLayout>,
    pub reason: Option<String>,
}

/// Result of `swap_edit`, including the resolved target pane ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwapEdited {
    pub layout: Option<OvisLayout>,
    pub reason: Option<String>,
    pub target: Option<String>,
}

/// Outcome of `edit_layout` after applying and persisting an edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditOutcome {
    pub changed: bool,
    pub reason: Option<String>,
}

/// Mode for `zoom_edit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ZoomMode {
    Toggle,
    On,
    Off,
}

fn tab_holding<'a>(layout: &'a OvisLayout, pane_id: &str) -> Result<&'a TabLayout, LayoutError> {
    for ws in &layout.workspaces {
        for tab in &ws.tabs {
            if leaves(&tab.root).iter().any(|l| l == pane_id) {
                return Ok(tab);
            }
        }
    }
    Err(LayoutError::unsupported(format!(
        "pane {pane_id} is in a tab of its own terminal: it has no splits"
    )))
}

#[derive(Default)]
struct TabPatch {
    root: Option<crate::layout_doc::LayoutNode>,
    zoomed: Option<Option<String>>,
    passthrough: Option<Option<Vec<String>>>,
}

fn with_tab(layout: &OvisLayout, tab_id: &str, patch: TabPatch) -> OvisLayout {
    OvisLayout {
        schema: layout.schema,
        workspaces: layout
            .workspaces
            .iter()
            .map(|ws| crate::layout_doc::WorkspaceLayout {
                id: ws.id.clone(),
                collapsed: ws.collapsed,
                tabs: ws
                    .tabs
                    .iter()
                    .map(|tab| {
                        if tab.id != tab_id {
                            return tab.clone();
                        }
                        TabLayout {
                            id: tab.id.clone(),
                            root: patch.root.clone().unwrap_or_else(|| tab.root.clone()),
                            zoomed: match &patch.zoomed {
                                Some(z) => z.clone(),
                                None => tab.zoomed.clone(),
                            },
                            passthrough: match &patch.passthrough {
                                Some(pt) => pt.clone(),
                                None => tab.passthrough.clone(),
                            },
                        }
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn anchor_of(
    shown: &[String],
    id: &str,
    boundary: i64,
    ordered: &HashSet<&str>,
) -> Result<Option<String>, LayoutError> {
    if boundary < 0 || (boundary as usize) > shown.len() {
        return Err(LayoutError::invalid_params("insert_index is out of range"));
    }
    let idx = boundary as usize;
    Ok(shown[idx..]
        .iter()
        .find(|candidate| candidate.as_str() != id && ordered.contains(candidate.as_str()))
        .cloned())
}

fn move_before<T, F>(
    items: &[T],
    id: &str,
    anchor: Option<&str>,
    id_of: F,
) -> Result<Vec<T>, LayoutError>
where
    T: Clone,
    F: Fn(&T) -> &str,
{
    let Some(item) = items.iter().find(|c| id_of(c) == id).cloned() else {
        return Err(LayoutError::internal(format!(
            "item {id} missing from ordered list"
        )));
    };
    let mut rest: Vec<T> = items.iter().filter(|c| id_of(c) != id).cloned().collect();
    let at = match anchor {
        None => rest.len(),
        Some(a) => rest
            .iter()
            .position(|c| id_of(c) == a)
            .unwrap_or(rest.len()),
    };
    rest.insert(at, item);
    Ok(rest)
}

/// Turns `pane_id`'s leaf into a split holding `pane_id` and `made`, clearing zoom.
pub fn split_edit(
    layout: &OvisLayout,
    pane_id: &str,
    made: &str,
    direction: SplitDirection,
) -> Result<Edited, LayoutError> {
    let tab = tab_holding(layout, pane_id)?;
    let root = split_leaf(&tab.root, pane_id, made, direction);
    let next = root.map(|r| {
        with_tab(
            layout,
            &tab.id,
            TabPatch {
                root: Some(r),
                zoomed: Some(None),
                ..TabPatch::default()
            },
        )
    });
    Ok(Edited {
        layout: next,
        reason: None,
    })
}

/// Moves `pane_id` beside `target_id` inside `tab_id`, or reports `same_pane` / `cross_tab`.
pub fn move_beside_edit(
    layout: &OvisLayout,
    pane_id: &str,
    tab_id: &str,
    target_id: &str,
    split: SplitDirection,
) -> Result<Edited, LayoutError> {
    let tab = layout
        .workspaces
        .iter()
        .flat_map(|w| w.tabs.iter())
        .find(|t| t.id == tab_id)
        .ok_or_else(|| {
            LayoutError::unsupported(format!(
                "tab {tab_id} is a tab of its own terminal: it has no splits"
            ))
        })?;
    let tab_leaves = leaves(&tab.root);
    if !tab_leaves.iter().any(|l| l == target_id) {
        return Err(LayoutError::pane_not_found(format!(
            "pane {target_id} not found in tab {}",
            tab.id
        )));
    }
    if target_id == pane_id {
        return Ok(Edited {
            layout: None,
            reason: Some("same_pane".to_string()),
        });
    }
    if !tab_leaves.iter().any(|l| l == pane_id) {
        return Ok(Edited {
            layout: None,
            reason: Some("cross_tab".to_string()),
        });
    }
    let root = split_leaf(&tab.root, target_id, pane_id, split);
    let next = root.map(|r| {
        with_tab(
            layout,
            &tab.id,
            TabPatch {
                root: Some(r),
                zoomed: Some(None),
                ..TabPatch::default()
            },
        )
    });
    Ok(Edited {
        layout: next,
        reason: None,
    })
}

/// Swaps `source` with `target` or its neighbour toward `direction` within the same tab.
pub fn swap_edit(
    layout: &OvisLayout,
    source: &str,
    target: Option<&str>,
    direction: Option<PaneDirection>,
) -> Result<SwapEdited, LayoutError> {
    let tab = tab_holding(layout, source)?;
    let other = match direction {
        Some(dir) => neighbour(&tab.root, source, dir),
        None => target.map(ToString::to_string),
    };
    let Some(other_id) = other else {
        return Ok(SwapEdited {
            layout: None,
            reason: Some("no_neighbor".to_string()),
            target: None,
        });
    };
    if other_id == source {
        return Ok(SwapEdited {
            layout: None,
            reason: Some("same_pane".to_string()),
            target: Some(other_id),
        });
    }
    if !leaves(&tab.root).iter().any(|l| l == &other_id) {
        return Ok(SwapEdited {
            layout: None,
            reason: Some("cross_tab".to_string()),
            target: Some(other_id),
        });
    }
    let next = with_tab(
        layout,
        &tab.id,
        TabPatch {
            root: Some(swap_leaves(&tab.root, source, &other_id)),
            ..TabPatch::default()
        },
    );
    Ok(SwapEdited {
        layout: Some(next),
        reason: None,
        target: Some(other_id),
    })
}

/// Sets the split ratio at `path` inside `tab_id`.
#[must_use]
pub fn ratio_edit(layout: &OvisLayout, tab_id: &str, path: &[bool], ratio: f64) -> Edited {
    let tab = layout
        .workspaces
        .iter()
        .flat_map(|w| w.tabs.iter())
        .find(|t| t.id == tab_id);
    let root = tab.and_then(|t| set_ratio(&t.root, path, ratio));
    match root {
        Some(r) => Edited {
            layout: Some(with_tab(
                layout,
                tab_id,
                TabPatch {
                    root: Some(r),
                    ..TabPatch::default()
                },
            )),
            reason: None,
        },
        None => Edited {
            layout: None,
            reason: Some("split_not_found".to_string()),
        },
    }
}

/// Resizes `pane_id`'s border toward `direction` by `amount`.
pub fn resize_edit(
    layout: &OvisLayout,
    pane_id: &str,
    direction: PaneDirection,
    amount: f64,
) -> Result<Edited, LayoutError> {
    let tab = tab_holding(layout, pane_id)?;
    let root = resize_leaf(&tab.root, pane_id, direction, amount);
    Ok(match root {
        Some(r) => Edited {
            layout: Some(with_tab(
                layout,
                &tab.id,
                TabPatch {
                    root: Some(r),
                    ..TabPatch::default()
                },
            )),
            reason: None,
        },
        None => Edited {
            layout: None,
            reason: Some("unchanged".to_string()),
        },
    })
}

/// Toggles or sets zoom on `pane_id`'s tab.
pub fn zoom_edit(
    layout: &OvisLayout,
    pane_id: &str,
    mode: ZoomMode,
) -> Result<Edited, LayoutError> {
    let tab = tab_holding(layout, pane_id)?;
    if leaves(&tab.root).len() < 2 {
        return Ok(Edited {
            layout: None,
            reason: Some("single_pane".to_string()),
        });
    }
    let on = match mode {
        ZoomMode::Toggle => tab.zoomed.is_none(),
        ZoomMode::On => true,
        ZoomMode::Off => false,
    };
    if on && tab.zoomed.as_deref() == Some(pane_id) {
        return Ok(Edited {
            layout: None,
            reason: Some("already_zoomed".to_string()),
        });
    }
    if !on && tab.zoomed.is_none() {
        return Ok(Edited {
            layout: None,
            reason: Some("already_unzoomed".to_string()),
        });
    }
    let next_zoom = if on { Some(pane_id.to_string()) } else { None };
    Ok(Edited {
        layout: Some(with_tab(
            layout,
            &tab.id,
            TabPatch {
                zoomed: Some(next_zoom),
                ..TabPatch::default()
            },
        )),
        reason: None,
    })
}

/// Enables or disables right-click mouse passthrough for `pane_id`.
pub fn passthrough_edit(
    layout: &OvisLayout,
    pane_id: &str,
    on: bool,
) -> Result<Edited, LayoutError> {
    let tab = tab_holding(layout, pane_id)?;
    let now = tab.passthrough.as_deref().unwrap_or(&[]);
    let has = now.iter().any(|p| p == pane_id);
    if has == on {
        return Ok(Edited {
            layout: None,
            reason: Some(if on { "already_on" } else { "already_off" }.to_string()),
        });
    }
    let next: Vec<String> = if on {
        let mut v = now.to_vec();
        v.push(pane_id.to_string());
        v
    } else {
        now.iter()
            .filter(|p| p.as_str() != pane_id)
            .cloned()
            .collect()
    };
    let next_opt = if next.is_empty() { None } else { Some(next) };
    Ok(Edited {
        layout: Some(with_tab(
            layout,
            &tab.id,
            TabPatch {
                passthrough: Some(next_opt),
                ..TabPatch::default()
            },
        )),
        reason: None,
    })
}

/// Collapses or expands a repository workspace's worktree group in the sidebar.
#[must_use]
pub fn collapse_edit(layout: &OvisLayout, workspace_id: &str, on: bool) -> Edited {
    let Some(ws) = layout.workspaces.iter().find(|w| w.id == workspace_id) else {
        return Edited {
            layout: None,
            reason: Some("workspace_not_found".to_string()),
        };
    };
    let is_collapsed = ws.collapsed == Some(true);
    if is_collapsed == on {
        return Edited {
            layout: None,
            reason: Some(
                if on {
                    "already_collapsed"
                } else {
                    "already_expanded"
                }
                .to_string(),
            ),
        };
    }
    let workspaces = layout
        .workspaces
        .iter()
        .map(|candidate| {
            if candidate.id == workspace_id {
                crate::layout_doc::WorkspaceLayout {
                    id: candidate.id.clone(),
                    tabs: candidate.tabs.clone(),
                    collapsed: if on { Some(true) } else { None },
                }
            } else {
                candidate.clone()
            }
        })
        .collect();
    Edited {
        layout: Some(OvisLayout {
            schema: layout.schema,
            workspaces,
        }),
        reason: None,
    }
}

/// Reorders `tab_id` within `workspace_id` to `insert_index` in `siblings`.
pub fn tab_order_edit(
    layout: &OvisLayout,
    workspace_id: &str,
    tab_id: &str,
    siblings: &[String],
    insert_index: i64,
) -> Result<Edited, LayoutError> {
    let ws = layout
        .workspaces
        .iter()
        .find(|w| w.id == workspace_id)
        .filter(|w| w.tabs.iter().any(|t| t.id == tab_id))
        .ok_or_else(|| {
            LayoutError::unsupported(format!(
                "tab {tab_id} follows the terminal that started it: it has no place of its own"
            ))
        })?;
    let ordered: HashSet<&str> = ws.tabs.iter().map(|t| t.id.as_str()).collect();
    let anchor = anchor_of(siblings, tab_id, insert_index, &ordered)?;
    let reordered = move_before(&ws.tabs, tab_id, anchor.as_deref(), |t| t.id.as_str())?;
    let workspaces = layout
        .workspaces
        .iter()
        .map(|candidate| {
            if candidate.id == workspace_id {
                crate::layout_doc::WorkspaceLayout {
                    id: candidate.id.clone(),
                    tabs: reordered.clone(),
                    collapsed: candidate.collapsed,
                }
            } else {
                candidate.clone()
            }
        })
        .collect();
    Ok(Edited {
        layout: Some(OvisLayout {
            schema: layout.schema,
            workspaces,
        }),
        reason: None,
    })
}

/// Reorders `workspace_id` among `listed` workspaces to `insert_index`.
pub fn workspace_order_edit(
    layout: &OvisLayout,
    workspace_id: &str,
    listed: &[String],
    insert_index: i64,
) -> Result<Edited, LayoutError> {
    if !layout.workspaces.iter().any(|w| w.id == workspace_id) {
        return Err(LayoutError::unsupported(format!(
            "workspace {workspace_id} holds no tab Ovis places"
        )));
    }
    let ordered: HashSet<&str> = layout.workspaces.iter().map(|w| w.id.as_str()).collect();
    let anchor = anchor_of(listed, workspace_id, insert_index, &ordered)?;
    let workspaces = move_before(&layout.workspaces, workspace_id, anchor.as_deref(), |w| {
        w.id.as_str()
    })?;
    Ok(Edited {
        layout: Some(OvisLayout {
            schema: layout.schema,
            workspaces,
        }),
        reason: None,
    })
}

/// Destination metadata for a new or existing tab of a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewTab {
    pub space: String,
    pub tab: String,
    pub workspace_name: String,
    #[serde(default)]
    pub worktree: IndexMap<String, String>,
}

/// Where a newly started shell should be placed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ShellPlace {
    Workspace {
        space: String,
        tab: String,
        #[serde(default)]
        name: Option<String>,
    },
    Tab {
        space: String,
        tab: String,
        #[serde(rename = "workspaceName")]
        workspace_name: String,
        #[serde(default)]
        worktree: IndexMap<String, String>,
        #[serde(default)]
        name: Option<String>,
    },
    Other {
        #[serde(default)]
        name: Option<String>,
    },
}

/// Computes the terminal labels for starting a new shell at `place`.
#[must_use]
pub fn new_shell_labels(place: &ShellPlace) -> IndexMap<String, String> {
    let mut labels = IndexMap::new();
    match place {
        ShellPlace::Workspace { space, tab, name } => {
            labels.insert(SPACE_LABEL.to_string(), space.clone());
            labels.insert(TAB_LABEL.to_string(), tab.clone());
            if let Some(n) = name
                && !n.is_empty()
            {
                labels.insert(WORKSPACE_NAME_LABEL.to_string(), n.clone());
            }
        }
        ShellPlace::Tab {
            space,
            tab,
            workspace_name,
            worktree,
            name,
        } => {
            labels.insert(SPACE_LABEL.to_string(), space.clone());
            labels.insert(TAB_LABEL.to_string(), tab.clone());
            labels.insert(WORKSPACE_NAME_LABEL.to_string(), workspace_name.clone());
            for (k, v) in worktree {
                labels.insert(k.clone(), v.clone());
            }
            if let Some(n) = name
                && !n.is_empty()
            {
                labels.insert(TAB_NAME_LABEL.to_string(), n.clone());
            }
        }
        ShellPlace::Other { name } => {
            if let Some(n) = name
                && !n.is_empty()
            {
                labels.insert(TAB_NAME_LABEL.to_string(), n.clone());
            }
        }
    }
    labels
}

/// Target of a close operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CloseTarget {
    Pane { pane: String },
    Tab { tab: String },
    Workspace { workspace: String, group: bool },
}

/// Resolves all terminal/pane IDs that closing `target` will end.
pub fn close_targets(
    shown: &SessionSnapshot,
    target: &CloseTarget,
) -> Result<Vec<String>, LayoutError> {
    match target {
        CloseTarget::Pane { pane } => {
            let found = shown
                .panes
                .iter()
                .find(|p| p.pane_id == *pane)
                .ok_or_else(|| LayoutError::pane_not_found(format!("pane {pane} not found")))?;
            Ok(vec![found.pane_id.clone()])
        }
        CloseTarget::Tab { tab } => {
            let panes: Vec<String> = shown
                .panes
                .iter()
                .filter(|p| p.tab_id == *tab)
                .map(|p| p.pane_id.clone())
                .collect();
            if panes.is_empty() {
                return Err(LayoutError::tab_not_found(format!("tab {tab} not found")));
            }
            Ok(panes)
        }
        CloseTarget::Workspace { workspace, group } => {
            let panes: Vec<String> = shown
                .panes
                .iter()
                .filter(|p| p.workspace_id == *workspace)
                .map(|p| p.pane_id.clone())
                .collect();
            if panes.is_empty() {
                return Err(LayoutError::workspace_not_found(format!(
                    "workspace {workspace} not found"
                )));
            }
            let facts = shown
                .workspaces
                .iter()
                .find(|w| w.workspace_id == *workspace)
                .and_then(|w| w.worktree.as_ref());
            let linked_ws: Vec<&str> = match facts {
                Some(f) if !f.is_linked_worktree => shown
                    .workspaces
                    .iter()
                    .filter(|c| {
                        c.workspace_id != *workspace
                            && c.worktree
                                .as_ref()
                                .is_some_and(|wt| wt.repo_key == f.repo_key)
                    })
                    .map(|c| c.workspace_id.as_str())
                    .collect(),
                _ => Vec::new(),
            };
            if !linked_ws.is_empty() && !group {
                return Err(LayoutError::workspace_group_close_required(format!(
                    "workspace {workspace} has open worktree workspaces: close the group"
                )));
            }
            let mut all = panes;
            for p in &shown.panes {
                if linked_ws.contains(&p.workspace_id.as_str()) {
                    all.push(p.pane_id.clone());
                }
            }
            Ok(all)
        }
    }
}

/// Target of a rename operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RenameTarget {
    Workspace { workspace: String, name: String },
    Tab { tab: String, name: String },
    Pane { pane: String, name: Option<String> },
}

/// Terminal addresses and label updates produced by `rename_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenamePlan {
    pub addresses: Vec<String>,
    pub labels: IndexMap<String, String>,
}

/// Computes the terminal label updates required to rename a workspace, tab, or pane.
pub fn rename_plan(
    shown: &SessionSnapshot,
    target: &RenameTarget,
) -> Result<RenamePlan, LayoutError> {
    match target {
        RenameTarget::Workspace { workspace, name } => {
            let addresses: Vec<String> = shown
                .panes
                .iter()
                .filter(|p| p.workspace_id == *workspace)
                .map(|p| p.pane_id.clone())
                .collect();
            if addresses.is_empty() {
                return Err(LayoutError::workspace_not_found(format!(
                    "workspace {workspace} not found"
                )));
            }
            let mut labels = IndexMap::new();
            labels.insert(WORKSPACE_NAME_LABEL.to_string(), name.clone());
            Ok(RenamePlan { addresses, labels })
        }
        RenameTarget::Tab { tab, name } => {
            let addresses: Vec<String> = shown
                .panes
                .iter()
                .filter(|p| p.tab_id == *tab)
                .map(|p| p.pane_id.clone())
                .collect();
            if addresses.is_empty() {
                return Err(LayoutError::tab_not_found(format!("tab {tab} not found")));
            }
            let mut labels = IndexMap::new();
            labels.insert(TAB_NAME_LABEL.to_string(), name.clone());
            Ok(RenamePlan { addresses, labels })
        }
        RenameTarget::Pane { pane, name } => {
            if !shown.panes.iter().any(|p| p.pane_id == *pane) {
                return Err(LayoutError::pane_not_found(format!(
                    "pane {pane} not found"
                )));
            }
            let mut labels = IndexMap::new();
            labels.insert(
                PANE_NAME_LABEL.to_string(),
                name.clone().unwrap_or_default(),
            );
            Ok(RenamePlan {
                addresses: vec![pane.clone()],
                labels,
            })
        }
    }
}

/// Computes the terminal labels that move a pane to `place` (or `Other terminals` when `None`).
#[must_use]
pub fn move_labels(place: Option<&NewTab>, tab_name: &str) -> IndexMap<String, String> {
    let mut labels = IndexMap::new();
    match place {
        None => {
            labels.insert(SPACE_LABEL.to_string(), String::new());
            labels.insert(TAB_LABEL.to_string(), String::new());
            labels.insert(WORKSPACE_NAME_LABEL.to_string(), String::new());
            labels.insert(WORKTREE_LABEL.to_string(), String::new());
        }
        Some(p) => {
            labels.insert(SPACE_LABEL.to_string(), p.space.clone());
            labels.insert(TAB_LABEL.to_string(), p.tab.clone());
            labels.insert(WORKSPACE_NAME_LABEL.to_string(), p.workspace_name.clone());
            labels.insert(WORKTREE_LABEL.to_string(), String::new());
            for (k, v) in &p.worktree {
                labels.insert(k.clone(), v.clone());
            }
        }
    }
    labels.insert(TAB_NAME_LABEL.to_string(), tab_name.to_string());
    labels
}

/// Snapshot view together with whether Ovis owns the layout (`owns_layout`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutView {
    pub shown: SessionSnapshot,
    pub own: bool,
}

/// Document response from `doc.get`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DocValue {
    pub value: Option<Value>,
    pub version: u64,
}

/// Parameters for `terminal.run`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunTerminalParams {
    pub keep: bool,
    pub labels: IndexMap<String, String>,
    pub cwd: Option<String>,
    pub env: Option<IndexMap<String, String>>,
}

/// Abstraction over a `herdr-core` JSON-RPC client so `edit_layout`, `read_core`, and `LayoutStore`
/// can run against real or in-memory backends without any async runtime or network dependency.
pub trait HcClient {
    fn hello(&self) -> Result<HelloInfo, LayoutError>;
    fn doc_get(&self, name: &str) -> Result<DocValue, LayoutError>;
    fn doc_set(&self, name: &str, value: &Value, version: u64) -> Result<(), LayoutError>;
    fn terminal_list(&self, all: bool) -> Result<Vec<HcTerminal>, LayoutError>;
    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), LayoutError>;
    fn terminal_kill(&self, terminal: &str) -> Result<(), LayoutError>;
    fn terminal_rm(&self, terminal: &str) -> Result<(), LayoutError>;
    fn terminal_run(&self, params: &RunTerminalParams) -> Result<String, LayoutError>;
    fn server_status(&self) -> Result<Value, LayoutError> {
        Err(LayoutError::unsupported("server.status not implemented"))
    }
}

/// Reads `ovis-layout`, applies `change`, and writes back with 1 retry on optimistic version conflict.
pub fn edit_layout<C, F>(hc: &C, mut change: F) -> Result<EditOutcome, LayoutError>
where
    C: HcClient,
    F: FnMut(&OvisLayout) -> Result<Edited, LayoutError>,
{
    if !layout_calls(&hc.hello()?) {
        return Err(LayoutError::unsupported(
            "this herdr-core keeps no documents Ovis can write",
        ));
    }
    for attempt in 0..2 {
        let doc = hc.doc_get(OVIS_LAYOUT_DOC)?;
        let terminals = hc.terminal_list(false)?;
        let app = hc.doc_get(LAYOUT_DOC)?;
        if !owns_layout(app.value.as_ref()) {
            return Err(LayoutError::unsupported(
                "the Herdr app arranges this core's workspaces, tabs and panes",
            ));
        }
        if foreign_layout(doc.value.as_ref()) {
            return Err(LayoutError::unsupported(
                "a newer Ovis keeps this core's layout",
            ));
        }
        let reconciled = kept_layout(&terminals, doc.value.as_ref());
        let edited = change(&reconciled)?;
        let Some(next_layout) = edited.layout else {
            return Ok(EditOutcome {
                changed: false,
                reason: edited.reason,
            });
        };
        let encoded = serde_json::to_value(&next_layout)?;
        match hc.doc_set(OVIS_LAYOUT_DOC, &encoded, doc.version) {
            Ok(()) => {
                return Ok(EditOutcome {
                    changed: true,
                    reason: edited.reason,
                });
            }
            Err(LayoutError::Conflict { .. }) if attempt == 0 => continue,
            Err(err) => return Err(err),
        }
    }
    Err(LayoutError::conflict(
        "layout document conflict persisted after retry",
    ))
}

/// Extracts a `LogoutWarning` from a `server.status` response object (`shared/logout-warning.ts`).
#[must_use]
pub fn logout_warning_of(fields: &Value) -> Option<LogoutWarning> {
    let obj = fields.as_object()?;
    if obj
        .get("keeps_running_after_logout")
        .and_then(Value::as_bool)
        != Some(false)
    {
        return None;
    }
    let linger_user = obj
        .get("logout_linger_user")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    Some(LogoutWarning { linger_user })
}

/// Options for `read_core`.
pub struct ReadOptions<'a> {
    pub first_turn: Option<FirstTurnFn<'a>>,
    pub session_of: Option<SessionOfFn<'a>>,
    pub host: CoreHost,
    pub all: bool,
}

/// Output of `read_core`.
#[derive(Debug, Clone, PartialEq)]
pub struct CoreReadResult {
    pub view: LayoutView,
    pub terminals: Vec<HcTerminal>,
}

/// Reads the core once into a `SessionSnapshot`, `owns_layout` flag, and raw terminal list.
pub fn read_core<C: HcClient>(
    hc: &C,
    read: &ReadOptions<'_>,
) -> Result<CoreReadResult, LayoutError> {
    let hello = hc.hello()?;
    let terminals = hc.terminal_list(read.all)?;
    let app = hc.doc_get(LAYOUT_DOC)?;
    let ovis = hc.doc_get(OVIS_LAYOUT_DOC)?;

    let warning = if read.host == CoreHost::Elsewhere || !semver_at_least(&hello.version, 0, 1, 21)
    {
        None
    } else if !hello.methods.iter().any(|m| m == "server.status") {
        hello.logout_warning.clone()
    } else {
        match hc.server_status() {
            Ok(status) => logout_warning_of(&status),
            Err(_) => hello.logout_warning.clone(),
        }
    };

    let timed = status_time_supported(&hello.version);
    let effective_terminals: Vec<HcTerminal> = if timed {
        terminals.clone()
    } else {
        terminals
            .iter()
            .map(|t| {
                let mut cloned = t.clone();
                cloned.status_ms = None;
                cloned
            })
            .collect()
    };

    let mut shown = build_snapshot(
        &effective_terminals,
        app.value.as_ref(),
        &hello.version,
        SnapshotOptions {
            first_turn: read.first_turn,
            ovis_doc: ovis.value.as_ref(),
            session_of: read.session_of,
            host: Some(read.host),
        },
    );
    shown.logout_warning = warning;

    Ok(CoreReadResult {
        view: LayoutView {
            shown,
            own: owns_layout(app.value.as_ref()),
        },
        terminals,
    })
}

/// Options for starting a new shell via `LayoutStore`.
#[derive(Debug, Clone, Default)]
pub struct NewShell {
    pub cwd: Option<String>,
    pub env: Option<IndexMap<String, String>>,
    pub labels: Option<IndexMap<String, String>>,
}

/// Result of `LayoutStore::start_shell` / `create_workspace` / `create_tab`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedShell {
    pub workspace: WorkspaceInfo,
    pub tab: TabInfo,
    pub root_pane: HerdrPane,
}

/// Per-terminal outcome returned by `LayoutStore::end_each`.
#[derive(Debug)]
pub enum EndResult {
    Removed {
        terminal: String,
    },
    Failed {
        terminal: String,
        step: &'static str,
        error: LayoutError,
    },
}

/// High-level writer of Ovis's layout on a `herdr-core` instance (`layout-ops.ts` `LayoutStore`).
pub struct LayoutStore<'a, C: HcClient> {
    hc: &'a C,
    host: CoreHost,
    id_gen: Box<dyn Fn() -> String + 'a>,
    terminal_env: Option<IndexMap<String, String>>,
}

impl<'a, C: HcClient> LayoutStore<'a, C> {
    /// Creates a new `LayoutStore` using the default `new_layout_id` generator.
    #[must_use]
    pub fn new(hc: &'a C, host: CoreHost) -> Self {
        Self {
            hc,
            host,
            id_gen: Box::new(new_layout_id),
            terminal_env: None,
        }
    }

    /// Overrides the workspace/tab ID generator (useful for deterministic tests).
    #[must_use]
    pub fn with_id_generator(mut self, id_gen: impl Fn() -> String + 'a) -> Self {
        self.id_gen = Box::new(id_gen);
        self
    }

    /// Configures base environment variables injected into every started shell.
    #[must_use]
    pub fn with_terminal_env(mut self, env: IndexMap<String, String>) -> Self {
        self.terminal_env = Some(env);
        self
    }

    fn snapshot(&self) -> Result<LayoutView, LayoutError> {
        Ok(read_core(
            self.hc,
            &ReadOptions {
                first_turn: None,
                session_of: None,
                host: self.host,
                all: false,
            },
        )?
        .view)
    }

    fn live_terminal(&self, address: &str) -> Result<HcTerminal, LayoutError> {
        self.hc
            .terminal_list(false)?
            .into_iter()
            .find(|t| t.address == address && t.state == "live")
            .ok_or_else(|| LayoutError::pane_not_found(format!("pane {address} not found")))
    }

    /// Reads the snapshot and rejects if the Herdr desktop app owns the layout.
    pub fn own_layout(&self) -> Result<SessionSnapshot, LayoutError> {
        let view = self.snapshot()?;
        if !view.own {
            return Err(LayoutError::unsupported(
                "the Herdr app arranges this core's workspaces, tabs and panes",
            ));
        }
        Ok(view.shown)
    }

    /// Applies `labels` to every terminal in `addresses`.
    pub fn label(
        &self,
        addresses: &[String],
        labels: &IndexMap<String, String>,
    ) -> Result<(), LayoutError> {
        for addr in addresses {
            self.hc.terminal_label(addr, labels)?;
        }
        Ok(())
    }

    /// Kills (unless in `finished`) and removes every terminal, returning per-terminal outcomes.
    #[must_use]
    pub fn end_each(&self, addresses: &[String], finished: &HashSet<String>) -> Vec<EndResult> {
        addresses
            .iter()
            .map(|terminal| {
                if !finished.contains(terminal)
                    && let Err(error) = self.hc.terminal_kill(terminal)
                {
                    return EndResult::Failed {
                        terminal: terminal.clone(),
                        step: "kill",
                        error,
                    };
                }
                if let Err(error) = self.hc.terminal_rm(terminal) {
                    return EndResult::Failed {
                        terminal: terminal.clone(),
                        step: "rm",
                        error,
                    };
                }
                EndResult::Removed {
                    terminal: terminal.clone(),
                }
            })
            .collect()
    }

    /// Ends every terminal in `addresses`, returning the first failure if any.
    pub fn end(&self, addresses: &[String], finished: &HashSet<String>) -> Result<(), LayoutError> {
        for outcome in self.end_each(addresses, finished) {
            if let EndResult::Failed { error, .. } = outcome {
                return Err(error);
            }
        }
        Ok(())
    }

    fn run_shell(
        &self,
        labels: IndexMap<String, String>,
        cwd: Option<String>,
        env: Option<IndexMap<String, String>>,
    ) -> Result<String, LayoutError> {
        let mut merged_env = self.terminal_env.clone().unwrap_or_default();
        if let Some(extra) = env {
            for (k, v) in extra {
                merged_env.insert(k, v);
            }
        }
        let mut final_labels = IndexMap::new();
        final_labels.insert(SEEN_LABEL.to_string(), "0".to_string());
        for (k, v) in labels {
            final_labels.insert(k, v);
        }
        final_labels.insert(OWNER_LABEL.to_string(), "user".to_string());

        self.hc.terminal_run(&RunTerminalParams {
            keep: true,
            labels: final_labels,
            cwd,
            env: if merged_env.is_empty() {
                None
            } else {
                Some(merged_env)
            },
        })
    }

    /// Starts a shell and reads it back from the subsequent snapshot.
    pub fn start_shell(
        &self,
        labels: IndexMap<String, String>,
        cwd: Option<String>,
        env: Option<IndexMap<String, String>>,
    ) -> Result<StartedShell, LayoutError> {
        let address = self.run_shell(labels, cwd, env)?;
        let shown = self.snapshot()?.shown;
        let root_pane = shown.panes.iter().find(|p| p.pane_id == address).cloned();
        let tab = root_pane
            .as_ref()
            .and_then(|rp| shown.tabs.iter().find(|t| t.tab_id == rp.tab_id).cloned());
        let workspace = root_pane.as_ref().and_then(|rp| {
            shown
                .workspaces
                .iter()
                .find(|w| w.workspace_id == rp.workspace_id)
                .cloned()
        });
        match (workspace, tab, root_pane) {
            (Some(workspace), Some(tab), Some(root_pane)) => Ok(StartedShell {
                workspace,
                tab,
                root_pane,
            }),
            _ => Err(LayoutError::internal(format!(
                "hc started {address}, but it is not in the snapshot"
            ))),
        }
    }

    /// Extracts the raw `ovis.worktree` label for a workspace if present and valid.
    pub fn worktree_label_of(
        &self,
        shown: &SessionSnapshot,
        workspace_id: &str,
    ) -> Result<IndexMap<String, String>, LayoutError> {
        let has_wt = shown
            .workspaces
            .iter()
            .find(|w| w.workspace_id == workspace_id)
            .and_then(|w| w.worktree.as_ref())
            .is_some();
        if !has_wt {
            return Ok(IndexMap::new());
        }
        for pane in shown
            .panes
            .iter()
            .filter(|p| p.workspace_id == workspace_id)
        {
            let term = self.live_terminal(&pane.pane_id)?;
            if let Some(raw) = term.labels.as_ref().and_then(|l| l.get(WORKTREE_LABEL)) {
                let mut probe = IndexMap::new();
                probe.insert(WORKTREE_LABEL.to_string(), raw.clone());
                if worktree_of_labels(Some(&probe)).is_some() {
                    return Ok(probe);
                }
            }
        }
        Ok(IndexMap::new())
    }

    /// Applies one edit to `ovis-layout`.
    pub fn edit<F>(&self, change: F) -> Result<EditOutcome, LayoutError>
    where
        F: FnMut(&OvisLayout) -> Result<Edited, LayoutError>,
    {
        edit_layout(self.hc, change)
    }

    /// Creates a new workspace and returns its workspace, tab, and root pane.
    pub fn create_workspace(
        &self,
        name: Option<String>,
        shell: NewShell,
    ) -> Result<StartedShell, LayoutError> {
        let mut labels = new_shell_labels(&ShellPlace::Workspace {
            space: (self.id_gen)(),
            tab: (self.id_gen)(),
            name,
        });
        if let Some(extra) = shell.labels {
            for (k, v) in extra {
                labels.insert(k, v);
            }
        }
        self.start_shell(labels, shell.cwd, shell.env)
    }

    /// Creates a new tab inside `workspace_id` (or `OTHER_WORKSPACE_ID`).
    pub fn create_tab(
        &self,
        workspace_id: &str,
        name: Option<String>,
        shell: NewShell,
    ) -> Result<StartedShell, LayoutError> {
        let shown = self.snapshot()?.shown;
        let ws = shown
            .workspaces
            .iter()
            .find(|w| w.workspace_id == workspace_id);
        if ws.is_none() && workspace_id != OTHER_WORKSPACE_ID {
            return Err(LayoutError::workspace_not_found(format!(
                "workspace {workspace_id} not found"
            )));
        }
        let worked = shown
            .panes
            .iter()
            .find(|p| p.workspace_id == workspace_id)
            .and_then(|p| p.cwd.as_deref())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let folder = shell.cwd.or(worked);
        let place = if workspace_id == OTHER_WORKSPACE_ID {
            ShellPlace::Other { name }
        } else {
            let ws_label = ws.map(|w| w.label.clone()).unwrap_or_default();
            ShellPlace::Tab {
                space: workspace_id.to_string(),
                tab: (self.id_gen)(),
                workspace_name: ws_label,
                worktree: self.worktree_label_of(&shown, workspace_id)?,
                name,
            }
        };
        let mut labels = new_shell_labels(&place);
        if let Some(extra) = shell.labels {
            for (k, v) in extra {
                labels.insert(k, v);
            }
        }
        self.start_shell(labels, folder, shell.env)
    }

    /// Resolves close targets while refusing whole-workspace close on `OTHER_WORKSPACE_ID`.
    pub fn ends_of(
        &self,
        shown: &SessionSnapshot,
        target: &CloseTarget,
    ) -> Result<Vec<String>, LayoutError> {
        if let CloseTarget::Workspace { workspace, .. } = target
            && workspace == OTHER_WORKSPACE_ID
        {
            return Err(LayoutError::unsupported(
                "Other terminals holds terminals no workspace made: close them one by one",
            ));
        }
        close_targets(shown, target)
    }

    /// Closes a pane, tab, or workspace.
    pub fn close(&self, target: &CloseTarget) -> Result<(), LayoutError> {
        let shown = self.snapshot()?.shown;
        let targets = self.ends_of(&shown, target)?;
        self.end(&targets, &HashSet::new())
    }

    /// Renames a workspace, tab, or pane.
    pub fn rename(&self, target: &RenameTarget) -> Result<(), LayoutError> {
        if let RenameTarget::Workspace { workspace, .. } = target
            && workspace == OTHER_WORKSPACE_ID
        {
            return Err(LayoutError::unsupported(
                "Other terminals holds terminals no workspace made: it has no name to change",
            ));
        }
        let shown = self.own_layout()?;
        let plan = rename_plan(&shown, target)?;
        self.label(&plan.addresses, &plan.labels)
    }

    /// Splits `pane_id` in `direction` by starting a new shell and updating `ovis-layout`.
    pub fn split(
        &self,
        pane_id: &str,
        direction: SplitDirection,
        cwd: Option<String>,
        extra_labels: Option<IndexMap<String, String>>,
    ) -> Result<HerdrPane, LayoutError> {
        let shown = self.own_layout()?;
        let pane = shown
            .panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .ok_or_else(|| LayoutError::pane_not_found(format!("pane {pane_id} not found")))?;
        let held = self.live_terminal(pane_id)?.labels.unwrap_or_default();
        if held.get(SPACE_LABEL).map(String::as_str) != Some(pane.workspace_id.as_str())
            || held.get(TAB_LABEL).map(String::as_str) != Some(pane.tab_id.as_str())
        {
            return Err(LayoutError::unsupported(format!(
                "pane {pane_id} is in a tab of its own terminal: it does not split"
            )));
        }
        if !layout_calls(&self.hc.hello()?) {
            return Err(LayoutError::unsupported(
                "this herdr-core keeps no documents Ovis can write",
            ));
        }
        if foreign_layout(self.hc.doc_get(OVIS_LAYOUT_DOC)?.value.as_ref()) {
            return Err(LayoutError::unsupported(
                "a newer Ovis keeps this core's layout",
            ));
        }
        let mut labels = IndexMap::new();
        labels.insert(SPACE_LABEL.to_string(), pane.workspace_id.clone());
        labels.insert(TAB_LABEL.to_string(), pane.tab_id.clone());
        if let Some(ws_name) = shown
            .workspaces
            .iter()
            .find(|w| w.workspace_id == pane.workspace_id)
            .map(|w| w.label.as_str())
            .filter(|s| !s.is_empty())
        {
            labels.insert(WORKSPACE_NAME_LABEL.to_string(), ws_name.to_string());
        }
        if let Some(tab_name) = held.get(TAB_NAME_LABEL).filter(|s| !s.is_empty()) {
            labels.insert(TAB_NAME_LABEL.to_string(), tab_name.clone());
        }
        if let Some(wt) = held.get(WORKTREE_LABEL).filter(|s| !s.is_empty()) {
            labels.insert(WORKTREE_LABEL.to_string(), wt.clone());
        }
        if let Some(extra) = extra_labels {
            for (k, v) in extra {
                labels.insert(k, v);
            }
        }
        let folder = cwd.or_else(|| pane.cwd.clone());
        let started = self.start_shell(labels, folder, None)?;
        if let Err(err) =
            self.edit(|layout| split_edit(layout, pane_id, &started.root_pane.pane_id, direction))
        {
            let dir_word = match direction {
                SplitDirection::Right => "right of",
                SplitDirection::Down => "below",
            };
            return Err(LayoutError::layout_not_saved(format!(
                "pane {} started, but could not be placed {dir_word} {pane_id} ({}); it shows at the right of the tab",
                started.root_pane.pane_id,
                err.message()
            )));
        }
        Ok(started.root_pane)
    }

    /// Moves `tab_id` within its workspace to `insert_index`.
    pub fn move_tab(
        &self,
        tab_id: &str,
        insert_index: i64,
    ) -> Result<(EditOutcome, String), LayoutError> {
        let shown = self.own_layout()?;
        let tab = shown
            .tabs
            .iter()
            .find(|t| t.tab_id == tab_id)
            .ok_or_else(|| LayoutError::tab_not_found(format!("tab {tab_id} not found")))?;
        let siblings: Vec<String> = shown
            .tabs
            .iter()
            .filter(|t| t.workspace_id == tab.workspace_id)
            .map(|t| t.tab_id.clone())
            .collect();
        let outcome = self.edit(|layout| {
            tab_order_edit(layout, &tab.workspace_id, tab_id, &siblings, insert_index)
        })?;
        Ok((outcome, tab.workspace_id.clone()))
    }

    /// Moves `workspace_id` among workspaces to `insert_index` (`OTHER_WORKSPACE_ID` stays last).
    pub fn move_workspace(
        &self,
        workspace_id: &str,
        insert_index: i64,
    ) -> Result<EditOutcome, LayoutError> {
        if workspace_id == OTHER_WORKSPACE_ID {
            return Err(LayoutError::unsupported("Other terminals stays last"));
        }
        let shown = self.own_layout()?;
        if !shown
            .workspaces
            .iter()
            .any(|w| w.workspace_id == workspace_id)
        {
            return Err(LayoutError::workspace_not_found(format!(
                "workspace {workspace_id} not found"
            )));
        }
        let listed: Vec<String> = shown
            .workspaces
            .iter()
            .map(|w| w.workspace_id.clone())
            .collect();
        self.edit(|layout| workspace_order_edit(layout, workspace_id, &listed, insert_index))
    }

    /// Moves `pane_id` to a new tab of `workspace_id` (or `OTHER_WORKSPACE_ID`), returning its prior `HerdrPane`.
    pub fn move_to_new_tab(
        &self,
        pane_id: &str,
        workspace_id: &str,
        tab_name: &str,
    ) -> Result<HerdrPane, LayoutError> {
        let before = self.own_layout()?;
        let pane = before
            .panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .cloned()
            .ok_or_else(|| LayoutError::pane_not_found(format!("pane {pane_id} not found")))?;
        let ws = before
            .workspaces
            .iter()
            .find(|w| w.workspace_id == workspace_id);
        if ws.is_none() && workspace_id != OTHER_WORKSPACE_ID {
            return Err(LayoutError::workspace_not_found(format!(
                "workspace {workspace_id} not found"
            )));
        }
        if workspace_id == OTHER_WORKSPACE_ID {
            let parent = self.live_terminal(pane_id)?.parent;
            if let Some(ref parent_id) = parent
                && parent_id != pane_id
                && before.panes.iter().any(|p| p.pane_id == *parent_id)
            {
                return Err(LayoutError::unsupported(format!(
                    "pane {pane_id} shows under the terminal that started it: it cannot go to Other terminals"
                )));
            }
        }
        let place = if workspace_id == OTHER_WORKSPACE_ID {
            None
        } else {
            Some(NewTab {
                space: workspace_id.to_string(),
                tab: (self.id_gen)(),
                workspace_name: ws.map(|w| w.label.clone()).unwrap_or_default(),
                worktree: self.worktree_label_of(&before, workspace_id)?,
            })
        };
        self.label(
            &[pane_id.to_string()],
            &move_labels(place.as_ref(), tab_name),
        )?;
        Ok(pane)
    }

    /// Moves `pane_id` into `tab_id` beside `target_id` with `split`, returning its prior `HerdrPane`.
    pub fn move_into_tab(
        &self,
        pane_id: &str,
        tab_id: &str,
        target_id: &str,
        split: SplitDirection,
    ) -> Result<HerdrPane, LayoutError> {
        let before = self.own_layout()?;
        let pane = before
            .panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .cloned()
            .ok_or_else(|| LayoutError::pane_not_found(format!("pane {pane_id} not found")))?;
        let target = before
            .panes
            .iter()
            .find(|p| p.pane_id == target_id && p.tab_id == tab_id)
            .ok_or_else(|| {
                LayoutError::pane_not_found(format!("pane {target_id} not found in tab {tab_id}"))
            })?;
        let held = self.live_terminal(target_id)?.labels.unwrap_or_default();
        if held.get(SPACE_LABEL).map(String::as_str) != Some(target.workspace_id.as_str())
            || held.get(TAB_LABEL).map(String::as_str) != Some(target.tab_id.as_str())
        {
            return Err(LayoutError::unsupported(format!(
                "pane {target_id} is in a tab of its own terminal: it has no splits"
            )));
        }
        let ws_name = before
            .workspaces
            .iter()
            .find(|w| w.workspace_id == target.workspace_id)
            .map(|w| w.label.clone())
            .unwrap_or_default();
        let place = NewTab {
            space: target.workspace_id.clone(),
            tab: target.tab_id.clone(),
            workspace_name: ws_name,
            worktree: self.worktree_label_of(&before, &target.workspace_id)?,
        };
        let tab_name = held.get(TAB_NAME_LABEL).map_or("", String::as_str);
        self.label(&[pane_id.to_string()], &move_labels(Some(&place), tab_name))?;
        let placed = self
            .edit(|layout| move_beside_edit(layout, pane_id, tab_id, target_id, split))
            .map_err(|err| {
                let dir_word = match split {
                    SplitDirection::Right => "right of",
                    SplitDirection::Down => "below",
                };
                LayoutError::layout_not_saved(format!(
                    "pane {pane_id} moved into tab {tab_id}, but could not be placed {dir_word} {target_id} ({}); it shows at the right of the tab",
                    err.message()
                ))
            })?;
        if !placed.changed {
            return Err(LayoutError::pane_not_moved(format!(
                "pane {pane_id} was moved elsewhere before it could be placed beside {target_id} ({})",
                placed.reason.as_deref().unwrap_or("unchanged")
            )));
        }
        Ok(pane)
    }
}

/// Simple in-memory mock implementation of `HcClient` for tests and examples.
#[derive(Debug, Default)]
pub struct MemoryHcClient {
    pub hello_info: HelloInfo,
    pub docs: std::cell::RefCell<HashMap<String, DocValue>>,
    pub terminals: std::cell::RefCell<Vec<HcTerminal>>,
    pub next_terminal_num: AtomicU64,
    pub server_status_value: Option<Value>,
    pub conflict_once: std::cell::Cell<bool>,
}

impl MemoryHcClient {
    /// Creates an in-memory client advertising `doc.set` on version `0.1.23`.
    #[must_use]
    pub fn new(terminals: Vec<HcTerminal>) -> Self {
        Self {
            hello_info: HelloInfo {
                version: "0.1.23".to_string(),
                methods: vec![
                    "doc.get".to_string(),
                    "doc.set".to_string(),
                    "terminal.list".to_string(),
                    "terminal.run".to_string(),
                    "terminal.label".to_string(),
                    "terminal.kill".to_string(),
                    "terminal.rm".to_string(),
                ],
                logout_warning: None,
            },
            docs: std::cell::RefCell::new(HashMap::new()),
            terminals: std::cell::RefCell::new(terminals),
            next_terminal_num: AtomicU64::new(100),
            server_status_value: None,
            conflict_once: std::cell::Cell::new(false),
        }
    }
}

impl HcClient for MemoryHcClient {
    fn hello(&self) -> Result<HelloInfo, LayoutError> {
        Ok(self.hello_info.clone())
    }

    fn doc_get(&self, name: &str) -> Result<DocValue, LayoutError> {
        Ok(self.docs.borrow().get(name).cloned().unwrap_or_default())
    }

    fn doc_set(&self, name: &str, value: &Value, version: u64) -> Result<(), LayoutError> {
        if self.conflict_once.replace(false) {
            return Err(LayoutError::conflict("simulated concurrent write conflict"));
        }
        let mut docs = self.docs.borrow_mut();
        let entry = docs.entry(name.to_string()).or_default();
        if entry.version != version {
            return Err(LayoutError::conflict(format!(
                "version mismatch: expected {}, got {version}",
                entry.version
            )));
        }
        entry.value = Some(value.clone());
        entry.version += 1;
        Ok(())
    }

    fn terminal_list(&self, all: bool) -> Result<Vec<HcTerminal>, LayoutError> {
        let terms = self.terminals.borrow();
        if all {
            Ok(terms.clone())
        } else {
            Ok(terms
                .iter()
                .filter(|t| t.state == "live")
                .cloned()
                .collect())
        }
    }

    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), LayoutError> {
        let mut terms = self.terminals.borrow_mut();
        let Some(found) = terms.iter_mut().find(|t| t.address == terminal) else {
            return Err(LayoutError::core(
                "not_found",
                format!("terminal {terminal} not found"),
            ));
        };
        let map = found.labels.get_or_insert_with(IndexMap::new);
        for (k, v) in labels {
            if v.is_empty() {
                map.shift_remove(k);
            } else {
                map.insert(k.clone(), v.clone());
            }
        }
        Ok(())
    }

    fn terminal_kill(&self, terminal: &str) -> Result<(), LayoutError> {
        let mut terms = self.terminals.borrow_mut();
        let Some(found) = terms.iter_mut().find(|t| t.address == terminal) else {
            return Err(LayoutError::core(
                "not_found",
                format!("terminal {terminal} not found"),
            ));
        };
        found.state = "finished".to_string();
        Ok(())
    }

    fn terminal_rm(&self, terminal: &str) -> Result<(), LayoutError> {
        let mut terms = self.terminals.borrow_mut();
        let before = terms.len();
        terms.retain(|t| t.address != terminal);
        if terms.len() == before {
            return Err(LayoutError::core(
                "not_found",
                format!("terminal {terminal} not found"),
            ));
        }
        Ok(())
    }

    fn terminal_run(&self, params: &RunTerminalParams) -> Result<String, LayoutError> {
        let num = self.next_terminal_num.fetch_add(1, Ordering::Relaxed);
        let addr = format!("t{num}");
        let mut term = HcTerminal::live(
            addr.clone(),
            params.cwd.clone().unwrap_or_else(|| "/".to_string()),
        );
        term.labels = Some(params.labels.clone());
        self.terminals.borrow_mut().push(term);
        Ok(addr)
    }

    fn server_status(&self) -> Result<Value, LayoutError> {
        self.server_status_value
            .clone()
            .ok_or_else(|| LayoutError::unsupported("server.status unavailable"))
    }
}
