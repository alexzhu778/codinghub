//! Layout tree parsing, reconciliation, placement, and structural editing (`herdr-core/layout-doc.ts`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::LayoutError;
use crate::types::{PaneLayoutRect, PaneLayoutSplit};

/// Name of Ovis's own layout document in `herdr-core`.
pub const OVIS_LAYOUT_DOC: &str = "ovis-layout";

/// Current schema version of `OvisLayout`.
pub const OVIS_LAYOUT_SCHEMA: u32 = 1;

/// Fixed logical layout area (`1000x1000`) subdivided top-down by split ratios.
pub const LAYOUT_AREA: PaneLayoutRect = PaneLayoutRect {
    x: 0,
    y: 0,
    width: 1000,
    height: 1000,
};

/// Minimum allowed split ratio.
pub const MIN_RATIO: f64 = 0.1;

/// Maximum allowed split ratio.
pub const MAX_RATIO: f64 = 0.9;

/// Axis of a binary split node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SplitDirection {
    Right,
    Down,
}

/// Cardinal direction for pane navigation or border resizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneDirection {
    Left,
    Right,
    Up,
    Down,
}

impl PaneDirection {
    /// Returns the opposite cardinal direction.
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Up => Self::Down,
            Self::Down => Self::Up,
        }
    }
}

/// Binary layout tree node: either a leaf pane or a ratio split of two subtrees.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LayoutNode {
    Leaf {
        leaf: String,
    },
    Split {
        split: SplitDirection,
        ratio: f64,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
}

impl LayoutNode {
    /// Constructs a leaf node.
    #[must_use]
    pub fn leaf(id: impl Into<String>) -> Self {
        Self::Leaf { leaf: id.into() }
    }

    /// Constructs a split node with its ratio clamped to `[0.1, 0.9]`.
    #[must_use]
    pub fn split(direction: SplitDirection, ratio: f64, first: Self, second: Self) -> Self {
        Self::Split {
            split: direction,
            ratio: clamp_ratio(ratio),
            first: Box::new(first),
            second: Box::new(second),
        }
    }
}

/// Layout state stored for a single tab in `OvisLayout`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabLayout {
    pub id: String,
    pub root: LayoutNode,
    pub zoomed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passthrough: Option<Vec<String>>,
}

/// Layout state stored for a single workspace in `OvisLayout`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceLayout {
    pub id: String,
    pub tabs: Vec<TabLayout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed: Option<bool>,
}

/// Root `ovis-layout` document persisted in `herdr-core` (schema v1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OvisLayout {
    pub schema: u32,
    pub workspaces: Vec<WorkspaceLayout>,
}

/// One live tab grouping passed into `reconcile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupingTab {
    pub id: String,
    pub panes: Vec<String>,
}

/// One live workspace grouping passed into `reconcile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grouping {
    pub id: String,
    pub tabs: Vec<GroupingTab>,
}

/// One placed pane and its computed rectangle inside `area`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacedPane {
    pub pane_id: String,
    pub rect: PaneLayoutRect,
}

/// Output of `place`: concrete pane rectangles and split dividers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Placed {
    pub panes: Vec<PlacedPane>,
    pub splits: Vec<PaneLayoutSplit>,
}

/// Clamps a split ratio to `[MIN_RATIO, MAX_RATIO]` (`[0.1, 0.9]`), preserving `NaN` like JS `Math.min/max`.
#[must_use]
pub fn clamp_ratio(ratio: f64) -> f64 {
    if ratio.is_nan() {
        return f64::NAN;
    }
    ratio.clamp(MIN_RATIO, MAX_RATIO)
}

fn parse_node(value: &Value) -> Option<LayoutNode> {
    let obj = value.as_object()?;
    if let Some(leaf) = obj.get("leaf").and_then(Value::as_str)
        && !leaf.is_empty()
    {
        return Some(LayoutNode::Leaf {
            leaf: leaf.to_string(),
        });
    }
    let split = match obj.get("split").and_then(Value::as_str)? {
        "right" => SplitDirection::Right,
        "down" => SplitDirection::Down,
        _ => return None,
    };
    let ratio = obj.get("ratio").and_then(Value::as_f64)?;
    if !ratio.is_finite() {
        return None;
    }
    let first = obj.get("first").and_then(parse_node);
    let second = obj.get("second").and_then(parse_node);
    match (first, second) {
        (Some(f), Some(s)) => Some(LayoutNode::Split {
            split,
            ratio: clamp_ratio(ratio),
            first: Box::new(f),
            second: Box::new(s),
        }),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    }
}

