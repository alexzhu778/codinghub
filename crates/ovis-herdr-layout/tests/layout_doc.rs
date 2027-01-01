//! Boundary and structural unit tests for `layout_doc` (>= 8 tests).

use serde_json::json;

use ovis_herdr_layout::LayoutError;
use ovis_herdr_layout::layout_doc::{
    Grouping, GroupingTab, LAYOUT_AREA, LayoutNode, OVIS_LAYOUT_SCHEMA, OvisLayout, PaneDirection,
    SplitDirection, TabLayout, WorkspaceLayout, clamp_ratio, foreign_layout, leaves,
    load_ovis_layout_file, neighbour, parse_ovis_layout, parse_ovis_layout_checked, place,
    reconcile, resize_leaf, save_ovis_layout_file, set_ratio, side_by_side, split_leaf,
    swap_leaves,
};

#[test]
fn layout_doc_parse_corrupted_and_foreign_schemas() {
    assert!(parse_ovis_layout(&json!(null)).is_none());
    assert!(parse_ovis_layout(&json!({ "schema": 2, "workspaces": [] })).is_none());
    assert!(foreign_layout(Some(
        &json!({ "schema": 2, "workspaces": [] })
    )));
    assert!(!foreign_layout(None));
    assert!(!foreign_layout(Some(&json!(null))));

    let err = parse_ovis_layout_checked(&json!({ "schema": 99, "workspaces": [] })).unwrap_err();
    assert!(matches!(err, LayoutError::InvalidLayout { .. }));
    assert_eq!(err.code(), "invalid_layout");

    // Partial corrupted split collapses to the valid branch; ratios clamped
    let raw = json!({
        "schema": 1,
        "workspaces": [
            { "id": 123, "tabs": [] },
            {
                "id": "ws1",
                "collapsed": true,
                "tabs": [
                    { "id": 456, "root": { "leaf": "bad" } },
                    {
                        "id": "tab1",
                        "zoomed": "t1",
                        "passthrough": ["t1", "", 42],
                        "root": {
                            "split": "right",
                            "ratio": 0.99,
                            "first": { "leaf": "t1" },
                            "second": { "split": "down", "ratio": 0.01, "first": { "leaf": "t2" }, "second": { "leaf": "" } }
                        }
                    }
                ]
            }
        ]
    });
    let parsed = parse_ovis_layout(&raw).unwrap();
    assert_eq!(parsed.workspaces.len(), 1);
    assert_eq!(parsed.workspaces[0].collapsed, Some(true));
    let tab = &parsed.workspaces[0].tabs[0];
    assert_eq!(tab.passthrough, Some(vec!["t1".to_string()]));
    assert_eq!(leaves(&tab.root), vec!["t1", "t2"]);
    let placed = place(&tab.root, LAYOUT_AREA);
    assert_eq!(placed.splits[0].ratio, 0.9);
}

#[test]
fn layout_doc_side_by_side_empty_returns_invalid_params() {
    let err = side_by_side(&[]).unwrap_err();
    assert!(matches!(err, LayoutError::InvalidParams { .. }));
    assert_eq!(err.code(), "invalid_params");

    let tree = side_by_side(&["t1".into(), "t2".into(), "t3".into()]).unwrap();
    let placed = place(&tree, LAYOUT_AREA);
    assert_eq!(
        placed
            .panes
            .iter()
            .map(|p| (p.pane_id.as_str(), p.rect.x, p.rect.width))
            .collect::<Vec<_>>(),
        vec![("t1", 0, 333), ("t2", 333, 334), ("t3", 667, 333)]
    );
}

