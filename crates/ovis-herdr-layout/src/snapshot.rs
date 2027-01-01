//! Snapshot normalization and key encoding (`herdr-core/snapshot.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::{PaneFacts, matches_agent_name, pane_agent, reported_agent, reported_status};
use crate::js_blank::{is_js_blank, js_trim};
use crate::layout_doc::{
    Grouping, GroupingTab, LAYOUT_AREA, LayoutNode, OvisLayout, SplitDirection, clamp_ratio,
    parse_ovis_layout, place, reconcile, side_by_side,
};
use crate::types::{
    AgentInfo, AgentSessionInfo, CoreHost, CoreStatusTime, HcForeground, HcStatus, HcTerminal,
    HerdrPane, HerdrWorkspaceWorktree, JobProcess, PaneProcessInfo, PaneProcessInfoProcess,
    PlanStep, PlanSummary, ProgramPlatform, SessionSnapshot, TabInfo, TerminalGrid, WorkspaceInfo,
};

/// Herdr API protocol version emitted by `build_snapshot`.
pub const HERDR_PROTOCOL: u32 = 22;

/// Workspace ID holding terminals not placed in any workspace.
pub const OTHER_WORKSPACE_ID: &str = "hc-other";

/// Name of the Herdr desktop app layout document in `herdr-core`.
pub const LAYOUT_DOC: &str = "herdr-app";

/// Terminal label identifying a workspace/space.
pub const SPACE_LABEL: &str = "herdr.space";

/// Terminal label identifying a tab.
pub const TAB_LABEL: &str = "herdr.tab";

/// Terminal label storing a user-assigned workspace name.
pub const WORKSPACE_NAME_LABEL: &str = "ovis.workspace";

/// Terminal label storing a user-assigned tab name.
pub const TAB_NAME_LABEL: &str = "ovis.tab";

/// Terminal label storing a user-assigned pane name.
pub const PANE_NAME_LABEL: &str = "ovis.pane";

/// Terminal label storing the last turn a user viewed (`herdr.seen`).
pub const SEEN_LABEL: &str = "herdr.seen";

/// Terminal label storing worktree JSON metadata (`ovis.worktree`).
pub const WORKTREE_LABEL: &str = "ovis.worktree";

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Callback type supplying the first turn observed for a terminal.
pub type FirstTurnFn<'a> = &'a dyn Fn(&HcTerminal) -> u64;

/// Callback type resolving an agent session for a non-ACP terminal.
pub type SessionOfFn<'a> = &'a dyn Fn(&HcTerminal) -> Option<AgentSessionInfo>;

/// Reported OSC 7501 facts extracted from `HcStatus`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_progress: Option<u8>,
}

/// Returns `true` if `address` belongs to another machine (`<machine>/<terminal>`).
#[must_use]
pub fn on_other_machine(address: &str) -> bool {
    address.contains('/')
}

/// Guard matching JS `typeof value === "object" && value !== null && !Array.isArray(value)`.
#[must_use]
pub fn is_record(value: &Value) -> bool {
    value.is_object()
}

/// Returns `true` when Antigravity reports its plan-review permission prompt ("Approve plan").
#[must_use]
pub fn agy_plan_review(status: Option<&HcStatus>) -> bool {
    let Some(s) = status else {
        return false;
    };
    s.app.as_deref() == Some("antigravity")
        && s.state == "blocked"
        && s.kind.as_deref() == Some("permission")
        && s.msg.as_deref() == Some("Approve plan")
}

/// Resolves the raw agent status from an OSC 7501 status report.
#[must_use]
pub fn agent_status_of(status: Option<&HcStatus>) -> &'static str {
    if agy_plan_review(status) {
        "done"
    } else {
        reported_status(status.map(|s| s.state.as_str()))
    }
}

/// Parses a `major.minor.patch` semver triple (ignoring build metadata; prerelease rejected for `>=` floor).
pub(crate) fn semver_at_least(
    version: &str,
    min_major: u64,
    min_minor: u64,
    min_patch: u64,
) -> bool {
    let trimmed = version.strip_prefix('v').unwrap_or(version);
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core, has_prerelease) = match without_build.split_once('-') {
        Some((c, _)) => (c, true),
        None => (without_build, false),
    };
    let mut parts = core.split('.');
    let Some(major) = parts.next().and_then(|p| p.parse::<u64>().ok()) else {
        return false;
    };
    let Some(minor) = parts.next().and_then(|p| p.parse::<u64>().ok()) else {
        return false;
    };
    let Some(patch) = parts.next().and_then(|p| p.parse::<u64>().ok()) else {
        return false;
    };
    if parts.next().is_some() || has_prerelease {
        return false;
    }
    (major, minor, patch) >= (min_major, min_minor, min_patch)
}

/// Returns `true` if `herdr-core` version supports status timestamps (`>= 0.1.23`).
#[must_use]
pub fn status_time_supported(version: &str) -> bool {
    semver_at_least(version, 0, 1, 23)
}

fn as_safe_non_negative_int(value: Option<&Value>) -> Option<u64> {
    let v = value?;
    if let Some(u) = v.as_u64() {
        return (u <= MAX_SAFE_INTEGER).then_some(u);
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f >= 0.0
        && f.fract() == 0.0
        && f <= MAX_SAFE_INTEGER as f64
    {
        return Some(f as u64);
    }
    None
}

/// Extracts `CoreStatusTime` from status and `status_ms` when valid and not suppressed by agy blocked.
#[must_use]
pub fn core_status_time(status: Option<&HcStatus>, ms: Option<&Value>) -> Option<CoreStatusTime> {
    if let Some(s) = status
        && s.app.as_deref() == Some("antigravity")
        && s.state == "blocked"
    {
        return None;
    }
    let state = agent_status_of(status);
    if state == "unknown" {
        return None;
    }
    let status_ms = as_safe_non_negative_int(ms)?;
    Some(CoreStatusTime {
        state: state.to_string(),
        status_ms,
    })
}

/// Parses `herdr.seen` turn number (1 to 15 ASCII digits).
#[must_use]
pub fn seen_turn_of(labels: Option<&IndexMap<String, String>>) -> Option<u64> {
    let value = labels?.get(SEEN_LABEL)?;
    if value.is_empty() || value.len() > 15 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok()
}

/// Applies `herdr.seen` and `first_turn` rules to a resting (`idle` / `done`) status word.
#[must_use]
pub fn shown_status_of_word(
    word: &str,
    turn: Option<u64>,
    labels: Option<&IndexMap<String, String>>,
    first_turn: Option<u64>,
) -> String {
    if word != "idle" && word != "done" {
        return word.to_string();
    }
    if let Some(seen) = seen_turn_of(labels) {
        return if turn.unwrap_or(0) > seen {
            "done".to_string()
        } else {
            "idle".to_string()
        };
    }
    if let Some(first) = first_turn
        && turn.unwrap_or(0) > first
    {
        return "done".to_string();
    }
    word.to_string()
}

/// Computes the displayed agent status for a terminal from its OSC 7501 report and labels.
#[must_use]
pub fn shown_status_of(
    status: Option<&HcStatus>,
    turn: Option<u64>,
    labels: Option<&IndexMap<String, String>>,
    first_turn: Option<u64>,
) -> String {
    let word = agent_status_of(status);
    shown_status_of_word(word, turn, labels, first_turn)
}

/// Returns the normalized agent ID from an OSC 7501 status report.
#[must_use]
pub fn agent_of_status(status: Option<&HcStatus>) -> Option<String> {
    reported_agent(status.and_then(|s| s.app.as_deref()))
}

fn windows_path_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:[A-Za-z]:[\\/]|\\\\)").ok())
        .as_ref()
}

