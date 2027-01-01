//! Boundary and store integration unit tests for `layout_ops` (>= 8 tests).

use indexmap::IndexMap;
use serde_json::json;

use ovis_herdr_layout::LayoutError;
use ovis_herdr_layout::layout_doc::{
    LayoutNode, OVIS_LAYOUT_DOC, OVIS_LAYOUT_SCHEMA, OvisLayout, PaneDirection, SplitDirection,
    TabLayout, WorkspaceLayout, leaves,
};
use ovis_herdr_layout::layout_ops::{
    CloseTarget, DocValue, LayoutStore, MemoryHcClient, NewShell, NewTab, RenameTarget, ShellPlace,
    ZoomMode, close_targets, collapse_edit, edit_layout, move_beside_edit, move_labels,
    new_shell_labels, owns_layout, passthrough_edit, ratio_edit, rename_plan, resize_edit,
    split_edit, swap_edit, tab_order_edit, workspace_order_edit, zoom_edit,
};
use ovis_herdr_layout::snapshot::{
    LAYOUT_DOC, OTHER_WORKSPACE_ID, SPACE_LABEL, SnapshotOptions, TAB_LABEL, WORKTREE_LABEL,
    build_snapshot,
};
use ovis_herdr_layout::types::{CoreHost, HcTerminal};

fn sample_layout() -> OvisLayout {
    OvisLayout {
        schema: OVIS_LAYOUT_SCHEMA,
        workspaces: vec![
            WorkspaceLayout {
                id: "ws1".to_string(),
                collapsed: None,
                tabs: vec![
                    TabLayout {
                        id: "tab1".to_string(),
                        root: LayoutNode::split(
                            SplitDirection::Right,
                            0.5,
                            LayoutNode::leaf("p1"),
                            LayoutNode::leaf("p2"),
                        ),
                        zoomed: Some("p1".to_string()),
                        passthrough: None,
                    },
                    TabLayout {
                        id: "tab2".to_string(),
                        root: LayoutNode::leaf("p3"),
                        zoomed: None,
                        passthrough: None,
                    },
                ],
            },
            WorkspaceLayout {
                id: "ws2".to_string(),
                collapsed: None,
                tabs: vec![TabLayout {
                    id: "tab3".to_string(),
                    root: LayoutNode::leaf("p4"),
                    zoomed: None,
                    passthrough: None,
                }],
            },
        ],
    }
}

#[test]
fn layout_ops_split_edit_clears_zoom_and_rejects_untracked_pane() {
    let layout = sample_layout();
    let res = split_edit(&layout, "p1", "p9", SplitDirection::Down).unwrap();
    let next = res.layout.unwrap();
    assert_eq!(next.workspaces[0].tabs[0].zoomed, None);
    assert_eq!(
        leaves(&next.workspaces[0].tabs[0].root),
        vec!["p1", "p9", "p2"]
    );

    let err = split_edit(&layout, "untracked", "p9", SplitDirection::Right).unwrap_err();
    assert!(matches!(err, LayoutError::Unsupported { .. }));
}

#[test]
fn layout_ops_move_beside_edit_handles_same_pane_cross_tab_and_missing_target() {
    let layout = sample_layout();
    let same = move_beside_edit(&layout, "p1", "tab1", "p1", SplitDirection::Down).unwrap();
    assert_eq!(same.layout, None);
    assert_eq!(same.reason.as_deref(), Some("same_pane"));

    let cross = move_beside_edit(&layout, "p3", "tab1", "p1", SplitDirection::Down).unwrap();
    assert_eq!(cross.layout, None);
    assert_eq!(cross.reason.as_deref(), Some("cross_tab"));

    let ok = move_beside_edit(&layout, "p2", "tab1", "p1", SplitDirection::Down).unwrap();
    let next = ok.layout.unwrap();
    assert_eq!(next.workspaces[0].tabs[0].zoomed, None);
    assert_eq!(leaves(&next.workspaces[0].tabs[0].root), vec!["p1", "p2"]);

    let missing_pane =
        move_beside_edit(&layout, "p1", "tab1", "nope", SplitDirection::Right).unwrap_err();
    assert!(matches!(missing_pane, LayoutError::PaneNotFound { .. }));

    let missing_tab =
        move_beside_edit(&layout, "p1", "bad-tab", "p1", SplitDirection::Right).unwrap_err();
    assert!(matches!(missing_tab, LayoutError::Unsupported { .. }));
}