/// Parses an untrusted JSON value into an `OvisLayout`, returning `None` if invalid or foreign schema.
#[must_use]
pub fn parse_ovis_layout(value: &Value) -> Option<OvisLayout> {
    let obj = value.as_object()?;
    let schema = obj.get("schema")?;
    let schema_ok = schema
        .as_u64()
        .is_some_and(|n| n == u64::from(OVIS_LAYOUT_SCHEMA))
        || schema
            .as_f64()
            .is_some_and(|f| f == f64::from(OVIS_LAYOUT_SCHEMA));
    if !schema_ok {
        return None;
    }
    let raw_workspaces = obj.get("workspaces")?.as_array()?;
    let mut workspaces = Vec::new();
    for raw_ws in raw_workspaces {
        let Some(ws_obj) = raw_ws.as_object() else {
            continue;
        };
        let Some(ws_id) = ws_obj.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(raw_tabs) = ws_obj.get("tabs").and_then(Value::as_array) else {
            continue;
        };
        let mut tabs = Vec::new();
        for raw_tab in raw_tabs {
            let Some(tab_obj) = raw_tab.as_object() else {
                continue;
            };
            let Some(tab_id) = tab_obj.get("id").and_then(Value::as_str) else {
                continue;
            };
            let root =
                tab_obj
                    .get("root")
                    .and_then(parse_node)
                    .unwrap_or_else(|| LayoutNode::Leaf {
                        leaf: String::new(),
                    });
            let passthrough: Vec<String> = tab_obj
                .get("passthrough")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let zoomed = tab_obj
                .get("zoomed")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            tabs.push(TabLayout {
                id: tab_id.to_string(),
                root,
                zoomed,
                passthrough: if passthrough.is_empty() {
                    None
                } else {
                    Some(passthrough)
                },
            });
        }
        let collapsed = if ws_obj.get("collapsed").and_then(Value::as_bool) == Some(true) {
            Some(true)
        } else {
            None
        };
        workspaces.push(WorkspaceLayout {
            id: ws_id.to_string(),
            tabs,
            collapsed,
        });
    }
    Some(OvisLayout {
        schema: OVIS_LAYOUT_SCHEMA,
        workspaces,
    })
}

/// Strictly parses an `OvisLayout`, returning `LayoutError::InvalidLayout` if malformed or unsupported.
pub fn parse_ovis_layout_checked(value: &Value) -> Result<OvisLayout, LayoutError> {
    parse_ovis_layout(value).ok_or_else(|| {
        LayoutError::invalid_layout("layout document is malformed or uses an unsupported schema")
    })
}

/// Reads and validates an `OvisLayout` JSON file from an injected local path.
pub fn load_ovis_layout_file(path: &Path) -> Result<OvisLayout, LayoutError> {
    let raw = fs::read_to_string(path)?;
    let value: Value = serde_json::from_str(&raw)?;
    parse_ovis_layout_checked(&value)
}

/// Serializes and writes an `OvisLayout` JSON file to an injected local path.
pub fn save_ovis_layout_file(path: &Path, layout: &OvisLayout) -> Result<(), LayoutError> {
    if layout.schema != OVIS_LAYOUT_SCHEMA {
        return Err(LayoutError::invalid_layout(format!(
            "unsupported layout schema version {}",
            layout.schema
        )));
    }
    let json = serde_json::to_string_pretty(layout)?;
    fs::write(path, json)?;
    Ok(())
}

/// Returns `true` when `value` is a non-null document that does not parse as `OvisLayout` schema 1.
#[must_use]
pub fn foreign_layout(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(v) => parse_ovis_layout(v).is_none(),
    }
}

/// Returns all non-empty leaf pane IDs in left-to-right pre-order traversal.
#[must_use]
pub fn leaves(node: &LayoutNode) -> Vec<String> {
    let mut out = Vec::new();
    collect_leaves(node, &mut out);
    out
}