fn drive_root_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:\\\\[?.]\\)?[A-Za-z]:[\\/]+$").ok())
        .as_ref()
}

fn windows_path(path: &str) -> bool {
    windows_path_regex().is_some_and(|re| re.is_match(path))
}

/// Infers the program platform for a terminal from its `cwd` and host descriptor.
#[must_use]
pub fn terminal_platform(cwd: Option<&str>, host: CoreHost) -> Option<ProgramPlatform> {
    match host {
        CoreHost::Macos => return Some(ProgramPlatform::Macos),
        CoreHost::Linux => return Some(ProgramPlatform::Linux),
        CoreHost::Windows => return Some(ProgramPlatform::Windows),
        CoreHost::Unknown => return None,
        CoreHost::Elsewhere => {}
    }
    let cwd = cwd?;
    if cwd.starts_with("//") {
        return None;
    }
    if windows_path(cwd) {
        return Some(ProgramPlatform::Windows);
    }
    if cwd.starts_with('/') {
        Some(ProgramPlatform::Posix)
    } else {
        None
    }
}

/// Resolves the agent running in `terminal` given its `host`.
#[must_use]
pub fn agent_of(terminal: &HcTerminal, host: CoreHost) -> Option<String> {
    let front = terminal.foreground.as_ref();
    let effective_cwd = front
        .and_then(|f| f.cwd.as_deref())
        .filter(|s| !s.is_empty())
        .or({
            if terminal.cwd.is_empty() {
                None
            } else {
                Some(terminal.cwd.as_str())
            }
        });
    let platform = terminal_platform(effective_cwd, host);

    let fg_fallback: Vec<String>;
    let foreground: Option<&[String]> = match front {
        Some(f) => match f.argv.as_deref() {
            Some(argv) if !argv.is_empty() => Some(argv),
            _ if !f.name.is_empty() => {
                fg_fallback = vec![f.name.clone()];
                Some(&fg_fallback)
            }
            _ => None,
        },
        None => None,
    };

    let launcher_argv = terminal.argv.as_deref().filter(|a| !a.is_empty());

    pane_agent(
        &PaneFacts {
            reported: terminal.status.as_ref().and_then(|s| s.app.as_deref()),
            foreground,
            foreground_pid: front.map(|f| f.pid),
            launcher_argv,
            launcher_pid: terminal.pid,
        },
        platform,
    )
}

/// Parses an untrusted JSON value into `HcForeground`, returning `None` if malformed.
#[must_use]
pub fn foreground_of(value: &Value) -> Option<HcForeground> {
    let obj = value.as_object()?;
    let pid = obj.get("pid").and_then(|v| {
        v.as_i64().or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite() && f.fract() == 0.0)
                .map(|f| f as i64)
        })
    })?;
    let name = obj.get("name").and_then(Value::as_str)?.to_string();
    let argv = obj.get("argv").and_then(Value::as_array).and_then(|arr| {
        if arr.iter().all(Value::is_string) {
            Some(
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect(),
            )
        } else {
            None
        }
    });
    let cwd = obj
        .get("cwd")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    Some(HcForeground {
        pid,
        name,
        argv,
        cwd,
    })
}

/// Extracts pending OpenCode session IDs from a terminal's `records` map.
#[must_use]
pub fn opencode_records(records: Option<&Value>) -> Vec<String> {
    let Some(obj) = records.and_then(Value::as_object) else {
        return Vec::new();
    };
    obj.iter()
        .filter_map(|(id, record)| {
            let rec_obj = record.as_object()?;
            (rec_obj.get("app").and_then(Value::as_str) == Some("opencode")).then(|| id.clone())
        })
        .collect()
}

fn status_rank(status: &str) -> u8 {
    match status {
        "blocked" => 4,
        "working" => 3,
        "done" => 2,
        "idle" => 1,
        _ => 0,
    }
}

fn roll_up(statuses: &[&str]) -> String {
    let mut best = "unknown";
    for &status in statuses {
        if status_rank(status) > status_rank(best) {
            best = status;
        }
    }
    best.to_string()
}

#[derive(Debug, Clone, Copy)]
enum Size {
    Px(f64),
    Weight(f64),
}

fn positive_f64(value: Option<&Value>) -> Option<f64> {
    let v = value?.as_f64()?;
    (v.is_finite() && v > 0.0).then_some(v)
}

fn size_of(node: &serde_json::Map<String, Value>) -> Size {
    let size = node.get("size").and_then(Value::as_object);
    if let Some(px) = size.and_then(|s| positive_f64(s.get("px"))) {
        return Size::Px(px);
    }
    let weight = size
        .and_then(|s| positive_f64(s.get("weight")))
        .unwrap_or(1.0);
    Size::Weight(weight)
}

fn weights(sizes: &[Size], length: f64) -> Vec<f64> {
    let free: f64 = sizes
        .iter()
        .map(|s| match s {
            Size::Weight(w) => *w,
            Size::Px(_) => 0.0,
        })
        .sum();
    let fixed: f64 = sizes
        .iter()
        .map(|s| match s {
            Size::Px(px) => px / length,
            Size::Weight(_) => 0.0,
        })
        .sum();
    let scale = if free > 0.0 {
        free / (1.0 - fixed).max(0.1)
    } else {
        1.0
    };
    sizes
        .iter()
        .map(|s| match s {
            Size::Px(px) => px / length * scale,
            Size::Weight(w) => *w,
        })
        .collect()
}

