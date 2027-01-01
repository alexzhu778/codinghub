#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};

use ovis_herdr_layout::LayoutError;
use ovis_herdr_layout::layout_doc::{
    Grouping, LAYOUT_AREA, LayoutNode, OvisLayout, PaneDirection, SplitDirection, clamp_ratio,
    foreign_layout, leaves, neighbour, parse_ovis_layout, place, reconcile, resize_leaf, set_ratio,
    side_by_side, split_leaf, swap_leaves,
};
use ovis_herdr_layout::layout_ops::{
    CloseTarget, RESIZE_STEP, RenameTarget, ZoomMode, close_targets, collapse_edit,
    move_beside_edit, owns_layout, passthrough_edit, ratio_edit, rename_plan, resize_edit,
    split_edit, swap_edit, tab_order_edit, workspace_order_edit, zoom_edit,
};
use ovis_herdr_layout::snapshot::{
    SnapshotOptions, build_snapshot, hc_key_name, kept_layout, key_bytes, process_info_of,
    status_time_supported,
};
use ovis_herdr_layout::types::{CoreHost, HcTerminal, JobProcess, PaneLayoutRect, SessionSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    // layout-doc
    ClampRatio {
        ratio: f64,
    },
    ParseOvisLayout {
        value: Value,
    },
    ForeignLayout {
        value: Option<Value>,
    },
    Leaves {
        node: LayoutNode,
    },
    SideBySide {
        panes: Vec<String>,
    },
    Reconcile {
        doc: Option<OvisLayout>,
        shown: Vec<Grouping>,
    },
    Place {
        root: LayoutNode,
        area: Option<PaneLayoutRect>,
    },
    SplitLeaf {
        root: LayoutNode,
        target: String,
        added: String,
        direction: SplitDirection,
    },
    SwapLeaves {
        root: LayoutNode,
        a: String,
        b: String,
    },
    SetRatio {
        root: LayoutNode,
        path: Vec<bool>,
        ratio: f64,
    },
    ResizeLeaf {
        root: LayoutNode,
        pane: String,
        direction: PaneDirection,
        amount: Option<f64>,
    },
    Neighbour {
        root: LayoutNode,
        pane: String,
        direction: PaneDirection,
    },

    // snapshot
    BuildSnapshot {
        terminals: Vec<HcTerminal>,
        layout: Option<Value>,
        #[serde(rename = "coreVersion")]
        core_version: String,
        host: Option<String>,
        #[serde(rename = "ovisDoc")]
        ovis_doc: Option<Value>,
    },
    KeptLayout {
        terminals: Vec<HcTerminal>,
        #[serde(rename = "ovisDoc")]
        ovis_doc: Option<Value>,
    },
    KeyBytes {
        key: String,
    },
    HcKeyName {
        key: String,
    },
    ProcessInfoOf {
        terminal: Box<HcTerminal>,
        job: Option<Vec<JobProcess>>,
    },
    StatusTimeSupported {
        version: String,
    },

    // layout-ops
    OwnsLayout {
        doc: Option<Value>,
    },
    SplitEdit {
        layout: OvisLayout,
        target: String,
        added: String,
        direction: SplitDirection,
    },
    MoveBesideEdit {
        layout: OvisLayout,
        pane: String,
        #[serde(rename = "tabId")]
        tab_id: String,
        target: String,
        direction: SplitDirection,
    },
    SwapEdit {
        layout: OvisLayout,
        source: String,
        target: Option<String>,
        direction: Option<PaneDirection>,
    },
    RatioEdit {
        layout: OvisLayout,
        #[serde(rename = "tabId")]
        tab_id: String,
        path: Vec<bool>,
        ratio: f64,
    },
    ResizeEdit {
        layout: OvisLayout,
        pane: String,
        direction: PaneDirection,
        amount: Option<f64>,
    },
    ZoomEdit {
        layout: OvisLayout,
        pane: String,
        mode: ZoomMode,
    },
    PassthroughEdit {
        layout: OvisLayout,
        pane: String,
        on: bool,
    },
    CollapseEdit {
        layout: OvisLayout,
        #[serde(rename = "workspaceId")]
        workspace_id: String,
        on: bool,
    },
    TabOrderEdit {
        layout: OvisLayout,
        #[serde(rename = "workspaceId")]
        workspace_id: String,
        #[serde(rename = "tabId")]
        tab_id: String,
        siblings: Vec<String>,
        #[serde(rename = "insertIndex")]
        insert_index: i64,
    },
    WorkspaceOrderEdit {
        layout: OvisLayout,
        #[serde(rename = "workspaceId")]
        workspace_id: String,
        listed: Vec<String>,
        #[serde(rename = "insertIndex")]
        insert_index: i64,
    },
    CloseTargets {
        shown: SessionSnapshot,
        target: CloseTarget,
    },
    RenamePlan {
        shown: SessionSnapshot,
        target: RenameTarget,
    },
}