#[test]
fn layout_ops_swap_edit_neighbour_and_error_reasons() {
    let layout = sample_layout();
    let swapped = swap_edit(&layout, "p1", None, Some(PaneDirection::Right)).unwrap();
    assert_eq!(swapped.target.as_deref(), Some("p2"));
    assert_eq!(
        leaves(&swapped.layout.unwrap().workspaces[0].tabs[0].root),
        vec!["p2", "p1"]
    );

    let no_nb = swap_edit(&layout, "p1", None, Some(PaneDirection::Left)).unwrap();
    assert_eq!(no_nb.layout, None);
    assert_eq!(no_nb.reason.as_deref(), Some("no_neighbor"));

    let same = swap_edit(&layout, "p1", Some("p1"), None).unwrap();
    assert_eq!(same.reason.as_deref(), Some("same_pane"));

    let cross = swap_edit(&layout, "p1", Some("p3"), None).unwrap();
    assert_eq!(cross.reason.as_deref(), Some("cross_tab"));
}

#[test]
fn layout_ops_zoom_passthrough_collapse_ratio_and_resize_edits() {
    let layout = sample_layout();
    // Zoom: single pane rejected with reason
    let single = zoom_edit(&layout, "p3", ZoomMode::Toggle).unwrap();
    assert_eq!(single.reason.as_deref(), Some("single_pane"));
    // Zoom: already zoomed
    let already = zoom_edit(&layout, "p1", ZoomMode::On).unwrap();
    assert_eq!(already.reason.as_deref(), Some("already_zoomed"));
    // Zoom: toggle off
    let unzoomed = zoom_edit(&layout, "p1", ZoomMode::Toggle)
        .unwrap()
        .layout
        .unwrap();
    assert_eq!(unzoomed.workspaces[0].tabs[0].zoomed, None);
    let already_off = zoom_edit(&unzoomed, "p1", ZoomMode::Off).unwrap();
    assert_eq!(already_off.reason.as_deref(), Some("already_unzoomed"));

    // Passthrough
    let pt_on = passthrough_edit(&layout, "p1", true)
        .unwrap()
        .layout
        .unwrap();
    assert_eq!(
        pt_on.workspaces[0].tabs[0].passthrough,
        Some(vec!["p1".to_string()])
    );
    assert_eq!(
        passthrough_edit(&pt_on, "p1", true)
            .unwrap()
            .reason
            .as_deref(),
        Some("already_on")
    );
    let pt_off = passthrough_edit(&pt_on, "p1", false)
        .unwrap()
        .layout
        .unwrap();
    assert_eq!(pt_off.workspaces[0].tabs[0].passthrough, None);

    // Collapse
    let col_on = collapse_edit(&layout, "ws1", true).layout.unwrap();
    assert_eq!(col_on.workspaces[0].collapsed, Some(true));
    assert_eq!(
        collapse_edit(&col_on, "ws1", true).reason.as_deref(),
        Some("already_collapsed")
    );
    assert_eq!(
        collapse_edit(&col_on, "missing", true).reason.as_deref(),
        Some("workspace_not_found")
    );

    // Ratio & resize
    let r_miss = ratio_edit(&layout, "tab2", &[], 0.4);
    assert_eq!(r_miss.reason.as_deref(), Some("split_not_found"));
    let r_ok = ratio_edit(&layout, "tab1", &[], 0.3).layout.unwrap();
    let res_ok = resize_edit(&r_ok, "p1", PaneDirection::Right, 0.1).unwrap();
    assert!(res_ok.layout.is_some());
}