enum AppNode {
    Leaf(String),
    Container {
        direction: SplitDirection,
        parts: Vec<(AppNode, Size)>,
    },
}

#[derive(Clone, Copy)]
struct Extent {
    width: f64,
    height: f64,
}

fn resolve_app_node(node: &AppNode, extent: Extent) -> LayoutNode {
    match node {
        AppNode::Leaf(addr) => LayoutNode::Leaf { leaf: addr.clone() },
        AppNode::Container { direction, parts } => chain_app_parts(parts, *direction, extent),
    }
}

fn chain_app_parts(
    parts: &[(AppNode, Size)],
    direction: SplitDirection,
    extent: Extent,
) -> LayoutNode {
    if parts.len() == 1 {
        return resolve_app_node(&parts[0].0, extent);
    }
    let sizes: Vec<Size> = parts.iter().map(|(_, s)| *s).collect();
    let length = match direction {
        SplitDirection::Down => extent.height,
        SplitDirection::Right => extent.width,
    };
    let shares = weights(&sizes, length);
    let total: f64 = shares.iter().sum();
    let ratio = clamp_ratio(shares[0] / total);
    let cut = |share: f64| match direction {
        SplitDirection::Down => Extent {
            width: extent.width,
            height: extent.height * share,
        },
        SplitDirection::Right => Extent {
            width: extent.width * share,
            height: extent.height,
        },
    };
    LayoutNode::Split {
        split: direction,
        ratio,
        first: Box::new(resolve_app_node(&parts[0].0, cut(ratio))),
        second: Box::new(chain_app_parts(&parts[1..], direction, cut(1.0 - ratio))),
    }
}

fn app_tree<'a, F>(node: &Value, take: &mut F, held: &mut Vec<&'a HcTerminal>) -> Option<AppNode>
where
    F: FnMut(&str) -> Option<&'a HcTerminal>,
{
    let obj = node.as_object()?;
    if let Some(term_addr) = obj
        .get("content")
        .and_then(Value::as_object)
        .and_then(|c| c.get("terminal"))
        .and_then(Value::as_str)
    {
        let terminal = take(term_addr)?;
        held.push(terminal);
        return Some(AppNode::Leaf(terminal.address.clone()));
    }
    let children = obj.get("children")?.as_array()?;
    let mut parts = Vec::new();
    for child in children {
        if let Some(tree) = app_tree(child, take, held)
            && let Some(child_obj) = child.as_object()
        {
            parts.push((tree, size_of(child_obj)));
        }
    }
    if parts.is_empty() {
        None
    } else {
        let direction = if obj.get("type").and_then(Value::as_str) == Some("column") {
            SplitDirection::Down
        } else {
            SplitDirection::Right
        };
        Some(AppNode::Container { direction, parts })
    }
}

fn path_basename(path: &str) -> String {
    if drive_root_regex().is_some_and(|re| re.is_match(path)) {
        return path.to_string();
    }
    let last = if windows_path(path) {
        path.split(['/', '\\']).rfind(|part| !part.is_empty())
    } else {
        path.split('/').rfind(|part| !part.is_empty())
    };
    last.unwrap_or(path).to_string()
}

struct ShownTab<'a> {
    id: String,
    label: String,
    terminals: Vec<&'a HcTerminal>,
    root: Option<LayoutNode>,
    kept: bool,
    app_named: bool,
}

struct Group<'a> {
    id: String,
    label: String,
    folder: Option<String>,
    tabs: Vec<ShownTab<'a>>,
}

fn named_after_agent(name: &str, terminals: &[&HcTerminal], host: CoreHost) -> bool {
    let Some(agent) = terminals.iter().find_map(|t| agent_of(t, host)) else {
        return false;
    };
    matches_agent_name(name, &agent)
}

fn besides(root: Option<LayoutNode>, count: usize, address: &str) -> Option<LayoutNode> {
    root.map(|r| LayoutNode::Split {
        split: SplitDirection::Right,
        ratio: clamp_ratio(count as f64 / (count + 1) as f64),
        first: Box::new(r),
        second: Box::new(LayoutNode::Leaf {
            leaf: address.to_string(),
        }),
    })
}

fn where_of(terminal: &HcTerminal) -> Option<Vec<String>> {
    let raw = terminal.labels.as_ref()?.get("where")?;
    Some(
        raw.split(" / ")
            .enumerate()
            .map(|(idx, part)| {
                let trimmed = js_trim(part);
                if idx == 1 && !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                    String::new()
                } else {
                    trimmed.to_string()
                }
            })
            .collect(),
    )
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.filter(|v| !v.is_empty())
}