#[test]
fn layout_doc_split_leaf_prunes_existing_and_rejects_missing_target() {
    let root = LayoutNode::split(
        SplitDirection::Right,
        0.5,
        LayoutNode::leaf("t1"),
        LayoutNode::leaf("t2"),
    );
    // Moving t2 below t1 prunes old t2 first and creates down split
    let moved = split_leaf(&root, "t1", "t2", SplitDirection::Down).unwrap();
    assert_eq!(leaves(&moved), vec!["t1", "t2"]);
    let placed = place(&moved, LAYOUT_AREA);
    assert_eq!(placed.splits.len(), 1);
    assert_eq!(placed.splits[0].direction, SplitDirection::Down);

    // Missing target returns None
    assert!(split_leaf(&root, "missing", "t3", SplitDirection::Right).is_none());
}

#[test]
fn layout_doc_swap_leaves_and_neighbour_navigation() {
    // Left half: t1 (top), t2 (bottom); Right half: t3 (full height)
    let root = LayoutNode::split(
        SplitDirection::Right,
        0.5,
        LayoutNode::split(
            SplitDirection::Down,
            0.5,
            LayoutNode::leaf("t1"),
            LayoutNode::leaf("t2"),
        ),
        LayoutNode::leaf("t3"),
    );
    assert_eq!(
        neighbour(&root, "t1", PaneDirection::Down).as_deref(),
        Some("t2")
    );
    assert_eq!(
        neighbour(&root, "t1", PaneDirection::Right).as_deref(),
        Some("t3")
    );
    assert_eq!(neighbour(&root, "t1", PaneDirection::Left), None);
    assert_eq!(
        neighbour(&root, "t3", PaneDirection::Left).as_deref(),
        Some("t1")
    );
    assert_eq!(neighbour(&root, "missing", PaneDirection::Right), None);

    let swapped = swap_leaves(&root, "t1", "t3");
    assert_eq!(leaves(&swapped), vec!["t3", "t2", "t1"]);
}

#[test]
fn layout_doc_set_ratio_path_bounds_and_clamping() {
    let root = LayoutNode::split(
        SplitDirection::Right,
        0.5,
        LayoutNode::split(
            SplitDirection::Down,
            0.5,
            LayoutNode::leaf("t1"),
            LayoutNode::leaf("t2"),
        ),
        LayoutNode::leaf("t3"),
    );
    // Clamp below 0.1 and above 0.9
    let r1 = set_ratio(&root, &[], 0.01).unwrap();
    assert_eq!(place(&r1, LAYOUT_AREA).splits[0].ratio, 0.1);
    let r2 = set_ratio(&root, &[false], 0.99).unwrap();
    assert_eq!(place(&r2, LAYOUT_AREA).splits[1].ratio, 0.9);
    // Path landing on a leaf returns None
    assert!(set_ratio(&root, &[true], 0.4).is_none());
    assert!(set_ratio(&LayoutNode::leaf("t1"), &[], 0.5).is_none());
}

#[test]
fn layout_doc_resize_leaf_moves_inner_or_opposite_border_and_caps_delta() {
    let root = LayoutNode::split(
        SplitDirection::Right,
        0.5,
        LayoutNode::leaf("t1"),
        LayoutNode::leaf("t2"),
    );
    // Expanding t1 right increases root ratio, capped at +0.5 then clamped to 0.9
    let grown = resize_leaf(&root, "t1", PaneDirection::Right, 0.8).unwrap();
    assert_eq!(place(&grown, LAYOUT_AREA).splits[0].ratio, 0.9);
    // Expanding t1 right again when already at 0.9 returns None (unchanged)
    assert!(resize_leaf(&grown, "t1", PaneDirection::Right, 0.1).is_none());
    // Resizing t1 left falls back to opposite border (right split) and decreases ratio
    let shrunk = resize_leaf(&root, "t1", PaneDirection::Left, 0.1).unwrap();
    assert!((place(&shrunk, LAYOUT_AREA).splits[0].ratio - 0.4).abs() < 1e-9);
    // No horizontal split along Up/Down axis returns None
    assert!(resize_leaf(&root, "t1", PaneDirection::Down, 0.1).is_none());
    assert!(resize_leaf(&root, "missing", PaneDirection::Right, 0.1).is_none());
}