#[test]
fn layout_ops_tab_and_workspace_reordering_with_out_of_range_guards() {
    let layout = sample_layout();
    // Out-of-range insert_index fails with InvalidParams
    let err_neg =
        tab_order_edit(&layout, "ws1", "tab2", &["tab1".into(), "tab2".into()], -1).unwrap_err();
    assert!(matches!(err_neg, LayoutError::InvalidParams { .. }));

    let err_hi =
        workspace_order_edit(&layout, "ws2", &["ws1".into(), "ws2".into()], 3).unwrap_err();
    assert!(matches!(err_hi, LayoutError::InvalidParams { .. }));

    // Valid reorder moves tab2 before tab1
    let moved_tab = tab_order_edit(&layout, "ws1", "tab2", &["tab1".into(), "tab2".into()], 0)
        .unwrap()
        .layout
        .unwrap();
    assert_eq!(
        moved_tab.workspaces[0]
            .tabs
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        vec!["tab2", "tab1"]
    );

    // Valid reorder moves ws2 before ws1
    let moved_ws = workspace_order_edit(&layout, "ws2", &["ws1".into(), "ws2".into()], 0)
        .unwrap()
        .layout
        .unwrap();
    assert_eq!(
        moved_ws
            .workspaces
            .iter()
            .map(|w| w.id.as_str())
            .collect::<Vec<_>>(),
        vec!["ws2", "ws1"]
    );
}

#[test]
fn layout_ops_close_targets_enforces_worktree_group_close_and_not_found() {
    let wt_main = json!({
        "repo_key": "/repo/.git",
        "repo_name": "repo",
        "repo_root": "/repo",
        "checkout_path": "/repo",
        "is_linked_worktree": false
    })
    .to_string();
    let wt_linked = json!({
        "repo_key": "/repo/.git",
        "repo_name": "repo",
        "repo_root": "/repo",
        "checkout_path": "/repo-wt",
        "is_linked_worktree": true
    })
    .to_string();

    let mut t1 = HcTerminal::live("t1", "/repo");
    let mut l1 = IndexMap::new();
    l1.insert(SPACE_LABEL.to_string(), "ws-main".to_string());
    l1.insert(TAB_LABEL.to_string(), "tab-main".to_string());
    l1.insert(WORKTREE_LABEL.to_string(), wt_main);
    t1.labels = Some(l1);

    let mut t2 = HcTerminal::live("t2", "/repo-wt");
    let mut l2 = IndexMap::new();
    l2.insert(SPACE_LABEL.to_string(), "ws-wt".to_string());
    l2.insert(TAB_LABEL.to_string(), "tab-wt".to_string());
    l2.insert(WORKTREE_LABEL.to_string(), wt_linked);
    t2.labels = Some(l2);

    let snap = build_snapshot(&[t1, t2], None, "0.1.23", SnapshotOptions::default());

    // Closing main workspace without group=true must fail with WorkspaceGroupCloseRequired
    let err = close_targets(
        &snap,
        &CloseTarget::Workspace {
            workspace: "ws-main".to_string(),
            group: false,
        },
    )
    .unwrap_err();
    assert!(matches!(
        err,
        LayoutError::WorkspaceGroupCloseRequired { .. }
    ));
    assert_eq!(err.code(), "workspace_group_close_required");

    // With group=true returns both main and linked worktree panes
    let all = close_targets(
        &snap,
        &CloseTarget::Workspace {
            workspace: "ws-main".to_string(),
            group: true,
        },
    )
    .unwrap();
    assert_eq!(all, vec!["t1", "t2"]);

    // Missing pane/tab/workspace return typed NotFound errors
    assert!(matches!(
        close_targets(&snap, &CloseTarget::Pane { pane: "x".into() }).unwrap_err(),
        LayoutError::PaneNotFound { .. }
    ));
    assert!(matches!(
        close_targets(&snap, &CloseTarget::Tab { tab: "x".into() }).unwrap_err(),
        LayoutError::TabNotFound { .. }
    ));
}