fn groups<'a>(
    terminals: &'a [HcTerminal],
    layout: Option<&Value>,
    host: CoreHost,
) -> Vec<Group<'a>> {
    let own = layout.is_none() || layout.is_some_and(Value::is_null);
    let mut live: IndexMap<&'a str, &'a HcTerminal> = IndexMap::new();
    for terminal in terminals {
        if terminal.state == "live" && !on_other_machine(&terminal.address) {
            live.insert(terminal.address.as_str(), terminal);
        }
    }

    let mut placed: HashSet<String> = HashSet::new();
    let mut ids: HashSet<String> = HashSet::new();
    ids.insert(OTHER_WORKSPACE_ID.to_string());

    let mut result: Vec<Group<'a>> = Vec::new();
    let spaces = layout
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("spaces"))
        .and_then(Value::as_array);

    if let Some(spaces) = spaces {
        for space in spaces {
            let Some(space_obj) = space.as_object() else {
                continue;
            };
            let Some(space_id) = space_obj.get("id").and_then(Value::as_str) else {
                continue;
            };
            if space_id.is_empty() || ids.contains(space_id) {
                continue;
            }
            let Some(raw_tabs) = space_obj.get("tabs").and_then(Value::as_array) else {
                continue;
            };
            ids.insert(space_id.to_string());
            let mut group = Group {
                id: space_id.to_string(),
                label: String::new(),
                folder: None,
                tabs: Vec::new(),
            };

            for tab in raw_tabs {
                let Some(tab_obj) = tab.as_object() else {
                    continue;
                };
                let Some(tab_id) = tab_obj.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if tab_id.is_empty() || ids.contains(tab_id) {
                    continue;
                }
                ids.insert(tab_id.to_string());

                let mut held: Vec<&'a HcTerminal> = Vec::new();
                let tree = tab_obj.get("root").and_then(|root_val| {
                    let mut take = |addr: &str| -> Option<&'a HcTerminal> {
                        let t = *live.get(addr)?;
                        if !placed.insert(addr.to_string()) {
                            return None;
                        }
                        Some(t)
                    };
                    app_tree(root_val, &mut take, &mut held)
                });
                let tab_name = tab_obj.get("name").and_then(Value::as_str);

                if held.is_empty() {
                    group.tabs.push(ShownTab {
                        id: tab_id.to_string(),
                        label: tab_name.unwrap_or("").to_string(),
                        terminals: Vec::new(),
                        root: None,
                        kept: false,
                        app_named: true,
                    });
                    continue;
                }

                let first = held[0];
                let where_parts = where_of(first);
                let where_tab = where_parts
                    .as_ref()
                    .and_then(|w| w.get(1))
                    .map(String::as_str);
                let app_name = non_empty(tab_name)
                    .or_else(|| non_empty(where_tab))
                    .unwrap_or("");
                let label = if !app_name.is_empty() {
                    app_name.to_string()
                } else {
                    first
                        .labels
                        .as_ref()
                        .and_then(|l| l.get(TAB_NAME_LABEL))
                        .cloned()
                        .unwrap_or_default()
                };
                let resolved_root = tree.map(|t| {
                    resolve_app_node(
                        &t,
                        Extent {
                            width: LAYOUT_AREA.width as f64,
                            height: LAYOUT_AREA.height as f64,
                        },
                    )
                });

                group.tabs.push(ShownTab {
                    id: tab_id.to_string(),
                    label,
                    terminals: held,
                    root: resolved_root,
                    kept: false,
                    app_named: !app_name.is_empty(),
                });

                if group.label.is_empty() {
                    let space_name = space_obj.get("name").and_then(Value::as_str);
                    let folder = space_obj.get("folder").and_then(Value::as_str);
                    let where_space = where_parts
                        .as_ref()
                        .and_then(|w| w.first())
                        .map(String::as_str);
                    let ws_label = first
                        .labels
                        .as_ref()
                        .and_then(|l| l.get(WORKSPACE_NAME_LABEL))
                        .map(String::as_str);
                    group.label = non_empty(space_name)
                        .or_else(|| non_empty(where_space))
                        .or_else(|| non_empty(ws_label))
                        .map(ToString::to_string)
                        .unwrap_or_else(|| {
                            if let Some(f) = non_empty(folder) {
                                path_basename(f)
                            } else {
                                let cwd = first
                                    .foreground
                                    .as_ref()
                                    .and_then(|fg| fg.cwd.as_deref())
                                    .unwrap_or(first.cwd.as_str());
                                path_basename(cwd)
                            }
                        });
                }
            }

            if group.label.is_empty()
                && let Some(sn) = space_obj.get("name").and_then(Value::as_str)
            {
                group.label = sn.to_string();
            }
            if let Some(f) = non_empty(space_obj.get("folder").and_then(Value::as_str)) {
                group.folder = Some(f.to_string());
            }
            result.push(group);
        }
    }

    // Unplaced live terminals
    let mut rest: Vec<&'a HcTerminal> = Vec::new();
    for (&addr, &terminal) in &live {
        if placed.contains(addr) {
            continue;
        }
        let where_parts = where_of(terminal);
        let where_space = where_parts
            .as_ref()
            .and_then(|w| w.first())
            .map(String::as_str);
        let where_tab = where_parts
            .as_ref()
            .and_then(|w| w.get(1))
            .map(String::as_str);
        let space_id = terminal
            .labels
            .as_ref()
            .and_then(|l| l.get(SPACE_LABEL))
            .map(String::as_str)
            .filter(|s| !s.is_empty());

        let Some(space_id) = space_id else {
            rest.push(terminal);
            continue;
        };

        let existing_idx = result.iter().position(|g| g.id == space_id);
        if existing_idx.is_none() && ids.contains(space_id) {
            rest.push(terminal);
            continue;
        }

        let group_idx = match existing_idx {
            Some(idx) => idx,
            None => {
                let ws_label = terminal
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(WORKSPACE_NAME_LABEL))
                    .map(String::as_str);
                let label = non_empty(where_space)
                    .or_else(|| non_empty(ws_label))
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        let cwd = terminal
                            .foreground
                            .as_ref()
                            .and_then(|fg| fg.cwd.as_deref())
                            .unwrap_or(terminal.cwd.as_str());
                        path_basename(cwd)
                    });
                ids.insert(space_id.to_string());
                result.push(Group {
                    id: space_id.to_string(),
                    label,
                    folder: None,
                    tabs: Vec::new(),
                });
                result.len() - 1
            }
        };

        let group = &mut result[group_idx];
        if group.label.is_empty() {
            let ws_label = terminal
                .labels
                .as_ref()
                .and_then(|l| l.get(WORKSPACE_NAME_LABEL))
                .map(String::as_str);
            group.label = non_empty(where_space)
                .or_else(|| non_empty(ws_label))
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    let path = group
                        .folder
                        .as_deref()
                        .or_else(|| {
                            terminal
                                .foreground
                                .as_ref()
                                .and_then(|fg| fg.cwd.as_deref())
                        })
                        .unwrap_or(terminal.cwd.as_str());
                    path_basename(path)
                });
        }

        let labeled = terminal
            .labels
            .as_ref()
            .and_then(|l| l.get(TAB_LABEL))
            .map(String::as_str)
            .filter(|s| !s.is_empty());

        let mut tab_id = match labeled {
            Some(lbl) if !ids.contains(lbl) || group.tabs.iter().any(|t| t.id == lbl) => {
                lbl.to_string()
            }
            _ => format!("{space_id}:{}", terminal.address),
        };
        let mut n = 2usize;
        while Some(tab_id.as_str()) != labeled
            && ids.contains(&tab_id)
            && !group.tabs.iter().any(|t| t.id == tab_id)
        {
            tab_id = format!("{space_id}:{}:{n}", terminal.address);
            n += 1;
        }

        let tab_name_fallback = terminal
            .labels
            .as_ref()
            .and_then(|l| l.get(TAB_NAME_LABEL))
            .map(String::as_str);

        if let Some(tab) = group.tabs.iter_mut().find(|t| t.id == tab_id) {
            if tab.label.is_empty() {
                tab.label = non_empty(where_tab)
                    .or_else(|| non_empty(tab_name_fallback))
                    .unwrap_or("")
                    .to_string();
                tab.app_named = non_empty(where_tab).is_some();
            }
            let count = tab.terminals.len();
            tab.root = besides(tab.root.take(), count, &terminal.address);
            tab.terminals.push(terminal);
        } else {
            ids.insert(tab_id.clone());
            group.tabs.push(ShownTab {
                id: tab_id.clone(),
                label: non_empty(where_tab)
                    .or_else(|| non_empty(tab_name_fallback))
                    .unwrap_or("")
                    .to_string(),
                terminals: vec![terminal],
                root: None,
                kept: own && Some(tab_id.as_str()) == labeled,
                app_named: non_empty(where_tab).is_some(),
            });
        }
    }

    // Clear app-assigned tab names that simply repeat the tab's first agent's name
    for group in &mut result {
        for tab in &mut group.tabs {
            if tab.app_named && named_after_agent(&tab.label, &tab.terminals, host) {
                tab.label.clear();
            }
        }
    }

    // Place helper terminals right after their parent's tab
    let mut tab_of: HashMap<String, (usize, String)> = HashMap::new();
    for (g_idx, group) in result.iter().enumerate() {
        for tab in &group.tabs {
            for terminal in &tab.terminals {
                tab_of.insert(terminal.address.clone(), (g_idx, tab.id.clone()));
            }
        }
    }

    // child_tab_id -> parent_tab_id
    let mut under: HashMap<String, String> = HashMap::new();
    let is_below = |under: &HashMap<String, String>, tab_id: &str, ancestor_id: &str| -> bool {
        let mut at = under.get(tab_id);
        while let Some(parent_tab) = at {
            if parent_tab == ancestor_id {
                return true;
            }
            at = under.get(parent_tab);
        }
        false
    };

    let mut waiting = rest;
    let mut moved = true;
    while moved {
        moved = false;
        let mut still = Vec::new();
        for terminal in waiting {
            let home = terminal
                .parent
                .as_deref()
                .and_then(|p| tab_of.get(p).cloned());
            let Some((group_idx, parent_tab_id)) = home else {
                still.push(terminal);
                continue;
            };
            let group_id = result[group_idx].id.clone();
            let mut tab_id = format!("{group_id}:{}", terminal.address);
            let mut n = 2usize;
            while ids.contains(&tab_id) {
                tab_id = format!("{group_id}:{}:{n}", terminal.address);
                n += 1;
            }
            ids.insert(tab_id.clone());

            let label = terminal
                .labels
                .as_ref()
                .and_then(|l| l.get(TAB_NAME_LABEL))
                .filter(|s| !s.is_empty())
                .or_else(|| terminal.name.as_ref().filter(|s| !s.is_empty()))
                .cloned()
                .unwrap_or_else(|| terminal.address.clone());

            let new_tab = ShownTab {
                id: tab_id.clone(),
                label,
                terminals: vec![terminal],
                root: None,
                kept: false,
                app_named: false,
            };

            let group_tabs = &mut result[group_idx].tabs;
            let parent_pos = group_tabs
                .iter()
                .position(|t| t.id == parent_tab_id)
                .unwrap_or(group_tabs.len().saturating_sub(1));
            let mut at = parent_pos + 1;
            while at < group_tabs.len() && is_below(&under, &group_tabs[at].id, &parent_tab_id) {
                at += 1;
            }
            group_tabs.insert(at, new_tab);
            under.insert(tab_id.clone(), parent_tab_id);
            tab_of.insert(terminal.address.clone(), (group_idx, tab_id));
            moved = true;
        }
        waiting = still;
    }

    // Order remaining ungrouped terminals so helpers follow their parent in Other terminals
    let left: HashSet<&str> = waiting.iter().map(|t| t.address.as_str()).collect();
    let mut helpers_of: HashMap<&str, Vec<&'a HcTerminal>> = HashMap::new();
    for &terminal in &waiting {
        if let Some(parent) = terminal.parent.as_deref()
            && parent != terminal.address
            && left.contains(parent)
        {
            helpers_of.entry(parent).or_default().push(terminal);
        }
    }

    let mut ordered_rest: Vec<&'a HcTerminal> = Vec::new();
    let mut added: HashSet<&str> = HashSet::new();
    fn add_dfs<'a>(
        terminal: &'a HcTerminal,
        helpers_of: &HashMap<&str, Vec<&'a HcTerminal>>,
        added: &mut HashSet<&'a str>,
        out: &mut Vec<&'a HcTerminal>,
    ) {
        if !added.insert(terminal.address.as_str()) {
            return;
        }
        out.push(terminal);
        if let Some(children) = helpers_of.get(terminal.address.as_str()) {
            for &child in children {
                add_dfs(child, helpers_of, added, out);
            }
        }
    }

    for &terminal in &waiting {
        if terminal.parent.as_deref().is_none_or(|p| !left.contains(p)) {
            add_dfs(terminal, &helpers_of, &mut added, &mut ordered_rest);
        }
    }
    for &terminal in &waiting {
        add_dfs(terminal, &helpers_of, &mut added, &mut ordered_rest);
    }

    let mut shown: Vec<Group<'a>> = result
        .into_iter()
        .map(|mut group| {
            group.tabs.retain(|tab| !tab.terminals.is_empty());
            group
        })
        .filter(|group| !group.tabs.is_empty())
        .collect();

    if !ordered_rest.is_empty() {
        let other_tabs = ordered_rest
            .into_iter()
            .map(|terminal| {
                let label = terminal
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(TAB_NAME_LABEL))
                    .filter(|s| !s.is_empty())
                    .or_else(|| terminal.name.as_ref().filter(|s| !s.is_empty()))
                    .cloned()
                    .unwrap_or_else(|| terminal.address.clone());
                ShownTab {
                    id: format!("{OTHER_WORKSPACE_ID}:{}", terminal.address),
                    label,
                    terminals: vec![terminal],
                    root: None,
                    kept: false,
                    app_named: false,
                }
            })
            .collect();
        shown.push(Group {
            id: OTHER_WORKSPACE_ID.to_string(),
            label: "Other terminals".to_string(),
            folder: None,
            tabs: other_tabs,
        });
    }

    shown
}