fn collect_leaves(node: &LayoutNode, out: &mut Vec<String>) {
    match node {
        LayoutNode::Leaf { leaf } => {
            if !leaf.is_empty() {
                out.push(leaf.clone());
            }
        }
        LayoutNode::Split { first, second, .. } => {
            collect_leaves(first, out);
            collect_leaves(second, out);
        }
    }
}

fn prune<F>(node: &LayoutNode, keep: &mut F) -> Option<LayoutNode>
where
    F: FnMut(&str) -> bool,
{
    match node {
        LayoutNode::Leaf { leaf } => {
            if !leaf.is_empty() && keep(leaf) {
                Some(node.clone())
            } else {
                None
            }
        }
        LayoutNode::Split {
            split,
            ratio,
            first,
            second,
        } => {
            let f = prune(first, keep);
            let s = prune(second, keep);
            match (f, s) {
                (Some(first), Some(second)) => Some(LayoutNode::Split {
                    split: *split,
                    ratio: *ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            }
        }
    }
}

/// Builds a right-chained split tree laying `panes` side by side with equal weights.
///
/// Returns `LayoutError::InvalidParams` if `panes` is empty.
pub fn side_by_side(panes: &[String]) -> Result<LayoutNode, LayoutError> {
    let Some((first, rest)) = panes.split_first() else {
        return Err(LayoutError::invalid_params(
            "side_by_side requires at least one pane",
        ));
    };
    if rest.is_empty() {
        return Ok(LayoutNode::Leaf {
            leaf: first.clone(),
        });
    }
    let ratio = clamp_ratio(1.0 / (panes.len() as f64));
    let second = side_by_side(rest)?;
    Ok(LayoutNode::Split {
        split: SplitDirection::Right,
        ratio,
        first: Box::new(LayoutNode::Leaf {
            leaf: first.clone(),
        }),
        second: Box::new(second),
    })
}

fn order_by_kept<'a, K, L, FK, FL>(
    kept: &'a [K],
    live: &'a [L],
    kept_id: FK,
    live_id: FL,
) -> Vec<(&'a L, Option<&'a K>)>
where
    FK: Fn(&K) -> &str,
    FL: Fn(&L) -> &str,
{
    let by_id: HashMap<&str, &L> = live.iter().map(|entry| (live_id(entry), entry)).collect();
    let mut out = Vec::new();
    let mut ids: HashSet<&str> = HashSet::new();
    for entry in kept {
        let id = kept_id(entry);
        if let Some(&live_entry) = by_id.get(id) {
            ids.insert(id);
            out.push((live_entry, Some(entry)));
        }
    }
    for entry in live {
        if !ids.contains(live_id(entry)) {
            out.push((entry, None));
        }
    }
    out
}

/// Reconciles an existing `OvisLayout` document against the currently live `shown` groupings.
#[must_use]
pub fn reconcile(doc: Option<&OvisLayout>, shown: &[Grouping]) -> OvisLayout {
    let mut passing: HashSet<&str> = HashSet::new();
    if let Some(d) = doc {
        for ws in &d.workspaces {
            for tab in &ws.tabs {
                if let Some(pt) = &tab.passthrough {
                    for pane in pt {
                        passing.insert(pane.as_str());
                    }
                }
            }
        }
    }

    let kept_workspaces: &[WorkspaceLayout] = doc.map_or(&[], |d| d.workspaces.as_slice());
    let ordered_ws = order_by_kept(kept_workspaces, shown, |w| w.id.as_str(), |g| g.id.as_str());

    let workspaces = ordered_ws
        .into_iter()
        .map(|(live_ws, kept_ws)| {
            let kept_tabs: &[TabLayout] = kept_ws.map_or(&[], |w| w.tabs.as_slice());
            let ordered_tabs = order_by_kept(
                kept_tabs,
                &live_ws.tabs,
                |t| t.id.as_str(),
                |t| t.id.as_str(),
            );
            let mut tabs = Vec::new();
            for (live_tab, stored) in ordered_tabs {
                if live_tab.panes.is_empty() {
                    continue;
                }
                let pane_set: HashSet<&str> = live_tab.panes.iter().map(String::as_str).collect();
                let mut seen: HashSet<String> = HashSet::new();
                let pruned = stored.and_then(|s| {
                    prune(&s.root, &mut |leaf| {
                        pane_set.contains(leaf) && seen.insert(leaf.to_string())
                    })
                });
                let held: HashSet<String> = pruned
                    .as_ref()
                    .map(|r| leaves(r).into_iter().collect())
                    .unwrap_or_default();
                let orphans: Vec<String> = live_tab
                    .panes
                    .iter()
                    .filter(|p| !held.contains(p.as_str()))
                    .cloned()
                    .collect();

                let root = match pruned {
                    None => match side_by_side(&orphans) {
                        Ok(node) => node,
                        Err(_) => continue,
                    },
                    Some(existing) if orphans.is_empty() => existing,
                    Some(existing) => {
                        let before = held.len() as f64;
                        let ratio = clamp_ratio(before / (before + orphans.len() as f64));
                        match side_by_side(&orphans) {
                            Ok(second) => LayoutNode::Split {
                                split: SplitDirection::Right,
                                ratio,
                                first: Box::new(existing),
                                second: Box::new(second),
                            },
                            Err(_) => existing,
                        }
                    }
                };

                let zoomed = stored
                    .and_then(|s| s.zoomed.as_ref())
                    .filter(|z| pane_set.contains(z.as_str()))
                    .cloned();

                let mut own: Vec<String> = stored
                    .and_then(|s| s.passthrough.as_ref())
                    .map(|pt| {
                        pt.iter()
                            .filter(|p| pane_set.contains(p.as_str()))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                for pane in &live_tab.panes {
                    if passing.contains(pane.as_str()) && !own.contains(pane) {
                        own.push(pane.clone());
                    }
                }

                tabs.push(TabLayout {
                    id: live_tab.id.clone(),
                    root,
                    zoomed,
                    passthrough: if own.is_empty() { None } else { Some(own) },
                });
            }

            WorkspaceLayout {
                id: live_ws.id.clone(),
                tabs,
                collapsed: if kept_ws.and_then(|w| w.collapsed) == Some(true) {
                    Some(true)
                } else {
                    None
                },
            }
        })
        .collect();

    OvisLayout {
        schema: OVIS_LAYOUT_SCHEMA,
        workspaces,
    }
}

fn minimum(node: &LayoutNode, axis: SplitDirection) -> i64 {
    match node {
        LayoutNode::Leaf { .. } => 1,
        LayoutNode::Split {
            split,
            first,
            second,
            ..
        } => {
            let f = minimum(first, axis);
            let s = minimum(second, axis);
            if *split == axis { f + s } else { f.max(s) }
        }
    }
}

fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

fn sides(
    split: SplitDirection,
    ratio: f64,
    first_node: &LayoutNode,
    second_node: &LayoutNode,
    rect: PaneLayoutRect,
) -> (PaneLayoutRect, PaneLayoutRect) {
    let horizontal = split == SplitDirection::Right;
    let extent = if horizontal { rect.width } else { rect.height };
    let first_min = minimum(first_node, split);
    let second_min = minimum(second_node, split);
    let rounded = js_round((extent as f64) * ratio);
    let first = first_min.max((extent - second_min).min(rounded));
    if horizontal {
        (
            PaneLayoutRect {
                width: first,
                ..rect
            },
            PaneLayoutRect {
                x: rect.x + first,
                width: extent - first,
                ..rect
            },
        )
    } else {
        (
            PaneLayoutRect {
                height: first,
                ..rect
            },
            PaneLayoutRect {
                y: rect.y + first,
                height: extent - first,
                ..rect
            },
        )
    }
}

/// Computes concrete pane rectangles and split dividers for `root` inside `area`.
#[must_use]
pub fn place(root: &LayoutNode, area: PaneLayoutRect) -> Placed {
    let mut placed = Placed {
        panes: Vec::new(),
        splits: Vec::new(),
    };
    walk_place(root, area, "", &mut placed);
    placed
}

fn walk_place(node: &LayoutNode, rect: PaneLayoutRect, path: &str, placed: &mut Placed) {
    match node {
        LayoutNode::Leaf { leaf } => {
            placed.panes.push(PlacedPane {
                pane_id: leaf.clone(),
                rect,
            });
        }
        LayoutNode::Split {
            split,
            ratio,
            first,
            second,
        } => {
            let suffix = if path.is_empty() { "root" } else { path };
            placed.splits.push(PaneLayoutSplit {
                id: format!("split_{}_{suffix}", placed.splits.len()),
                direction: *split,
                ratio: *ratio,
                rect,
            });
            let (first_rect, second_rect) = sides(*split, *ratio, first, second, rect);
            walk_place(first, first_rect, &format!("{path}0"), placed);
            walk_place(second, second_rect, &format!("{path}1"), placed);
        }
    }
}

/// Turns `target`'s leaf into a 50/50 split holding `target` first and `made` second.
///
/// Removes any pre-existing occurrence of `made` first; returns `None` if `target` is absent.
#[must_use]
pub fn split_leaf(
    root: &LayoutNode,
    target: &str,
    made: &str,
    direction: SplitDirection,
) -> Option<LayoutNode> {
    let without = prune(root, &mut |leaf| leaf != made)?;
    let mut found = false;
    let next = walk_split(&without, target, made, direction, &mut found);
    if found { Some(next) } else { None }
}

fn walk_split(
    node: &LayoutNode,
    target: &str,
    made: &str,
    direction: SplitDirection,
    found: &mut bool,
) -> LayoutNode {
    match node {
        LayoutNode::Leaf { leaf } => {
            if leaf != target {
                return node.clone();
            }
            *found = true;
            LayoutNode::Split {
                split: direction,
                ratio: 0.5,
                first: Box::new(node.clone()),
                second: Box::new(LayoutNode::Leaf {
                    leaf: made.to_string(),
                }),
            }
        }
        LayoutNode::Split {
            split,
            ratio,
            first,
            second,
        } => LayoutNode::Split {
            split: *split,
            ratio: *ratio,
            first: Box::new(walk_split(first, target, made, direction, found)),
            second: Box::new(walk_split(second, target, made, direction, found)),
        },
    }
}

/// Swaps all leaf occurrences of `a` and `b` in `root`.
#[must_use]
pub fn swap_leaves(root: &LayoutNode, a: &str, b: &str) -> LayoutNode {
    match root {
        LayoutNode::Leaf { leaf } => {
            if leaf == a {
                LayoutNode::Leaf {
                    leaf: b.to_string(),
                }
            } else if leaf == b {
                LayoutNode::Leaf {
                    leaf: a.to_string(),
                }
            } else {
                root.clone()
            }
        }
        LayoutNode::Split {
            split,
            ratio,
            first,
            second,
        } => LayoutNode::Split {
            split: *split,
            ratio: *ratio,
            first: Box::new(swap_leaves(first, a, b)),
            second: Box::new(swap_leaves(second, a, b)),
        },
    }
}

/// Sets the split ratio at `path` (`false` = first, `true` = second); returns `None` if no split exists at `path`.
#[must_use]
pub fn set_ratio(root: &LayoutNode, path: &[bool], ratio: f64) -> Option<LayoutNode> {
    if path.is_empty() {
        return match root {
            LayoutNode::Leaf { .. } => None,
            LayoutNode::Split {
                split,
                first,
                second,
                ..
            } => Some(LayoutNode::Split {
                split: *split,
                ratio: clamp_ratio(ratio),
                first: first.clone(),
                second: second.clone(),
            }),
        };
    }
    let LayoutNode::Split {
        split,
        ratio: current_ratio,
        first,
        second,
    } = root
    else {
        return None;
    };
    let (&go_second, rest) = path.split_first()?;
    if go_second {
        let child = set_ratio(second, rest, ratio)?;
        Some(LayoutNode::Split {
            split: *split,
            ratio: *current_ratio,
            first: first.clone(),
            second: Box::new(child),
        })
    } else {
        let child = set_ratio(first, rest, ratio)?;
        Some(LayoutNode::Split {
            split: *split,
            ratio: *current_ratio,
            first: Box::new(child),
            second: second.clone(),
        })
    }
}

struct ResizeStep {
    path: Vec<bool>,
    split: SplitDirection,
    ratio: f64,
    second: bool,
    child: PaneLayoutRect,
}

/// Resizes `pane`'s border toward `direction` (or its opposite if at the outer edge) by `amount` (capped at 0.5).
#[must_use]
pub fn resize_leaf(
    root: &LayoutNode,
    pane: &str,
    direction: PaneDirection,
    amount: f64,
) -> Option<LayoutNode> {
    let mut steps: Vec<ResizeStep> = Vec::new();
    let mut pane_rect: Option<PaneLayoutRect> = None;
    if !walk_resize(root, LAYOUT_AREA, &[], pane, &mut steps, &mut pane_rect) {
        return None;
    }
    let at = pane_rect?;

    let cut = |nav: PaneDirection| -> Option<&ResizeStep> {
        let axis = match nav {
            PaneDirection::Left | PaneDirection::Right => SplitDirection::Right,
            PaneDirection::Up | PaneDirection::Down => SplitDirection::Down,
        };
        let second = matches!(nav, PaneDirection::Left | PaneDirection::Up);
        let horizontal = axis == SplitDirection::Right;
        steps.iter().rev().find(|step| {
            step.split == axis
                && step.second == second
                && if second {
                    if horizontal {
                        at.x == step.child.x
                    } else {
                        at.y == step.child.y
                    }
                } else if horizontal {
                    at.x + at.width == step.child.x + step.child.width
                } else {
                    at.y + at.height == step.child.y + step.child.height
                }
        })
    };

    let step = cut(direction).or_else(|| cut(direction.opposite()))?;
    let delta = amount.abs().min(0.5);
    let signed = match direction {
        PaneDirection::Right | PaneDirection::Down => delta,
        PaneDirection::Left | PaneDirection::Up => -delta,
    };
    let ratio = clamp_ratio(step.ratio + signed);
    if ratio == step.ratio {
        return None;
    }
    set_ratio(root, &step.path, ratio)
}

fn walk_resize(
    node: &LayoutNode,
    rect: PaneLayoutRect,
    path: &[bool],
    pane: &str,
    steps: &mut Vec<ResizeStep>,
    pane_rect: &mut Option<PaneLayoutRect>,
) -> bool {
    match node {
        LayoutNode::Leaf { leaf } => {
            if leaf == pane {
                *pane_rect = Some(rect);
                true
            } else {
                false
            }
        }
        LayoutNode::Split {
            split,
            ratio,
            first,
            second,
        } => {
            let (first_rect, second_rect) = sides(*split, *ratio, first, second, rect);
            for (is_second, child_node, child_rect) in [
                (false, first.as_ref(), first_rect),
                (true, second.as_ref(), second_rect),
            ] {
                steps.push(ResizeStep {
                    path: path.to_vec(),
                    split: *split,
                    ratio: *ratio,
                    second: is_second,
                    child: child_rect,
                });
                let mut next_path = path.to_vec();
                next_path.push(is_second);
                if walk_resize(child_node, child_rect, &next_path, pane, steps, pane_rect) {
                    return true;
                }
                steps.pop();
            }
            false
        }
    }
}

/// Finds the adjacent pane touching `pane` along `direction` with maximum edge overlap.
#[must_use]
pub fn neighbour(root: &LayoutNode, pane: &str, direction: PaneDirection) -> Option<String> {
    let placed = place(root, LAYOUT_AREA);
    let from = placed
        .panes
        .iter()
        .find(|entry| entry.pane_id == pane)?
        .rect;
    let horizontal = matches!(direction, PaneDirection::Left | PaneDirection::Right);
    let mut best: Option<(String, i64)> = None;
    for entry in &placed.panes {
        if entry.pane_id == pane {
            continue;
        }
        let rect = entry.rect;
        let touches = match direction {
            PaneDirection::Right => rect.x == from.x + from.width,
            PaneDirection::Left => rect.x + rect.width == from.x,
            PaneDirection::Down => rect.y == from.y + from.height,
            PaneDirection::Up => rect.y + rect.height == from.y,
        };
        if !touches {
            continue;
        }
        let overlap = if horizontal {
            (rect.y + rect.height).min(from.y + from.height) - rect.y.max(from.y)
        } else {
            (rect.x + rect.width).min(from.x + from.width) - rect.x.max(from.x)
        };
        if overlap > 0 && best.as_ref().is_none_or(|(_, best_ov)| overlap > *best_ov) {
            best = Some((entry.pane_id.clone(), overlap));
        }
    }
    best.map(|(id, _)| id)
}