#[test]
fn layout_ops_rename_plan_and_label_builders() {
    let mut t1 = HcTerminal::live("t1", "/work");
    let mut l1 = IndexMap::new();
    l1.insert(SPACE_LABEL.to_string(), "ws1".to_string());
    l1.insert(TAB_LABEL.to_string(), "tab1".to_string());
    t1.labels = Some(l1);
    let snap = build_snapshot(&[t1], None, "0.1.23", SnapshotOptions::default());

    let plan = rename_plan(
        &snap,
        &RenameTarget::Pane {
            pane: "t1".to_string(),
            name: None,
        },
    )
    .unwrap();
    assert_eq!(plan.addresses, vec!["t1"]);
    assert_eq!(plan.labels.get("ovis.pane").map(String::as_str), Some(""));

    let shell_lbls = new_shell_labels(&ShellPlace::Workspace {
        space: "s1".to_string(),
        tab: "tb1".to_string(),
        name: Some("api".to_string()),
    });
    assert_eq!(
        shell_lbls.get("ovis.workspace").map(String::as_str),
        Some("api")
    );

    let moved_other = move_labels(None, "scratch");
    assert_eq!(moved_other.get(SPACE_LABEL).map(String::as_str), Some(""));
    assert_eq!(
        moved_other.get("ovis.tab").map(String::as_str),
        Some("scratch")
    );

    let moved_tab = move_labels(
        Some(&NewTab {
            space: "s2".to_string(),
            tab: "tb2".to_string(),
            workspace_name: "web".to_string(),
            worktree: IndexMap::new(),
        }),
        "logs",
    );
    assert_eq!(moved_tab.get(SPACE_LABEL).map(String::as_str), Some("s2"));
    assert_eq!(
        moved_tab.get("ovis.workspace").map(String::as_str),
        Some("web")
    );
}

#[test]
fn layout_ops_edit_layout_retries_conflict_and_rejects_app_owned_or_foreign() {
    let mut t1 = HcTerminal::live("t1", "/work");
    let mut l1 = IndexMap::new();
    l1.insert(SPACE_LABEL.to_string(), "ws1".to_string());
    l1.insert(TAB_LABEL.to_string(), "tab1".to_string());
    t1.labels = Some(l1);

    let hc = MemoryHcClient::new(vec![t1]);
    hc.conflict_once.set(true);
    let outcome = edit_layout(&hc, |layout| Ok(collapse_edit(layout, "ws1", true))).unwrap();
    assert!(outcome.changed);

    // App-owned core refuses edit
    hc.docs.borrow_mut().insert(
        LAYOUT_DOC.to_string(),
        DocValue {
            value: Some(json!({ "spaces": [] })),
            version: 1,
        },
    );
    assert!(!owns_layout(Some(&json!({ "spaces": [] }))));
    let err = edit_layout(&hc, |layout| Ok(collapse_edit(layout, "ws1", false))).unwrap_err();
    assert!(matches!(err, LayoutError::Unsupported { .. }));

    // Foreign ovis-layout schema refuses edit
    hc.docs.borrow_mut().remove(LAYOUT_DOC);
    hc.docs.borrow_mut().insert(
        OVIS_LAYOUT_DOC.to_string(),
        DocValue {
            value: Some(json!({ "schema": 99, "workspaces": [] })),
            version: 1,
        },
    );
    let err2 = edit_layout(&hc, |layout| Ok(collapse_edit(layout, "ws1", false))).unwrap_err();
    assert!(matches!(err2, LayoutError::Unsupported { .. }));
}

#[test]
fn layout_ops_store_create_split_rename_move_and_close_lifecycle() {
    let hc = MemoryHcClient::new(vec![]);
    let seq = std::cell::Cell::new(1u32);
    let store = LayoutStore::new(&hc, CoreHost::Linux).with_id_generator(|| {
        let n = seq.get();
        seq.set(n + 1);
        format!("ovis-id-{n}")
    });

    // Create workspace, split its root pane, rename tab, then close workspace
    let created = store
        .create_workspace(
            Some("backend".to_string()),
            NewShell {
                cwd: Some("/work/backend".to_string()),
                ..NewShell::default()
            },
        )
        .unwrap();
    assert_eq!(created.workspace.label, "backend");

    let split_pane = store
        .split(
            &created.root_pane.pane_id,
            SplitDirection::Right,
            None,
            None,
        )
        .unwrap();
    assert_ne!(split_pane.pane_id, created.root_pane.pane_id);

    store
        .rename(&RenameTarget::Tab {
            tab: created.tab.tab_id.clone(),
            name: "server".to_string(),
        })
        .unwrap();

    // Closing OTHER_WORKSPACE_ID as a workspace is unsupported
    let other_err = store
        .close(&CloseTarget::Workspace {
            workspace: OTHER_WORKSPACE_ID.to_string(),
            group: false,
        })
        .unwrap_err();
    assert!(matches!(other_err, LayoutError::Unsupported { .. }));

    store
        .close(&CloseTarget::Workspace {
            workspace: created.workspace.workspace_id.clone(),
            group: false,
        })
        .unwrap();
    assert!(hc.terminals.borrow().is_empty());
}