/// Computes plan summary from optional plan steps (`shared/plans.ts`).
#[must_use]
pub fn plan_summary(steps: Option<&[PlanStep]>) -> Option<PlanSummary> {
    let steps = steps?;
    if steps.is_empty() {
        return None;
    }
    let current = steps
        .iter()
        .find(|s| s.status == "in_progress")
        .map(|s| s.active.clone().unwrap_or_else(|| s.label.clone()));
    let done = steps.iter().filter(|s| s.status == "completed").count();
    Some(PlanSummary {
        done,
        total: steps.len(),
        current,
    })
}

/// Parses `ovis.worktree` label into `HerdrWorkspaceWorktree`, delegated to `ovis-herdr-env::worktrees`.
#[must_use]
pub fn worktree_of_labels(
    labels: Option<&IndexMap<String, String>>,
) -> Option<HerdrWorkspaceWorktree> {
    let map: std::collections::BTreeMap<String, String> = labels?
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    ovis_herdr_env::worktrees::worktree_of_labels(Some(&map))
}

/// Extracts `agent_kind`, `agent_message`, and `agent_progress` from an OSC 7501 status report.
#[must_use]
pub fn reported_facts(status: Option<&HcStatus>) -> ReportedFacts {
    let Some(s) = status else {
        return ReportedFacts::default();
    };
    if agy_plan_review(Some(s)) {
        return ReportedFacts::default();
    }
    let agent_kind = if s.state == "blocked" {
        s.kind.as_ref().filter(|k| !k.is_empty()).cloned()
    } else {
        None
    };
    let agent_message = if s.state == "blocked" {
        s.msg.as_ref().filter(|m| !is_js_blank(m)).cloned()
    } else {
        None
    };
    let agent_progress = if s.state == "working" || s.state == "blocked" {
        s.progress.as_ref().and_then(|v| {
            if let Some(u) = v.as_u64() {
                (u <= 100).then_some(u as u8)
            } else if let Some(f) = v.as_f64()
                && f.is_finite()
                && f.fract() == 0.0
                && (0.0..=100.0).contains(&f)
            {
                Some(f as u8)
            } else {
                None
            }
        })
    } else {
        None
    };
    ReportedFacts {
        agent_kind,
        agent_message,
        agent_progress,
    }
}