#[derive(Debug, Serialize)]
struct OkResponse {
    ok: bool,
    value: Value,
}

#[derive(Debug, Serialize)]
struct ErrBody<'a> {
    code: &'a str,
    message: String,
}

#[derive(Debug, Serialize)]
struct ErrResponse<'a> {
    ok: bool,
    error: ErrBody<'a>,
}

fn parse_host(host: Option<&str>) -> Option<CoreHost> {
    host.map(|h| match h {
        "macos" | "darwin" => CoreHost::Macos,
        "windows" | "win32" => CoreHost::Windows,
        "linux" => CoreHost::Linux,
        "elsewhere" => CoreHost::Elsewhere,
        _ => CoreHost::Unknown,
    })
}

fn handle(cmd: Command) -> Result<Value, LayoutError> {
    match cmd {
        Command::ClampRatio { ratio } => Ok(json!(clamp_ratio(ratio))),
        Command::ParseOvisLayout { value } => Ok(serde_json::to_value(parse_ovis_layout(&value))?),
        Command::ForeignLayout { value } => Ok(json!(foreign_layout(value.as_ref()))),
        Command::Leaves { node } => Ok(json!(leaves(&node))),
        Command::SideBySide { panes } => Ok(serde_json::to_value(side_by_side(&panes)?)?),
        Command::Reconcile { doc, shown } => {
            Ok(serde_json::to_value(reconcile(doc.as_ref(), &shown))?)
        }
        Command::Place { root, area } => Ok(serde_json::to_value(place(
            &root,
            area.unwrap_or(LAYOUT_AREA),
        ))?),
        Command::SplitLeaf {
            root,
            target,
            added,
            direction,
        } => Ok(serde_json::to_value(split_leaf(
            &root, &target, &added, direction,
        ))?),
        Command::SwapLeaves { root, a, b } => Ok(serde_json::to_value(swap_leaves(&root, &a, &b))?),
        Command::SetRatio { root, path, ratio } => {
            Ok(serde_json::to_value(set_ratio(&root, &path, ratio))?)
        }
        Command::ResizeLeaf {
            root,
            pane,
            direction,
            amount,
        } => Ok(serde_json::to_value(resize_leaf(
            &root,
            &pane,
            direction,
            amount.unwrap_or(RESIZE_STEP),
        ))?),
        Command::Neighbour {
            root,
            pane,
            direction,
        } => Ok(json!(neighbour(&root, &pane, direction))),

        Command::BuildSnapshot {
            terminals,
            layout,
            core_version,
            host,
            ovis_doc,
        } => {
            let options = SnapshotOptions {
                first_turn: None,
                ovis_doc: ovis_doc.as_ref(),
                session_of: None,
                host: parse_host(host.as_deref()),
            };
            let snap = build_snapshot(&terminals, layout.as_ref(), &core_version, options);
            Ok(serde_json::to_value(snap)?)
        }
        Command::KeptLayout {
            terminals,
            ovis_doc,
        } => Ok(serde_json::to_value(kept_layout(
            &terminals,
            ovis_doc.as_ref(),
        ))?),
        Command::KeyBytes { key } => Ok(json!(key_bytes(&key))),
        Command::HcKeyName { key } => Ok(json!(hc_key_name(&key))),
        Command::ProcessInfoOf { terminal, job } => Ok(serde_json::to_value(process_info_of(
            &terminal,
            job.as_deref(),
        ))?),
        Command::StatusTimeSupported { version } => Ok(json!(status_time_supported(&version))),

        Command::OwnsLayout { doc } => Ok(json!(owns_layout(doc.as_ref()))),
        Command::SplitEdit {
            layout,
            target,
            added,
            direction,
        } => Ok(serde_json::to_value(split_edit(
            &layout, &target, &added, direction,
        )?)?),
        Command::MoveBesideEdit {
            layout,
            pane,
            tab_id,
            target,
            direction,
        } => Ok(serde_json::to_value(move_beside_edit(
            &layout, &pane, &tab_id, &target, direction,
        )?)?),
        Command::SwapEdit {
            layout,
            source,
            target,
            direction,
        } => Ok(serde_json::to_value(swap_edit(
            &layout,
            &source,
            target.as_deref(),
            direction,
        )?)?),
        Command::RatioEdit {
            layout,
            tab_id,
            path,
            ratio,
        } => Ok(serde_json::to_value(ratio_edit(
            &layout, &tab_id, &path, ratio,
        ))?),
        Command::ResizeEdit {
            layout,
            pane,
            direction,
            amount,
        } => Ok(serde_json::to_value(resize_edit(
            &layout,
            &pane,
            direction,
            amount.unwrap_or(RESIZE_STEP),
        )?)?),
        Command::ZoomEdit { layout, pane, mode } => {
            Ok(serde_json::to_value(zoom_edit(&layout, &pane, mode)?)?)
        }
        Command::PassthroughEdit { layout, pane, on } => {
            Ok(serde_json::to_value(passthrough_edit(&layout, &pane, on)?)?)
        }
        Command::CollapseEdit {
            layout,
            workspace_id,
            on,
        } => Ok(serde_json::to_value(collapse_edit(
            &layout,
            &workspace_id,
            on,
        ))?),
        Command::TabOrderEdit {
            layout,
            workspace_id,
            tab_id,
            siblings,
            insert_index,
        } => Ok(serde_json::to_value(tab_order_edit(
            &layout,
            &workspace_id,
            &tab_id,
            &siblings,
            insert_index,
        )?)?),
        Command::WorkspaceOrderEdit {
            layout,
            workspace_id,
            listed,
            insert_index,
        } => Ok(serde_json::to_value(workspace_order_edit(
            &layout,
            &workspace_id,
            &listed,
            insert_index,
        )?)?),
        Command::CloseTargets { shown, target } => {
            Ok(serde_json::to_value(close_targets(&shown, &target)?)?)
        }
        Command::RenamePlan { shown, target } => {
            Ok(serde_json::to_value(rename_plan(&shown, &target)?)?)
        }
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Command>(trimmed) {
            Ok(cmd) => match handle(cmd) {
                Ok(value) => serde_json::to_string(&OkResponse { ok: true, value }),
                Err(err) => serde_json::to_string(&ErrResponse {
                    ok: false,
                    error: ErrBody {
                        code: err.code(),
                        message: err.to_string(),
                    },
                }),
            },
            Err(err) => serde_json::to_string(&ErrResponse {
                ok: false,
                error: ErrBody {
                    code: "invalid_request",
                    message: err.to_string(),
                },
            }),
        };
        let payload = response.unwrap_or_else(|e| {
            format!(r#"{{"ok":false,"error":{{"code":"serialize_error","message":"{e}"}}}}"#)
        });
        writeln!(out, "{payload}")?;
        out.flush()?;
    }
    Ok(())
}