#[test]
fn layout_doc_reconcile_recovers_corrupted_duplicates_orphans_zoom_and_passthrough() {
    let doc = OvisLayout {
        schema: OVIS_LAYOUT_SCHEMA,
        workspaces: vec![
            WorkspaceLayout {
                id: "ws2".to_string(),
                collapsed: Some(true),
                tabs: vec![TabLayout {
                    id: "tab2".to_string(),
                    root: LayoutNode::split(
                        SplitDirection::Right,
                        0.5,
                        LayoutNode::leaf("t1"),
                        LayoutNode::leaf("t1"), // duplicate leaf
                    ),
                    zoomed: Some("dead".to_string()),
                    passthrough: Some(vec!["t3".to_string()]), // moved to ws1/tab1!
                }],
            },
            WorkspaceLayout {
                id: "dead-ws".to_string(),
                collapsed: None,
                tabs: vec![],
            },
        ],
    };

    let shown = vec![
        Grouping {
            id: "ws1".to_string(),
            tabs: vec![GroupingTab {
                id: "tab1".to_string(),
                panes: vec!["t3".to_string()],
            }],
        },
        Grouping {
            id: "ws2".to_string(),
            tabs: vec![
                GroupingTab {
                    id: "tab2".to_string(),
                    panes: vec!["t1".to_string(), "t2".to_string()],
                },
                GroupingTab {
                    id: "empty-tab".to_string(),
                    panes: vec![],
                },
            ],
        },
    ];

    let rec = reconcile(Some(&doc), &shown);
    // ws2 stays first (kept order), dead-ws pruned, ws1 appended
    assert_eq!(
        rec.workspaces
            .iter()
            .map(|w| w.id.as_str())
            .collect::<Vec<_>>(),
        vec!["ws2", "ws1"]
    );
    assert_eq!(rec.workspaces[0].collapsed, Some(true));
    assert_eq!(rec.workspaces[0].tabs.len(), 1);
    let tab2 = &rec.workspaces[0].tabs[0];
    assert_eq!(tab2.zoomed, None);
    assert_eq!(leaves(&tab2.root), vec!["t1", "t2"]);
    // Passthrough setting for t3 migrated to ws1/tab1 where t3 now lives
    assert_eq!(
        rec.workspaces[1].tabs[0].passthrough,
        Some(vec!["t3".to_string()])
    );
}

#[test]
fn layout_doc_file_io_roundtrip_and_error_handling_in_temp_dir() {
    let dir = std::env::temp_dir().join(format!("ovis-herdr-layout-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ovis-layout.json");
    let bad_path = dir.join("missing.json");

    let layout = OvisLayout {
        schema: OVIS_LAYOUT_SCHEMA,
        workspaces: vec![WorkspaceLayout {
            id: "ws1".to_string(),
            collapsed: None,
            tabs: vec![TabLayout {
                id: "t1".to_string(),
                root: LayoutNode::leaf("p1"),
                zoomed: None,
                passthrough: None,
            }],
        }],
    };
    save_ovis_layout_file(&path, &layout).unwrap();
    let loaded = load_ovis_layout_file(&path).unwrap();
    assert_eq!(loaded, layout);

    // Missing file returns LayoutError::Io
    let io_err = load_ovis_layout_file(&bad_path).unwrap_err();
    assert!(matches!(io_err, LayoutError::Io(_)));

    // Invalid schema save rejected
    let invalid = OvisLayout {
        schema: 99,
        workspaces: vec![],
    };
    let schema_err = save_ovis_layout_file(&path, &invalid).unwrap_err();
    assert!(matches!(schema_err, LayoutError::InvalidLayout { .. }));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn layout_doc_clamp_ratio_edge_cases() {
    assert_eq!(clamp_ratio(-5.0), 0.1);
    assert_eq!(clamp_ratio(0.5), 0.5);
    assert_eq!(clamp_ratio(2.5), 0.9);
    assert!(clamp_ratio(f64::NAN).is_nan());
}