fn pane_of(
    terminal: &HcTerminal,
    workspace_id: &str,
    tab_id: &str,
    shown: &HashSet<String>,
    host: CoreHost,
    first_turn: Option<FirstTurnFn<'_>>,
    session_of: Option<SessionOfFn<'_>>,
) -> HerdrPane {
    let cwd = terminal
        .foreground
        .as_ref()
        .and_then(|f| f.cwd.as_deref())
        .unwrap_or(terminal.cwd.as_str())
        .to_string();
    let session = if terminal.acp.is_some() {
        None
    } else {
        session_of.and_then(|f| f(terminal))
    };
    let plan = plan_summary(terminal.acp.as_ref().and_then(|a| a.plan.as_deref()));
    let time = if terminal.acp.is_some() {
        None
    } else {
        core_status_time(terminal.status.as_ref(), terminal.status_ms.as_ref())
    };
    let parent_pane_id = terminal
        .parent
        .as_ref()
        .filter(|p| !p.is_empty() && p.as_str() != terminal.address && shown.contains(p.as_str()))
        .cloned();
    let is_kept_tab = terminal
        .labels
        .as_ref()
        .and_then(|l| l.get(SPACE_LABEL))
        .map(String::as_str)
        == Some(workspace_id)
        && terminal
            .labels
            .as_ref()
            .and_then(|l| l.get(TAB_LABEL))
            .map(String::as_str)
            == Some(tab_id);
    let own_tab = if is_kept_tab { None } else { Some(true) };

    let facts = if let Some(acp) = &terminal.acp {
        ReportedFacts {
            agent_kind: if acp.status == "blocked" {
                Some("permission".to_string())
            } else {
                None
            },
            agent_message: None,
            agent_progress: None,
        }
    } else {
        reported_facts(terminal.status.as_ref())
    };

    let agent = if let Some(acp) = &terminal.acp {
        acp.agent.clone()
    } else {
        agent_of(terminal, host)
    };
    let agent_status = if let Some(acp) = &terminal.acp {
        acp.status.clone()
    } else {
        shown_status_of(
            terminal.status.as_ref(),
            terminal.turn,
            terminal.labels.as_ref(),
            first_turn.map(|f| f(terminal)),
        )
    };
    let label = terminal
        .labels
        .as_ref()
        .and_then(|l| l.get(PANE_NAME_LABEL))
        .filter(|s| !s.is_empty())
        .or_else(|| terminal.name.as_ref().filter(|s| !s.is_empty()))
        .cloned();
    // T855r3: expose ONLY allowlisted role & project labels to web (never all herdr labels).
    let labels = terminal.labels.as_ref().and_then(|raw| {
        let mut out = std::collections::BTreeMap::new();
        for key in ["codinghub.role", "codinghub.project"] {
            if let Some(v) = raw.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                out.insert(key.to_string(), v.to_string());
            }
        }
        (!out.is_empty()).then_some(out)
    });

    HerdrPane {
        core_status_time: time,
        agent_session: session,
        acp_child: terminal.acp.as_ref().map(|_| true),
        acp_hold: terminal.acp.as_ref().and_then(|a| a.hold.clone()),
        parent_pane_id,
        own_tab,
        agent_kind: facts.agent_kind,
        agent_message: facts.agent_message,
        agent_progress: facts.agent_progress,
        plan,
        pane_id: terminal.address.clone(),
        terminal_id: terminal.address.clone(),
        grid: Some(TerminalGrid {
            cols: terminal.cols,
            rows: terminal.rows,
        }),
        workspace_id: workspace_id.to_string(),
        tab_id: tab_id.to_string(),
        agent,
        agent_status,
        cwd: Some(cwd.clone()),
        foreground_cwd: Some(cwd),
        title: terminal.title.clone(),
        terminal_title: terminal.title.clone(),
        label,
        labels,
        focused: false,
        revision: terminal.turn.unwrap_or(0),
    }
}

/// Converts a `HerdrPane` into an `AgentInfo` entry for `SessionSnapshot.agents`.
#[must_use]
pub fn agent_info_of(pane: &HerdrPane) -> AgentInfo {
    AgentInfo {
        pane_id: pane.pane_id.clone(),
        terminal_id: pane.terminal_id.clone(),
        workspace_id: pane.workspace_id.clone(),
        tab_id: pane.tab_id.clone(),
        agent: pane.agent.clone(),
        agent_session: pane.agent_session.clone(),
        agent_status: pane.agent_status.clone(),
        cwd: pane.cwd.clone(),
        foreground_cwd: pane.foreground_cwd.clone(),
        title: pane.title.clone(),
        terminal_title: pane.terminal_title.clone(),
        focused: false,
        revision: pane.revision,
    }
}

fn kept_grouping(placed: &[Group<'_>]) -> Vec<Grouping> {
    placed
        .iter()
        .filter(|g| g.id != OTHER_WORKSPACE_ID && g.tabs.iter().any(|t| t.kept))
        .map(|g| Grouping {
            id: g.id.clone(),
            tabs: g
                .tabs
                .iter()
                .filter(|t| t.kept)
                .map(|t| GroupingTab {
                    id: t.id.clone(),
                    panes: t
                        .terminals
                        .iter()
                        .map(|term| term.address.clone())
                        .collect(),
                })
                .collect(),
        })
        .collect()
}

/// Reconciles `ovis_doc` against the kept workspace/tab groupings derived from `terminals`.
#[must_use]
pub fn kept_layout(terminals: &[HcTerminal], ovis_doc: Option<&Value>) -> OvisLayout {
    let parsed = ovis_doc.and_then(parse_ovis_layout);
    let grouped = groups(terminals, None, CoreHost::Linux);
    reconcile(parsed.as_ref(), &kept_grouping(&grouped))
}

fn arranged<'a>(
    placed: Vec<Group<'a>>,
    ovis_doc: Option<&Value>,
) -> (Vec<Group<'a>>, HashMap<String, String>) {
    let mut zoomed: HashMap<String, String> = HashMap::new();
    let parsed = ovis_doc.and_then(parse_ovis_layout);
    let layout = reconcile(parsed.as_ref(), &kept_grouping(&placed));

    let mut by_id: IndexMap<String, Group<'a>> =
        placed.into_iter().map(|g| (g.id.clone(), g)).collect();

    let mut ordered: Vec<Group<'a>> = Vec::with_capacity(by_id.len());
    for ws in &layout.workspaces {
        if let Some(group) = by_id.shift_remove(&ws.id) {
            ordered.push(group);
        }
    }
    for (_, group) in by_id {
        ordered.push(group);
    }
    ordered.sort_by_key(|g| usize::from(g.id == OTHER_WORKSPACE_ID));

    for ws in &layout.workspaces {
        let Some(group) = ordered.iter_mut().find(|g| g.id == ws.id) else {
            continue;
        };
        let mut lead: Vec<ShownTab<'a>> = Vec::new();
        let mut runs: HashMap<String, Vec<ShownTab<'a>>> = HashMap::new();
        let mut current_key: Option<String> = None;

        for tab in std::mem::take(&mut group.tabs) {
            if tab.kept {
                let key = tab.id.clone();
                runs.insert(key.clone(), vec![tab]);
                current_key = Some(key);
            } else if let Some(ref key) = current_key {
                if let Some(run) = runs.get_mut(key) {
                    run.push(tab);
                }
            } else {
                lead.push(tab);
            }
        }

        let mut reordered_tabs = lead;
        for tab in &ws.tabs {
            if let Some(run) = runs.remove(&tab.id) {
                reordered_tabs.extend(run);
            }
        }
        group.tabs = reordered_tabs;

        for tab in &ws.tabs {
            if let Some(shown_tab) = group.tabs.iter_mut().find(|t| t.id == tab.id) {
                shown_tab.root = Some(tab.root.clone());
                if let Some(ref z) = tab.zoomed {
                    zoomed.insert(tab.id.clone(), z.clone());
                }
            }
        }
    }

    (ordered, zoomed)
}

/// Options configuring `build_snapshot`.
#[derive(Default)]
pub struct SnapshotOptions<'a> {
    pub first_turn: Option<FirstTurnFn<'a>>,
    pub ovis_doc: Option<&'a Value>,
    pub session_of: Option<SessionOfFn<'a>>,
    pub host: Option<CoreHost>,
}

/// Normalizes `herdr-core` terminals and layout document into a `SessionSnapshot`.
#[must_use]
pub fn build_snapshot(
    terminals: &[HcTerminal],
    layout: Option<&Value>,
    version: &str,
    options: SnapshotOptions<'_>,
) -> SessionSnapshot {
    let host = options.host.unwrap_or(CoreHost::Linux);
    let own = layout.is_none() || layout.is_some_and(Value::is_null);
    let grouped = groups(terminals, layout, host);
    let (placed, zoomed) = if own {
        arranged(grouped, options.ovis_doc)
    } else {
        (grouped, HashMap::new())
    };

    let shown: HashSet<String> = placed
        .iter()
        .flat_map(|g| g.tabs.iter())
        .flat_map(|t| t.terminals.iter())
        .map(|term| term.address.clone())
        .collect();

    let mut workspaces = Vec::new();
    let mut tabs = Vec::new();
    let mut panes = Vec::new();
    let mut layouts = Vec::new();

    for (index, group) in placed.iter().enumerate() {
        let mut group_panes: Vec<HerdrPane> = Vec::new();
        for (tab_index, tab) in group.tabs.iter().enumerate() {
            let by_addr: HashMap<&str, &HcTerminal> = tab
                .terminals
                .iter()
                .map(|t| (t.address.as_str(), *t))
                .collect();
            let root = match &tab.root {
                Some(r) => r.clone(),
                None => {
                    let addrs: Vec<String> =
                        tab.terminals.iter().map(|t| t.address.clone()).collect();
                    match side_by_side(&addrs) {
                        Ok(r) => r,
                        Err(_) => continue,
                    }
                }
            };
            let cut = place(&root, LAYOUT_AREA);
            let mut tab_panes: Vec<HerdrPane> = Vec::with_capacity(cut.panes.len());
            for placed_pane in &cut.panes {
                if let Some(&term) = by_addr.get(placed_pane.pane_id.as_str()) {
                    tab_panes.push(pane_of(
                        term,
                        &group.id,
                        &tab.id,
                        &shown,
                        host,
                        options.first_turn,
                        options.session_of,
                    ));
                }
            }
            if tab_panes.is_empty() {
                continue;
            }
            let alone = zoomed.get(&tab.id).cloned();
            let focused = alone
                .clone()
                .unwrap_or_else(|| tab_panes[0].pane_id.clone());
            let tab_statuses: Vec<&str> =
                tab_panes.iter().map(|p| p.agent_status.as_str()).collect();

            tabs.push(TabInfo {
                tab_id: tab.id.clone(),
                workspace_id: group.id.clone(),
                label: if tab.label.is_empty() {
                    (tab_index + 1).to_string()
                } else {
                    tab.label.clone()
                },
                number: tab_index + 1,
                agent_status: roll_up(&tab_statuses),
                focused: false,
                pane_count: tab_panes.len(),
            });

            layouts.push(crate::types::PaneLayoutSnapshot {
                workspace_id: group.id.clone(),
                tab_id: tab.id.clone(),
                area: LAYOUT_AREA,
                focused_pane_id: focused.clone(),
                panes: cut
                    .panes
                    .into_iter()
                    .map(|p| crate::types::PaneLayoutPane {
                        focused: p.pane_id == focused,
                        pane_id: p.pane_id,
                        rect: p.rect,
                    })
                    .collect(),
                splits: cut.splits,
                zoomed: alone.is_some(),
            });

            group_panes.extend(tab_panes);
        }

        let worktree = if !own || group.id == OTHER_WORKSPACE_ID {
            None
        } else {
            group
                .tabs
                .iter()
                .flat_map(|t| t.terminals.iter())
                .find_map(|term| worktree_of_labels(term.labels.as_ref()))
        };

        let group_statuses: Vec<&str> = group_panes
            .iter()
            .map(|p| p.agent_status.as_str())
            .collect();
        let active_tab_id = group.tabs.first().map(|t| t.id.clone()).unwrap_or_default();

        workspaces.push(WorkspaceInfo {
            worktree,
            workspace_id: group.id.clone(),
            label: group.label.clone(),
            number: index + 1,
            active_tab_id,
            agent_status: roll_up(&group_statuses),
            focused: false,
            pane_count: group_panes.len(),
            tab_count: group.tabs.len(),
        });

        panes.extend(group_panes);
    }

    let agents: Vec<AgentInfo> = panes
        .iter()
        .filter(|p| p.agent.as_deref().is_some_and(|a| !a.is_empty()))
        .map(agent_info_of)
        .collect();

    SessionSnapshot {
        version: version.to_string(),
        protocol: HERDR_PROTOCOL,
        workspaces,
        tabs,
        panes,
        layouts,
        agents,
        focused_workspace_id: None,
        focused_tab_id: None,
        focused_pane_id: None,
        logout_warning: None,
    }
}

fn shell_program_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|/)(?:sh|bash|dash|zsh)$").ok())
        .as_ref()
}

fn shell_c_flag_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^-[a-z]*c[a-z]*$").ok())
        .as_ref()
}

/// Returns `true` if `foreground` is a POSIX shell executing a `-c` command string.
#[must_use]
pub fn runs_command_string(foreground: Option<&HcForeground>) -> bool {
    let Some(argv) = foreground.and_then(|f| f.argv.as_deref()) else {
        return false;
    };
    let program = argv.first().map_or("", String::as_str);
    let flags = argv.get(1).map_or("", String::as_str);
    shell_program_regex().is_some_and(|re| re.is_match(program))
        && shell_c_flag_regex().is_some_and(|re| re.is_match(flags))
}

/// Builds `PaneProcessInfo` for a terminal and optional foreground job child processes.
#[must_use]
pub fn process_info_of(terminal: &HcTerminal, job: Option<&[JobProcess]>) -> PaneProcessInfo {
    let foreground = terminal.foreground.as_ref();
    let foreground_processes = match foreground {
        Some(fg) => {
            let mut list = vec![PaneProcessInfoProcess {
                name: fg.name.clone(),
                pid: fg.pid,
                argv: fg.argv.clone(),
                argv0: fg.argv.as_ref().and_then(|a| a.first().cloned()),
                cmdline: fg.argv.as_ref().map(|a| a.join(" ")),
                cwd: fg.cwd.clone(),
            }];
            if let Some(children) = job {
                for child in children {
                    list.push(PaneProcessInfoProcess {
                        name: child.name.clone(),
                        pid: child.pid,
                        argv: Some(child.argv.clone()),
                        argv0: child.argv.first().cloned(),
                        cmdline: Some(child.argv.join(" ")),
                        cwd: None,
                    });
                }
            }
            list
        }
        None => Vec::new(),
    };
    PaneProcessInfo {
        pane_id: terminal.address.clone(),
        shell_pid: terminal.pid,
        foreground_process_group_id: foreground.map(|f| f.pid),
        foreground_processes,
    }
}

fn hc_key_char_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9`\\\[\],=\-.';/]$").ok())
        .as_ref()
}

fn is_printable(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    chars.next().is_none() && ch >= ' ' && ch != '\x7f'
}

/// Converts a herdr key name into direct terminal bytes when `hc`'s encoder is not needed.
#[must_use]
pub fn key_bytes(key: &str) -> Option<String> {
    if is_printable(key) {
        return Some(key.to_string());
    }
    let lower = key.to_lowercase();
    match lower.as_str() {
        "enter" | "return" => return Some("\r".to_string()),
        "tab" => return Some("\t".to_string()),
        "backspace" => return Some("\x7f".to_string()),
        _ => {}
    }
    let parts: Vec<&str> = key.split('+').collect();
    let &last = parts.last()?;
    let character = if last == "plus" { "+" } else { last };
    let mods: Vec<String> = parts[..parts.len().saturating_sub(1)]
        .iter()
        .map(|m| m.to_lowercase())
        .collect();
    if !is_printable(character)
        || hc_key_char_regex().is_some_and(|re| re.is_match(&character.to_lowercase()))
    {
        return None;
    }
    if !mods.iter().all(|m| m == "alt" || m == "shift") {
        return None;
    }
    let has_alt = mods.iter().any(|m| m == "alt");
    if has_alt {
        Some(format!("\x1b{character}"))
    } else {
        Some(character.to_string())
    }
}

/// Normalizes a herdr key name to `herdr-core`'s `terminal.keys` convention (`c-` -> `ctrl+`).
#[must_use]
pub fn hc_key_name(key: &str) -> String {
    let lower = key.to_lowercase();
    if let Some(rest) = lower.strip_prefix("c-") {
        format!("ctrl+{rest}")
    } else {
        lower
    }
}
