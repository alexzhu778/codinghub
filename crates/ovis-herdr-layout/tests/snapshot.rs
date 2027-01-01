//! 1:1 port of `ovis/server/herdr-core/snapshot.test.ts` (46 tests) plus 9-engine trimming checks.

use std::collections::HashSet;

use indexmap::IndexMap;
use serde_json::{Value, json};

use ovis_herdr_layout::agent::SUPPORTED_ENGINES;
use ovis_herdr_layout::snapshot::{
    OTHER_WORKSPACE_ID, SnapshotOptions, agent_of, build_snapshot, key_bytes, opencode_records,
    terminal_platform,
};
use ovis_herdr_layout::types::{
    AcpHold, AgentSessionInfo, CoreHost, HcAcp, HcForeground, HcStatus, HcTerminal, PaneLayoutRect,
    ProgramPlatform, TerminalGrid,
};

fn terminal(address: &str) -> HcTerminal {
    HcTerminal::live(address, "/home/u")
}

fn labels(pairs: &[(&str, &str)]) -> Option<IndexMap<String, String>> {
    let mut map = IndexMap::new();
    for &(k, v) in pairs {
        map.insert(k.to_string(), v.to_string());
    }
    Some(map)
}

fn block(address: &str) -> Value {
    json!({ "type": "block", "id": format!("p-{address}"), "content": { "terminal": address } })
}

fn status(app: &str, state: &str) -> Option<HcStatus> {
    Some(HcStatus {
        state: state.to_string(),
        app: Some(app.to_string()),
        ..HcStatus::default()
    })
}

#[test]
// 1. "carries a person's hold on an ACP child, and none on a child that is not held"
fn carries_acp_hold_and_none_when_not_held() {
    let mut t1 = terminal("t1");
    t1.acp = Some(HcAcp {
        agent: Some("opencode".to_string()),
        status: "idle".to_string(),
        plan: None,
        hold: Some(AcpHold {
            child_id: "aaaaaaaaaaaa".to_string(),
            generation: 3,
        }),
    });
    let mut t2 = terminal("t2");
    t2.acp = Some(HcAcp {
        agent: Some("opencode".to_string()),
        status: "idle".to_string(),
        plan: None,
        hold: None,
    });
    let snap = build_snapshot(&[t1, t2], None, "0.1.14", SnapshotOptions::default());
    let p1 = snap.panes.iter().find(|p| p.pane_id == "t1").unwrap();
    assert_eq!(p1.acp_child, Some(true));
    assert_eq!(
        p1.acp_hold,
        Some(AcpHold {
            child_id: "aaaaaaaaaaaa".to_string(),
            generation: 3
        })
    );
    let p2 = snap.panes.iter().find(|p| p.pane_id == "t2").unwrap();
    assert_eq!(p2.acp_hold, None);
}

#[test]
// 2. "reads the app's spaces as workspaces, its tabs as tabs and each terminal block as a pane, in the app's order"
fn reads_app_spaces_tabs_and_blocks_in_order() {
    let layout = json!({
        "spaces": [
            {
                "id": "s1",
                "name": "api",
                "tabs": [
                    { "id": "s1t1", "name": "", "root": { "type": "row", "id": "r", "children": [block("t3"), { "type": "column", "id": "c", "children": [block("t1"), block("t2")] }] } },
                    { "id": "s1t2", "name": "logs", "root": { "type": "row", "id": "r2", "children": [block("t4")] } }
                ]
            },
            {
                "id": "s2",
                "name": "",
                "folder": "/work/web",
                "tabs": [{ "id": "s2t1", "name": "", "root": block("t5") }]
            }
        ]
    });
    let snap = build_snapshot(
        &[
            terminal("t1"),
            terminal("t2"),
            terminal("t3"),
            terminal("t4"),
            terminal("t5"),
        ],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    let ws: Vec<_> = snap
        .workspaces
        .iter()
        .map(|w| {
            (
                w.workspace_id.as_str(),
                w.label.as_str(),
                w.tab_count,
                w.pane_count,
                w.active_tab_id.as_str(),
            )
        })
        .collect();
    assert_eq!(
        ws,
        vec![("s1", "api", 2, 4, "s1t1"), ("s2", "web", 1, 1, "s2t1")]
    );
    let tabs: Vec<_> = snap
        .tabs
        .iter()
        .map(|t| (t.tab_id.as_str(), t.label.as_str(), t.number))
        .collect();
    assert_eq!(
        tabs,
        vec![("s1t1", "1", 1), ("s1t2", "logs", 2), ("s2t1", "1", 1)]
    );
    let panes: Vec<_> = snap
        .panes
        .iter()
        .map(|p| {
            (
                p.pane_id.as_str(),
                p.terminal_id.as_str(),
                p.tab_id.as_str(),
            )
        })
        .collect();
    assert_eq!(
        panes,
        vec![
            ("t3", "t3", "s1t1"),
            ("t1", "t1", "s1t1"),
            ("t2", "t2", "s1t1"),
            ("t4", "t4", "s1t2"),
            ("t5", "t5", "s2t1"),
        ]
    );
}

#[test]
// 3. "shows an agent at rest as done while a turn ended past herdr.seen, and idle once looked at"
fn shows_agent_at_rest_done_past_herdr_seen_and_idle_once_looked_at() {
    let resting = |address: &str, state: &str, turn: u64, lbls: Option<&[(&str, &str)]>| {
        let mut t = terminal(address);
        t.status = status("claude-code", state);
        t.turn = Some(turn);
        t.labels = lbls.and_then(labels);
        t
    };
    let mut t8 = terminal("t8");
    t8.turn = Some(0);
    t8.labels = labels(&[("herdr.seen", "0")]);
    let layout = json!({ "spaces": [] });
    let snap = build_snapshot(
        &[
            resting("t1", "idle", 3, Some(&[("herdr.seen", "2")])),
            resting("t2", "idle", 3, Some(&[("herdr.seen", "3")])),
            resting("t3", "done", 3, Some(&[("herdr.seen", "3")])),
            resting("t4", "working", 3, Some(&[("herdr.seen", "1")])),
            resting("t5", "blocked", 3, Some(&[("herdr.seen", "3")])),
            resting("t6", "idle", 3, None),
            resting("t7", "done", 3, Some(&[("herdr.seen", "x")])),
            t8,
        ],
        Some(&layout),
        "0.1.17",
        SnapshotOptions::default(),
    );
    let statuses: Vec<_> = snap
        .panes
        .iter()
        .map(|p| (p.pane_id.as_str(), p.agent_status.as_str()))
        .collect();
    assert_eq!(
        statuses,
        vec![
            ("t1", "done"),
            ("t2", "idle"),
            ("t3", "idle"),
            ("t4", "working"),
            ("t5", "blocked"),
            ("t6", "idle"),
            ("t7", "done"),
            ("t8", "unknown"),
        ]
    );

    let first_turn = |_: &HcTerminal| 2u64;
    let since = build_snapshot(
        &[
            resting("t6", "idle", 3, None),
            resting("t9", "idle", 2, None),
        ],
        Some(&layout),
        "0.1.17",
        SnapshotOptions {
            first_turn: Some(&first_turn),
            ..SnapshotOptions::default()
        },
    );
    let since_statuses: Vec<_> = since
        .panes
        .iter()
        .map(|p| (p.pane_id.as_str(), p.agent_status.as_str()))
        .collect();
    assert_eq!(since_statuses, vec![("t6", "done"), ("t9", "idle")]);
}

#[test]
// 4. "names an unnamed space as the app labels its terminals, and numbers an unnamed tab by its place, not the app's"
fn names_unnamed_space_from_where_and_numbers_unnamed_tab_by_place() {
    let layout = json!({ "spaces": [{ "id": "s1", "name": "", "tabs": [{ "id": "s1t1", "name": "", "root": block("t1") }] }] });
    let mut t1 = terminal("t1");
    t1.labels = labels(&[("where", "tmp / 3")]);
    let snap = build_snapshot(&[t1], Some(&layout), "0.1.14", SnapshotOptions::default());
    assert_eq!(snap.workspaces[0].label, "tmp");
    assert_eq!(snap.tabs[0].label, "1");
}

#[test]
// 5. "takes a tab the app named after its agent's program for an unnamed one, as the app does, and keeps a name someone gave"
fn takes_app_tab_named_after_agent_as_unnamed() {
    let agent = |address: &str, app: &str| {
        let mut t = terminal(address);
        t.status = status(app, "idle");
        t.labels = labels(&[("where", "api / Claude Code")]);
        t
    };
    let layout = json!({
        "spaces": [{
            "id": "s1",
            "name": "api",
            "tabs": [
                { "id": "s1t1", "name": "Claude Code", "root": block("t1") },
                { "id": "s1t2", "name": "", "root": block("t2") },
                { "id": "s1t3", "name": "copilot", "root": block("t3") },
                { "id": "s1t4", "name": "Oh-My-Pi", "root": block("t4") },
                { "id": "s1t5", "name": "Codex", "root": block("t5") },
                { "id": "s1t6", "name": "fix login", "root": block("t6") },
                { "id": "s1t7", "name": "Claude Code", "root": block("t7") },
            ]
        }]
    });
    let snap = build_snapshot(
        &[
            agent("t1", "claude-code"),
            agent("t2", "claude-code"),
            agent("t3", "copilot"),
            agent("t4", "omp"),
            agent("t5", "claude-code"),
            agent("t6", "claude-code"),
            terminal("t7"),
        ],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    let tab_labels: Vec<_> = snap.tabs.iter().map(|t| t.label.as_str()).collect();
    assert_eq!(
        tab_labels,
        vec!["1", "2", "3", "4", "Codex", "fix login", "Claude Code"]
    );
}

#[test]
// 6. "keeps an app tab named after its agent unnamed when a terminal the app has not placed joins it"
fn keeps_app_tab_named_after_agent_unnamed_when_unplaced_joins() {
    let layout = json!({ "spaces": [{ "id": "s1", "name": "api", "tabs": [{ "id": "s1t1", "name": "Claude Code", "root": block("t1") }] }] });
    let mut t1 = terminal("t1");
    t1.status = status("claude-code", "idle");
    let mut t2 = terminal("t2");
    t2.status = status("claude-code", "idle");
    t2.labels = labels(&[
        ("herdr.space", "s1"),
        ("herdr.tab", "s1t1"),
        ("where", "api / Claude Code"),
    ]);
    let snap = build_snapshot(
        &[t1, t2],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    let tabs: Vec<_> = snap
        .tabs
        .iter()
        .map(|t| (t.tab_id.as_str(), t.label.as_str(), t.pane_count))
        .collect();
    assert_eq!(tabs, vec![("s1t1", "1", 2)]);
}

#[test]
// 7. "keeps a tab named after its agent unnamed when only terminals the app has not placed fill it, in an app tab with none left or a tab of their own"
fn keeps_tab_named_after_agent_unnamed_for_unplaced_only() {
    let layout = json!({
        "spaces": [{
            "id": "s1",
            "name": "api",
            "tabs": [
                { "id": "s1t1", "name": "Claude Code", "root": block("t1") },
                { "id": "s1t2", "name": "fix login", "root": block("t2") },
            ]
        }]
    });
    let claude = |address: &str, lbls: &[(&str, &str)]| {
        let mut t = terminal(address);
        t.status = status("claude-code", "idle");
        t.labels = labels(lbls);
        t
    };
    let snap = build_snapshot(
        &[
            claude("t3", &[("herdr.space", "s1"), ("herdr.tab", "s1t1")]),
            claude("t4", &[("herdr.space", "s1"), ("herdr.tab", "s1t2")]),
            claude(
                "t5",
                &[
                    ("herdr.space", "s1"),
                    ("herdr.tab", "ovis-tb"),
                    ("where", "api / Claude Code"),
                ],
            ),
        ],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    let tabs: Vec<_> = snap
        .tabs
        .iter()
        .map(|t| (t.tab_id.as_str(), t.label.as_str()))
        .collect();
    assert_eq!(
        tabs,
        vec![("s1t1", "1"), ("s1t2", "fix login"), ("ovis-tb", "3")]
    );
}

#[test]
// 8. "keeps an agent's name given through Ovis as a tab's name, with or without the app"
fn keeps_agent_name_given_through_ovis_as_tab_name() {
    let claude = |address: &str, tab: &str, name: &str| {
        let mut t = terminal(address);
        t.status = status("claude-code", "idle");
        t.labels = labels(&[
            ("herdr.space", "s1"),
            ("herdr.tab", tab),
            ("ovis.tab", name),
        ]);
        t
    };
    let given = vec![
        claude("t1", "ovis-ta", "Claude Code"),
        claude("t2", "ovis-tb", "claude"),
    ];
    let snap1 = build_snapshot(&given, None, "0.1.17", SnapshotOptions::default());
    let labels1: Vec<_> = snap1.tabs.iter().map(|t| t.label.as_str()).collect();
    assert_eq!(labels1, vec!["Claude Code", "claude"]);

    let layout = json!({ "spaces": [{ "id": "s1", "name": "api", "tabs": [{ "id": "s1t1", "name": "", "root": block("t3") }] }] });
    let mut with_t3 = vec![terminal("t3")];
    with_t3.extend(given);
    let snap2 = build_snapshot(
        &with_t3,
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    let labels2: Vec<_> = snap2.tabs.iter().map(|t| t.label.as_str()).collect();
    assert_eq!(labels2, vec!["1", "Claude Code", "claude"]);
}

#[test]
// 9. "reads a tab of several agents as named after its program by its first agent's only, as the app does"
fn reads_multi_agent_tab_by_first_agent_only() {
    let agent = |address: &str, app: &str| {
        let mut t = terminal(address);
        t.status = status(app, "idle");
        t
    };
    let both = |first: &str, second: &str| json!({ "type": "row", "id": format!("r-{first}"), "children": [block(first), block(second)] });
    let layout = json!({
        "spaces": [{
            "id": "s1",
            "name": "api",
            "tabs": [
                { "id": "s1t1", "name": "Claude Code", "root": both("t1", "t2") },
                { "id": "s1t2", "name": "Codex", "root": both("t3", "t4") },
                { "id": "s1t3", "name": "Claude Code", "root": both("t5", "t6") },
            ]
        }]
    });
    let snap = build_snapshot(
        &[
            agent("t1", "codex"),
            agent("t2", "claude-code"),
            agent("t3", "codex"),
            agent("t4", "claude-code"),
            terminal("t5"),
            agent("t6", "claude-code"),
        ],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    let tab_labels: Vec<_> = snap.tabs.iter().map(|t| t.label.as_str()).collect();
    assert_eq!(tab_labels, vec!["Claude Code", "2", "3"]);
}

#[test]
// 10. "knows a tab's agent by its process as well as by its report"
fn knows_tab_agent_by_process_as_well_as_report() {
    let layout = json!({ "spaces": [{ "id": "s1", "name": "api", "tabs": [{ "id": "s1t1", "name": "Codex", "root": block("t1") }] }] });
    let mut t1 = terminal("t1");
    t1.foreground = Some(HcForeground {
        pid: 7,
        name: "codex".to_string(),
        argv: Some(vec!["codex".to_string()]),
        cwd: None,
    });
    let snap = build_snapshot(&[t1], Some(&layout), "0.1.14", SnapshotOptions::default());
    assert_eq!(snap.panes[0].agent.as_deref(), Some("codex"));
    assert_eq!(snap.tabs[0].label, "1");
}

fn named_space(cwd: &str, folder: Option<&str>) -> String {
    let mut t1 = terminal("t1");
    t1.cwd = cwd.to_string();
    let mut space = json!({ "id": "s1", "name": "", "tabs": [{ "id": "s1t1", "name": "", "root": block("t1") }] });
    if let Some(f) = folder {
        space["folder"] = json!(f);
    }
    let layout = json!({ "spaces": [space] });
    build_snapshot(&[t1], Some(&layout), "0.1.17", SnapshotOptions::default()).workspaces[0]
        .label
        .clone()
}

#[test]
// 11. "names a space with nothing else to go by after the last folder of a Windows path"
fn names_space_after_last_folder_of_windows_path() {
    assert_eq!(named_space("C:\\repos\\ovis-app", None), "ovis-app");
    assert_eq!(named_space("C:\\repos\\ovis-app\\", None), "ovis-app");
    assert_eq!(named_space("C:/repos\\ovis-app", None), "ovis-app");
    assert_eq!(named_space("c:\\work\\web", None), "web");
    assert_eq!(named_space("\\\\server\\share\\site", None), "site");
    assert_eq!(named_space("/home/u", Some("D:\\work\\web\\")), "web");

    let mut t2 = terminal("t2");
    t2.cwd = "C:\\Users\\u\\api".to_string();
    t2.labels = labels(&[("herdr.space", "ovis-s1")]);
    let unplaced = build_snapshot(&[t2], None, "0.1.17", SnapshotOptions::default());
    assert_eq!(
        unplaced
            .workspaces
            .iter()
            .map(|w| (w.workspace_id.as_str(), w.label.as_str()))
            .collect::<Vec<_>>(),
        vec![("ovis-s1", "api")]
    );

    let adopted = |folder: Option<&str>| {
        let mut t5 = terminal("t5");
        t5.cwd = "C:\\Users\\u\\api".to_string();
        t5.labels = labels(&[("herdr.space", "s1")]);
        let mut space = json!({ "id": "s1", "name": "", "tabs": [{ "id": "s1t1", "name": "", "root": block("t1") }] });
        if let Some(f) = folder {
            space["folder"] = json!(f);
        }
        build_snapshot(
            &[t5],
            Some(&json!({ "spaces": [space] })),
            "0.1.17",
            SnapshotOptions::default(),
        )
        .workspaces[0]
            .label
            .clone()
    };
    assert_eq!(adopted(Some("D:\\work\\web")), "web");
    assert_eq!(adopted(None), "api");
}

#[test]
// 12. "keeps a POSIX folder's name whole, backslash and all, and a forward-slash Windows path's as before"
fn keeps_posix_folder_name_whole_and_forward_slash_windows() {
    assert_eq!(named_space("/home/u/back\\slash", None), "back\\slash");
    assert_eq!(named_space("/home/u/back\\slash/", None), "back\\slash");
    assert_eq!(named_space("/mnt/c:\\work", None), "c:\\work");
    assert_eq!(named_space("/mnt/c:/", None), "c:");
    assert_eq!(named_space("/home//u/", None), "u");
    assert_eq!(named_space("/", None), "/");
    assert_eq!(named_space("d:/work/web", None), "web");
    assert_eq!(named_space("\\foo\\bar", None), "\\foo\\bar");
    assert_eq!(named_space("C:foo\\bar", None), "C:foo\\bar");
}

#[test]
// 13. "leaves a drive root as written, so it still reads as a place"
fn leaves_drive_root_as_written() {
    assert_eq!(named_space("C:\\", None), "C:\\");
    assert_eq!(named_space("C:/", None), "C:/");
    assert_eq!(named_space("\\\\?\\C:\\", None), "\\\\?\\C:\\");
    assert_eq!(named_space("\\\\?\\C:\\repos\\ovis-app", None), "ovis-app");
}

#[test]
// 14. "leaves out finished terminals and tabs left with none, and gives a terminal no tab holds a tab of its own"
fn leaves_out_finished_terminals_and_empty_tabs() {
    let layout = json!({
        "spaces": [
            { "id": "s1", "name": "a", "tabs": [{ "id": "s1t1", "name": "", "root": { "type": "row", "id": "r", "children": [block("t1"), block("t2")] } }] },
            { "id": "s2", "name": "b", "tabs": [{ "id": "s2t1", "name": "", "root": block("t9") }] },
        ]
    });
    let mut t2 = terminal("t2");
    t2.state = "finished".to_string();
    let mut t7 = terminal("t7");
    t7.name = Some("worker".to_string());
    let snap = build_snapshot(
        &[terminal("t1"), t2, t7, terminal("t8")],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.workspaces
            .iter()
            .map(|w| w.workspace_id.as_str())
            .collect::<Vec<_>>(),
        vec!["s1", OTHER_WORKSPACE_ID]
    );
    assert_eq!(
        snap.panes
            .iter()
            .map(|p| (p.pane_id.as_str(), p.workspace_id.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("t1", "s1"),
            ("t7", OTHER_WORKSPACE_ID),
            ("t8", OTHER_WORKSPACE_ID)
        ]
    );
    assert_eq!(
        snap.tabs
            .iter()
            .filter(|t| t.workspace_id == OTHER_WORKSPACE_ID)
            .map(|t| t.label.as_str())
            .collect::<Vec<_>>(),
        vec!["worker", "t8"]
    );
}

#[test]
// 15. "reads a document it cannot make sense of as no layout at all"
fn reads_nonsense_document_as_no_layout() {
    let bad_layouts = [
        None,
        Some(json!("spaces")),
        Some(json!({ "spaces": "x" })),
        Some(
            json!({ "spaces": [{ "id": 1 }, { "id": "s", "tabs": [{ "id": "t", "root": { "children": 5 } }] }] }),
        ),
    ];
    for layout in &bad_layouts {
        let snap = build_snapshot(
            &[terminal("t1")],
            layout.as_ref(),
            "0.1.14",
            SnapshotOptions::default(),
        );
        assert_eq!(
            snap.panes
                .iter()
                .map(|p| (p.pane_id.as_str(), p.workspace_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("t1", OTHER_WORKSPACE_ID)]
        );
    }
}

#[test]
// 16. "takes each pane's agent and status from what its program reported, and rolls the most pressing up"
fn takes_pane_agent_and_status_from_report_and_rolls_up() {
    let layout = json!({ "spaces": [{ "id": "s1", "name": "a", "tabs": [{ "id": "s1t1", "name": "", "root": { "type": "row", "id": "r", "children": [block("t1"), block("t2"), block("t3"), block("t4"), block("t5"), block("t6")] } }] }] });
    let with_status = |addr: &str, app: &str, state: &str| {
        let mut t = terminal(addr);
        t.status = status(app, state);
        t
    };
    let snap = build_snapshot(
        &[
            with_status("t1", "claude", "working"),
            with_status("t2", "codex", "blocked"),
            with_status("t3", "omp", "error"),
            terminal("t4"),
            with_status("t5", "claude-code", "idle"),
            with_status("t6", "antigravity", "idle"),
        ],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.panes
            .iter()
            .map(|p| (p.agent.as_deref(), p.agent_status.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (Some("claude"), "working"),
            (Some("codex"), "blocked"),
            (Some("omp"), "unknown"),
            (None, "unknown"),
            (Some("claude"), "idle"),
            (Some("agy"), "idle"),
        ]
    );
    assert_eq!(snap.tabs[0].agent_status, "blocked");
    assert_eq!(snap.workspaces[0].agent_status, "blocked");
    assert_eq!(
        snap.agents
            .iter()
            .map(|a| (a.pane_id.as_str(), a.agent.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("t1", Some("claude")),
            ("t2", Some("codex")),
            ("t3", Some("omp")),
            ("t5", Some("claude")),
            ("t6", Some("agy")),
        ]
    );
}

#[test]
// 17. "names an agent that reports nothing from the process in front, and Grok Build as herdr's grok"
// Adapted for 9-engine trimming: supported engines (kimi/codex/grok) are detected; trimmed engines (letta/devin) return None.
fn names_agent_from_foreground_process_and_grok_build_with_9_engine_trim() {
    let mut t1 = terminal("t1");
    t1.argv = Some(vec!["bash".to_string()]);
    t1.foreground = Some(HcForeground {
        pid: 11,
        name: "node".to_string(),
        argv: Some(vec![
            "node".to_string(),
            "/home/u/npm/node_modules/.bin/kimi".to_string(),
            "--backend".to_string(),
            "local".to_string(),
        ]),
        cwd: None,
    });
    let mut t2 = terminal("t2");
    t2.argv = Some(vec!["bash".to_string()]);
    t2.foreground = Some(HcForeground {
        pid: 21,
        name: "zcode".to_string(),
        argv: Some(vec!["zcode".to_string()]),
        cwd: None,
    });
    let mut t3 = terminal("t3");
    t3.argv = Some(vec!["bash".to_string()]);
    t3.status = Some(HcStatus {
        state: "blocked".to_string(),
        app: Some("grok-build".to_string()),
        kind: Some("auth".to_string()),
        ..HcStatus::default()
    });
    t3.foreground = Some(HcForeground {
        pid: 31,
        name: "grok".to_string(),
        argv: Some(vec!["grok".to_string()]),
        cwd: None,
    });
    let mut t4 = terminal("t4");
    t4.argv = Some(vec!["bash".to_string()]);
    t4.foreground = Some(HcForeground {
        pid: 41,
        name: "bash".to_string(),
        argv: Some(vec!["bash".to_string()]),
        cwd: None,
    });
    // Unsupported engine (letta) is trimmed from foreground detection
    let mut t5 = terminal("t5");
    t5.foreground = Some(HcForeground {
        pid: 51,
        name: "node".to_string(),
        argv: Some(vec![
            "node".to_string(),
            "/home/u/npm/node_modules/.bin/letta".to_string(),
        ]),
        cwd: None,
    });

    let layout = json!({ "spaces": [] });
    let snap = build_snapshot(
        &[t1, t2, t3, t4, t5],
        Some(&layout),
        "0.1.17",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.panes
            .iter()
            .map(|p| (
                p.pane_id.as_str(),
                p.agent.as_deref(),
                p.agent_status.as_str()
            ))
            .collect::<Vec<_>>(),
        vec![
            ("t1", Some("kimi"), "unknown"),
            ("t2", Some("zcode"), "unknown"),
            ("t3", Some("grok"), "blocked"),
            ("t4", None, "unknown"),
            ("t5", None, "unknown"),
        ]
    );
    assert_eq!(
        snap.agents
            .iter()
            .map(|a| (a.pane_id.as_str(), a.agent.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("t1", Some("kimi")),
            ("t2", Some("zcode")),
            ("t3", Some("grok")),
        ]
    );
}

#[test]
// 18. "takes a terminal's platform as this PC's on its own core, and by its folder's shape on another machine"
fn takes_terminal_platform_from_host_or_cwd_shape() {
    assert_eq!(
        terminal_platform(Some("C:\\Users\\u"), CoreHost::Linux),
        Some(ProgramPlatform::Linux)
    );
    assert_eq!(
        terminal_platform(Some("C:\\Users\\u"), CoreHost::Macos),
        Some(ProgramPlatform::Macos)
    );
    assert_eq!(
        terminal_platform(Some("C:\\Users\\u"), CoreHost::Windows),
        Some(ProgramPlatform::Windows)
    );
    assert_eq!(
        terminal_platform(Some("C:\\Users\\u"), CoreHost::Unknown),
        None
    );

    let shapes = [
        ("C:\\Users\\u", Some(ProgramPlatform::Windows)),
        ("c:/work", Some(ProgramPlatform::Windows)),
        ("\\\\server\\share\\x", Some(ProgramPlatform::Windows)),
        ("\\\\?\\C:\\work", Some(ProgramPlatform::Windows)),
        ("//server/share", None),
        ("/mnt/c/Users/u", Some(ProgramPlatform::Posix)),
        ("/home/u", Some(ProgramPlatform::Posix)),
        ("", None),
        ("work", None),
        ("~", None),
    ];
    for (cwd, expected) in shapes {
        assert_eq!(
            terminal_platform(Some(cwd), CoreHost::Elsewhere),
            expected,
            "cwd={cwd}"
        );
    }
    assert_eq!(terminal_platform(None, CoreHost::Elsewhere), None);
}

#[test]
// 19. "names another machine's process in front by that machine's platform, and nothing a platform decides when its folder tells none"
fn names_remote_foreground_process_by_inferred_platform() {
    let front = |cwd: &str, argv: &[&str], fg_cwd: Option<&str>| {
        let mut t = terminal("t1");
        t.cwd = cwd.to_string();
        t.foreground = Some(HcForeground {
            pid: 11,
            name: argv[0].to_string(),
            argv: Some(argv.iter().map(|s| (*s).to_string()).collect()),
            cwd: fg_cwd.map(ToString::to_string),
        });
        t
    };
    // Windows shim (.cmd) recognized on Windows cwd, ignored on unknown/POSIX cwd
    assert_eq!(
        agent_of(
            &front("C:\\Users\\u", &["C:\\Users\\u\\codex.cmd"], None),
            CoreHost::Elsewhere
        )
        .as_deref(),
        Some("codex")
    );
    assert_eq!(
        agent_of(
            &front("", &["codex.cmd"], Some("C:\\Users\\u")),
            CoreHost::Elsewhere
        )
        .as_deref(),
        Some("codex")
    );
    assert_eq!(
        agent_of(&front("", &["codex.cmd"], None), CoreHost::Elsewhere),
        None
    );
    assert_eq!(
        agent_of(&front("/home/u", &["codex.cmd"], None), CoreHost::Elsewhere),
        None
    );
    assert_eq!(
        agent_of(&front("", &["claude"], None), CoreHost::Elsewhere).as_deref(),
        Some("claude")
    );
    assert_eq!(
        agent_of(
            &front("C:\\Users\\u", &["C:\\Windows\\System32\\cmd.exe"], None),
            CoreHost::Elsewhere
        ),
        None
    );
}

#[test]
// 20. "names a terminal started directly as an agent while the process it started is still in front, and none a shell started"
fn names_directly_started_agent_while_still_in_front() {
    let started = |argv: &[&str], cwd: &str, front: Option<&str>| {
        let mut t = terminal("t1");
        t.pid = Some(7);
        t.cwd = cwd.to_string();
        t.argv = Some(argv.iter().map(|s| (*s).to_string()).collect());
        t.foreground = Some(HcForeground {
            pid: 7,
            name: front.unwrap_or("").to_string(),
            argv: Some(front.map_or_else(Vec::new, |f| vec![f.to_string()])),
            cwd: None,
        });
        t
    };
    assert_eq!(
        agent_of(
            &started(&["C:\\Users\\u\\codex.cmd"], "C:\\Users\\u", None),
            CoreHost::Windows
        )
        .as_deref(),
        Some("codex")
    );
    assert_eq!(
        agent_of(
            &started(&["C:\\Users\\u\\codex.cmd"], "C:\\Users\\u", None),
            CoreHost::Elsewhere
        )
        .as_deref(),
        Some("codex")
    );
    assert_eq!(
        agent_of(
            &started(&["node", "/home/u/.bin/kimi"], "/home/u", None),
            CoreHost::Linux
        )
        .as_deref(),
        Some("kimi")
    );
    assert_eq!(
        agent_of(
            &started(&["claude"], "/home/u", Some("bash")),
            CoreHost::Linux
        ),
        None
    );
    assert_eq!(
        agent_of(
            &started(
                &["C:\\Users\\u\\codex.cmd"],
                "C:\\Users\\u",
                Some("cmd.exe")
            ),
            CoreHost::Windows
        ),
        None
    );
    assert_eq!(
        agent_of(
            &started(
                &["cmd.exe", "/c", "codex.cmd"],
                "C:\\Users\\u",
                Some("cmd.exe")
            ),
            CoreHost::Windows
        ),
        None
    );
    assert_eq!(
        agent_of(
            &started(&["bash", "-lc", "codex"], "/home/u", None),
            CoreHost::Linux
        ),
        None
    );

    let mut t_fg = terminal("t1");
    t_fg.pid = Some(7);
    t_fg.argv = Some(vec!["claude".to_string()]);
    t_fg.foreground = Some(HcForeground {
        pid: 9,
        name: "codex".to_string(),
        argv: Some(vec!["codex".to_string()]),
        cwd: None,
    });
    assert_eq!(agent_of(&t_fg, CoreHost::Linux).as_deref(), Some("codex"));

    t_fg.foreground = Some(HcForeground {
        pid: 9,
        name: "bash".to_string(),
        argv: Some(vec!["bash".to_string()]),
        cwd: None,
    });
    assert_eq!(agent_of(&t_fg, CoreHost::Linux), None);

    t_fg.foreground = None;
    assert_eq!(agent_of(&t_fg, CoreHost::Linux), None);
}

#[test]
// 21. "cuts the tab top down by the app's tree and weights, whatever size the terminals are, with a divider per split"
fn cuts_tab_top_down_by_app_tree_and_weights() {
    let mut weighted = block("t1");
    weighted["size"] = json!({ "weight": 3 });
    let layout = json!({
        "spaces": [{
            "id": "s1",
            "name": "a",
            "tabs": [{
                "id": "s1t1",
                "name": "",
                "root": {
                    "type": "row",
                    "id": "r",
                    "children": [weighted, { "type": "column", "id": "c", "children": [block("t2"), block("t3")] }]
                }
            }]
        }]
    });
    let mut t1 = terminal("t1");
    t1.cols = 80;
    t1.rows = 49;
    let mut t2 = terminal("t2");
    t2.cols = 60;
    t2.rows = 1;
    let mut t3 = terminal("t3");
    t3.cols = 60;
    t3.rows = 24;
    let snap = build_snapshot(
        &[t1, t2, t3],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    let tab = &snap.layouts[0];
    let rects: Vec<_> = tab
        .panes
        .iter()
        .map(|p| (p.pane_id.as_str(), p.rect))
        .collect();
    assert_eq!(
        rects,
        vec![
            (
                "t1",
                PaneLayoutRect {
                    x: 0,
                    y: 0,
                    width: 750,
                    height: 1000
                }
            ),
            (
                "t2",
                PaneLayoutRect {
                    x: 750,
                    y: 0,
                    width: 250,
                    height: 500
                }
            ),
            (
                "t3",
                PaneLayoutRect {
                    x: 750,
                    y: 500,
                    width: 250,
                    height: 500
                }
            ),
        ]
    );
    assert_eq!(
        tab.area,
        PaneLayoutRect {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000
        }
    );
    let splits: Vec<_> = tab
        .splits
        .iter()
        .map(|s| (s.id.as_str(), s.direction, s.ratio))
        .collect();
    assert_eq!(
        splits,
        vec![
            (
                "split_0_root",
                ovis_herdr_layout::layout_doc::SplitDirection::Right,
                0.75
            ),
            (
                "split_1_1",
                ovis_herdr_layout::layout_doc::SplitDirection::Down,
                0.5
            ),
        ]
    );
}

#[test]
// 22. "gives a pane the app sizes in pixels its pixels of the tab, and the weighted ones what is left"
fn gives_px_sized_pane_its_pixels_and_weighted_the_rest() {
    let heights = |children: Vec<Value>, kind: &str, count: usize| -> Vec<i64> {
        let terms: Vec<_> = (1..=count).map(|i| terminal(&format!("t{i}"))).collect();
        let layout = json!({
            "spaces": [{ "id": "s1", "name": "a", "tabs": [{ "id": "s1t1", "name": "", "root": { "type": kind, "id": "r", "children": children } }] }]
        });
        let snap = build_snapshot(&terms, Some(&layout), "0.1.17", SnapshotOptions::default());
        snap.layouts[0]
            .panes
            .iter()
            .map(|p| {
                if kind == "column" {
                    p.rect.height
                } else {
                    p.rect.width
                }
            })
            .collect()
    };
    let sized = |addr: &str, size: Value| {
        let mut b = block(addr);
        b["size"] = size;
        b
    };
    assert_eq!(
        heights(
            vec![block("t1"), sized("t2", json!({ "px": 200 }))],
            "column",
            2
        ),
        vec![800, 200]
    );
    assert_eq!(
        heights(
            vec![
                sized("t1", json!({ "weight": 0.5 })),
                sized("t2", json!({ "px": 200 }))
            ],
            "column",
            2
        ),
        vec![800, 200]
    );
    assert_eq!(
        heights(
            vec![
                sized("t1", json!({ "weight": 1 })),
                sized("t2", json!({ "px": 300 })),
                sized("t3", json!({ "weight": 3 }))
            ],
            "row",
            3
        ),
        vec![175, 300, 525]
    );
    assert_eq!(
        heights(
            vec![
                sized("t1", json!({ "px": 100 })),
                sized("t2", json!({ "px": 300 }))
            ],
            "column",
            2
        ),
        vec![250, 750]
    );
    let nested = json!({ "type": "row", "id": "n", "children": [{ "type": "column", "id": "c", "children": [block("t2"), sized("t3", json!({ "px": 200 }))] }, block("t4")] });
    assert_eq!(
        heights(vec![block("t1"), nested], "column", 4),
        vec![500, 300, 200, 500]
    );
    assert_eq!(
        heights(
            vec![
                block("t9"),
                json!({ "type": "column", "id": "c", "children": [block("t1"), sized("t2", json!({ "px": 200 }))] })
            ],
            "column",
            2
        ),
        vec![800, 200]
    );
    let squeezed = json!({ "type": "column", "id": "c", "children": [sized("t2", json!({ "px": 100 })), block("t3")] });
    assert_eq!(
        heights(
            vec![sized("t1", json!({ "px": 1200 })), squeezed],
            "column",
            3
        ),
        vec![900, 90, 10]
    );
    assert_eq!(
        heights(
            vec![sized("t1", json!({ "px": 1200 })), block("t2"), block("t3")],
            "row",
            3
        ),
        vec![900, 50, 50]
    );
}

#[test]
// 23. "shows every child of a stack and a hidden node in the app's tab, once, as Ovis can neither switch nor show them"
fn shows_every_child_of_stack_and_hidden_node_once() {
    let mut hidden = block("t3");
    hidden["hidden"] = json!(true);
    let layout = json!({
        "spaces": [{
            "id": "s1",
            "name": "a",
            "tabs": [{
                "id": "s1t1",
                "name": "",
                "root": {
                    "type": "row",
                    "id": "r",
                    "children": [
                        { "type": "stack", "id": "st", "active": "p-t2", "children": [block("t1"), block("t2")] },
                        hidden,
                        block("t4"),
                    ]
                }
            }]
        }]
    });
    for lbls in [
        None,
        Some(&[("herdr.space", "s1"), ("herdr.tab", "s1t1")][..]),
    ] {
        let terms: Vec<_> = ["t1", "t2", "t3", "t4"]
            .iter()
            .map(|a| {
                let mut t = terminal(a);
                t.labels = lbls.and_then(labels);
                t
            })
            .collect();
        let snap = build_snapshot(&terms, Some(&layout), "0.1.17", SnapshotOptions::default());
        let coords: Vec<Vec<_>> = snap
            .layouts
            .iter()
            .map(|tab| {
                tab.panes
                    .iter()
                    .map(|p| (p.pane_id.as_str(), p.rect.x, p.rect.width))
                    .collect()
            })
            .collect();
        assert_eq!(
            coords,
            vec![vec![
                ("t1", 0, 167),
                ("t2", 167, 166),
                ("t3", 333, 334),
                ("t4", 667, 333)
            ]]
        );
        assert_eq!(
            snap.tabs
                .iter()
                .map(|t| t.tab_id.as_str())
                .collect::<Vec<_>>(),
            vec!["s1t1"]
        );
    }
}

#[test]
// 24. "places a terminal the document names twice once, and skips a space or tab whose id was seen or is empty"
fn places_duplicate_terminal_once_and_skips_duplicate_or_empty_ids() {
    let layout = json!({
        "spaces": [
            { "id": "s1", "name": "a", "tabs": [
                { "id": "s1t1", "name": "", "root": { "type": "row", "id": "r", "children": [block("t1"), block("t1")] } },
                { "id": "s1t1", "name": "", "root": block("t2") }
            ] },
            { "id": "s1", "name": "b", "tabs": [{ "id": "x", "name": "", "root": block("t3") }] },
            { "id": OTHER_WORKSPACE_ID, "name": "c", "tabs": [{ "id": "y", "name": "", "root": block("t3") }] },
            { "id": "", "name": "d", "tabs": [{ "id": "z", "name": "", "root": block("t3") }] },
        ]
    });
    let snap = build_snapshot(
        &[terminal("t1"), terminal("t2"), terminal("t3")],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.panes
            .iter()
            .map(|p| (p.pane_id.as_str(), p.workspace_id.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("t1", "s1"),
            ("t2", OTHER_WORKSPACE_ID),
            ("t3", OTHER_WORKSPACE_ID)
        ]
    );
    let ws_ids: HashSet<_> = snap
        .workspaces
        .iter()
        .map(|w| w.workspace_id.as_str())
        .collect();
    assert_eq!(ws_ids.len(), snap.workspaces.len());
}

#[test]
// 25. "groups a labeled terminal by its space and tab, as the app will adopt it, and leaves an unlabeled one under Other terminals"
fn groups_labeled_unplaced_terminals_and_leaves_unlabeled_under_other() {
    let layout = json!({ "spaces": [{ "id": "s1", "name": "api", "tabs": [{ "id": "s1t1", "name": "", "root": block("t1") }] }] });
    let mut t2 = terminal("t2");
    t2.labels = labels(&[
        ("herdr.space", "s1"),
        ("herdr.tab", "ovis-tb"),
        ("ovis.tab", "logs"),
    ]);
    let mut t3 = terminal("t3");
    t3.cwd = "/work/web".to_string();
    t3.labels = labels(&[
        ("herdr.space", "ovis-s9"),
        ("herdr.tab", "ovis-tc"),
        ("ovis.workspace", "web stuff"),
    ]);
    let mut t4 = terminal("t4");
    t4.labels = labels(&[("herdr.space", "ovis-s9"), ("herdr.tab", "ovis-tc")]);
    let mut t5 = terminal("t5");
    t5.cwd = "/srv/db".to_string();
    t5.labels = labels(&[("herdr.space", "ovis-s7")]);

    let snap = build_snapshot(
        &[terminal("t1"), t2, t3, t4, t5, terminal("t6")],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.workspaces
            .iter()
            .map(|w| (w.workspace_id.as_str(), w.label.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("s1", "api"),
            ("ovis-s9", "web stuff"),
            ("ovis-s7", "db"),
            (OTHER_WORKSPACE_ID, "Other terminals")
        ]
    );
    assert_eq!(
        snap.tabs
            .iter()
            .map(|t| (t.tab_id.as_str(), t.workspace_id.as_str(), t.label.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("s1t1", "s1", "1"),
            ("ovis-tb", "s1", "logs"),
            ("ovis-tc", "ovis-s9", "1"),
            ("ovis-s7:t5", "ovis-s7", "1"),
            ("hc-other:t6", OTHER_WORKSPACE_ID, "t6"),
        ]
    );
    assert_eq!(
        snap.panes
            .iter()
            .filter(|p| p.tab_id == "ovis-tc")
            .map(|p| p.pane_id.as_str())
            .collect::<Vec<_>>(),
        vec!["t3", "t4"]
    );
}

#[test]
// 26. "numbers an unnamed tab by its place among the tabs shown, past an app tab whose terminals are gone"
fn numbers_unnamed_tab_by_shown_place_past_empty_app_tab() {
    let layout = json!({
        "spaces": [{
            "id": "s1", "name": "api", "tabs": [
                { "id": "s1t1", "name": "", "root": block("t1") },
                { "id": "s1t2", "name": "", "root": block("t2") },
                { "id": "s1t3", "name": "", "root": block("t3") },
            ]
        }]
    });
    let mut t1 = terminal("t1");
    t1.labels = labels(&[("where", "api / 1")]);
    let mut t3 = terminal("t3");
    t3.labels = labels(&[("where", "api / 3")]);
    let mut t4 = terminal("t4");
    t4.labels = labels(&[("herdr.space", "s1"), ("herdr.tab", "ovis-tb")]);
    let snap = build_snapshot(
        &[t1, t3, t4],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.tabs
            .iter()
            .map(|t| (t.tab_id.as_str(), t.label.as_str(), t.number))
            .collect::<Vec<_>>(),
        vec![("s1t1", "1", 1), ("s1t3", "2", 2), ("ovis-tb", "3", 3)]
    );
}

#[test]
// 27. "numbers a tab the app has not placed by its place among the tabs shown, not by the app's number in its `where` label"
fn numbers_unplaced_tab_by_shown_place_not_where_number() {
    let layout = json!({
        "spaces": [{
            "id": "s1", "name": "api", "tabs": [
                { "id": "s1t1", "name": "", "root": block("t1") },
                { "id": "s1t2", "name": "", "root": block("t2") },
            ]
        }]
    });
    let mut t3 = terminal("t3");
    t3.labels = labels(&[
        ("herdr.space", "s1"),
        ("herdr.tab", "s1t2"),
        ("where", "api / 2"),
    ]);
    let mut t4 = terminal("t4");
    t4.labels = labels(&[
        ("herdr.space", "s1"),
        ("herdr.tab", "s1t3"),
        ("where", "api / 3"),
    ]);
    let snap = build_snapshot(
        &[terminal("t2"), t3, t4],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.tabs
            .iter()
            .map(|t| (t.tab_id.as_str(), t.label.as_str(), t.number))
            .collect::<Vec<_>>(),
        vec![("s1t2", "1", 1), ("s1t3", "2", 2)]
    );
}

#[test]
// 28. "never makes one tab of two: a labeled id the app uses elsewhere gets an id of its own"
fn never_merges_tabs_when_labeled_id_used_elsewhere() {
    let layout = json!({
        "spaces": [
            { "id": "s1", "name": "a", "tabs": [{ "id": "T", "name": "", "root": block("t1") }] },
            { "id": "s2", "name": "b", "tabs": [{ "id": "s2t1", "name": "", "root": block("t2") }] },
        ]
    });
    let mut t3 = terminal("t3");
    t3.labels = labels(&[("herdr.space", "s2"), ("herdr.tab", "T")]);
    let mut t4 = terminal("t4");
    t4.labels = labels(&[("herdr.space", "s2t1")]);
    let snap = build_snapshot(
        &[terminal("t1"), terminal("t2"), t3, t4],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    let p3 = snap.panes.iter().find(|p| p.pane_id == "t3").unwrap();
    assert_eq!(
        (p3.workspace_id.as_str(), p3.tab_id.as_str()),
        ("s2", "s2:t3")
    );
    assert_eq!(
        snap.panes
            .iter()
            .filter(|p| p.tab_id == "T")
            .map(|p| p.pane_id.as_str())
            .collect::<Vec<_>>(),
        vec!["t1"]
    );
    assert_eq!(
        snap.panes
            .iter()
            .find(|p| p.pane_id == "t4")
            .unwrap()
            .workspace_id,
        OTHER_WORKSPACE_ID
    );
}

#[test]
// 29. "puts a labeled terminal in the app's space and tab even when nothing else there is live, so adoption keeps its ids"
fn puts_labeled_terminal_in_empty_app_space_and_tab() {
    let layout = json!({ "spaces": [{ "id": "S", "name": "work", "tabs": [{ "id": "T", "name": "main", "root": { "type": "block", "id": "b", "content": { "terminal": "t1" } } }] }] });
    let mut t5 = terminal("t5");
    t5.labels = labels(&[("herdr.space", "S"), ("herdr.tab", "T")]);
    let snap = build_snapshot(&[t5], Some(&layout), "0.1.14", SnapshotOptions::default());
    let p5 = snap.panes.iter().find(|p| p.pane_id == "t5").unwrap();
    assert_eq!((p5.workspace_id.as_str(), p5.tab_id.as_str()), ("S", "T"));
    assert_eq!(
        snap.workspaces
            .iter()
            .find(|w| w.workspace_id == "S")
            .unwrap()
            .label,
        "work"
    );
    assert_eq!(
        snap.tabs.iter().find(|t| t.tab_id == "T").unwrap().label,
        "main"
    );
}

#[test]
// 30. "never reuses an id the app's document holds for a terminal's own tab"
fn never_reuses_app_doc_id_for_terminals_own_tab() {
    let layout = json!({
        "spaces": [
            { "id": "S", "name": "", "tabs": [] },
            { "id": "O", "name": "other", "tabs": [{ "id": "S:t5", "name": "", "root": { "type": "block", "id": "b", "content": { "terminal": "t1" } } }] },
        ]
    });
    let mut t5 = terminal("t5");
    t5.labels = labels(&[("herdr.space", "S")]);
    let snap = build_snapshot(
        &[terminal("t1"), t5],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    let tab_ids: Vec<_> = snap.tabs.iter().map(|t| t.tab_id.as_str()).collect();
    assert_eq!(tab_ids.iter().collect::<HashSet<_>>().len(), tab_ids.len());
    assert_eq!(
        snap.panes
            .iter()
            .find(|p| p.pane_id == "t5")
            .unwrap()
            .workspace_id,
        "S"
    );
}

#[test]
// 31. "names an unnamed space and tab of the app's after the terminal it gets, as after adoption"
fn names_unnamed_app_space_and_tab_after_adopted_terminal() {
    let layout = json!({ "spaces": [{ "id": "S", "name": "", "folder": "/srv/site", "tabs": [{ "id": "T", "name": "", "root": { "type": "block", "id": "b", "content": { "terminal": "t1" } } }] }] });
    let mut t5 = terminal("t5");
    t5.labels = labels(&[
        ("herdr.space", "S"),
        ("herdr.tab", "T"),
        ("ovis.workspace", "Web"),
        ("ovis.tab", "Logs"),
    ]);
    let snap = build_snapshot(&[t5], Some(&layout), "0.1.14", SnapshotOptions::default());
    assert_eq!(
        (
            snap.workspaces[0].label.as_str(),
            snap.tabs[0].label.as_str()
        ),
        ("Web", "Logs")
    );
}

#[test]
// 32. "names an unnamed space and tab of the app's from the app's own `where` label first"
fn names_unnamed_app_space_and_tab_from_where_first() {
    let layout = json!({ "spaces": [{ "id": "S", "name": "", "tabs": [{ "id": "T", "name": "", "root": { "type": "block", "id": "b", "content": { "terminal": "t1" } } }] }] });
    let mut t5 = terminal("t5");
    t5.labels = labels(&[
        ("herdr.space", "S"),
        ("herdr.tab", "T"),
        ("where", "Work / Logs"),
        ("ovis.workspace", "Web"),
        ("ovis.tab", "Tail"),
    ]);
    let snap = build_snapshot(&[t5], Some(&layout), "0.1.14", SnapshotOptions::default());
    assert_eq!(
        (
            snap.workspaces[0].label.as_str(),
            snap.tabs[0].label.as_str()
        ),
        ("Work", "Logs")
    );
}

#[test]
// 33. "shows no space or tab of the app's with nothing live in it"
fn shows_no_empty_app_space_or_tab() {
    let layout = json!({ "spaces": [{ "id": "S", "name": "work", "tabs": [{ "id": "T", "name": "main", "root": { "type": "block", "id": "b", "content": { "terminal": "t1" } } }] }] });
    let snap = build_snapshot(&[], Some(&layout), "0.1.14", SnapshotOptions::default());
    assert!(snap.workspaces.is_empty());
    assert!(snap.tabs.is_empty());
}

#[test]
// 34. "never gives a workspace and a tab the same id, even when only labels made them"
fn never_gives_workspace_and_tab_same_id_from_labels() {
    let mk = |addr: &str, lbls: &[(&str, &str)]| {
        let mut t = terminal(addr);
        t.labels = labels(lbls);
        t
    };
    let snap = build_snapshot(
        &[
            mk("t1", &[("herdr.space", "S"), ("herdr.tab", "T")]),
            mk("t2", &[("herdr.space", "X"), ("herdr.tab", "S")]),
            mk("t3", &[("herdr.space", "T")]),
            mk("t4", &[("herdr.space", "Y"), ("herdr.tab", "T")]),
        ],
        None,
        "0.1.14",
        SnapshotOptions::default(),
    );
    let ws_ids: Vec<_> = snap
        .workspaces
        .iter()
        .map(|w| w.workspace_id.as_str())
        .collect();
    let tab_ids: Vec<_> = snap.tabs.iter().map(|t| t.tab_id.as_str()).collect();
    assert!(ws_ids.iter().all(|id| !tab_ids.contains(id)));
    assert_eq!(
        snap.panes
            .iter()
            .find(|p| p.pane_id == "t2")
            .unwrap()
            .tab_id,
        "X:t2"
    );
    assert_eq!(
        snap.panes
            .iter()
            .find(|p| p.pane_id == "t4")
            .unwrap()
            .tab_id,
        "Y:t4"
    );
    assert_eq!(tab_ids.iter().collect::<HashSet<_>>().len(), tab_ids.len());
}

#[test]
// 35. "keeps split panes' rects while viewers size each terminal to its pane, so none shrinks (#2812)"
fn keeps_split_panes_rects_stable_across_grid_updates() {
    let lbls = labels(&[("herdr.space", "ovis-s"), ("herdr.tab", "ovis-t")]);
    let doc = json!({
        "schema": 1,
        "workspaces": [{
            "id": "ovis-s",
            "tabs": [{
                "id": "ovis-t",
                "zoomed": null,
                "root": {
                    "split": "right",
                    "ratio": 0.5,
                    "first": { "split": "down", "ratio": 0.5, "first": { "leaf": "t5" }, "second": { "leaf": "t7" } },
                    "second": { "leaf": "t6" }
                }
            }]
        }]
    });
    let mut grids: Vec<HcTerminal> = ["t5", "t7", "t6"]
        .iter()
        .map(|a| {
            let mut t = terminal(a);
            t.cols = 200;
            t.rows = 120;
            t.labels = lbls.clone();
            t
        })
        .collect();

    let mut seen = Vec::new();
    for _ in 0..3 {
        let snap = build_snapshot(
            &grids,
            None,
            "0.1.17",
            SnapshotOptions {
                ovis_doc: Some(&doc),
                ..SnapshotOptions::default()
            },
        );
        let tab = &snap.layouts[0];
        seen.push(
            tab.panes
                .iter()
                .map(|p| (p.pane_id.clone(), p.rect))
                .collect::<Vec<_>>(),
        );
        for held in &mut grids {
            let rect = tab
                .panes
                .iter()
                .find(|p| p.pane_id == held.address)
                .unwrap()
                .rect;
            held.cols = ((rect.width as f64 / tab.area.width as f64) * 160.0).floor() as u32;
            held.rows = ((rect.height as f64 / tab.area.height as f64) * 50.0).floor() as u32;
        }
    }

    assert_eq!(
        seen[0],
        vec![
            (
                "t5".to_string(),
                PaneLayoutRect {
                    x: 0,
                    y: 0,
                    width: 500,
                    height: 500
                }
            ),
            (
                "t7".to_string(),
                PaneLayoutRect {
                    x: 0,
                    y: 500,
                    width: 500,
                    height: 500
                }
            ),
            (
                "t6".to_string(),
                PaneLayoutRect {
                    x: 500,
                    y: 0,
                    width: 500,
                    height: 1000
                }
            ),
        ]
    );
    assert_eq!(seen[1], seen[0]);
    assert_eq!(seen[2], seen[0]);

    let final_snap = build_snapshot(
        &grids,
        None,
        "0.1.17",
        SnapshotOptions {
            ovis_doc: Some(&doc),
            ..SnapshotOptions::default()
        },
    );
    assert_eq!(
        final_snap
            .panes
            .iter()
            .map(|p| (p.pane_id.as_str(), p.grid))
            .collect::<Vec<_>>(),
        vec![
            ("t5", Some(TerminalGrid { cols: 80, rows: 25 })),
            ("t7", Some(TerminalGrid { cols: 80, rows: 25 })),
            ("t6", Some(TerminalGrid { cols: 80, rows: 50 })),
        ]
    );
}

#[test]
// 36. "puts a second unplaced terminal of a tab beside the first, not over it"
fn puts_second_unplaced_terminal_beside_first() {
    let mut t1 = terminal("t1");
    t1.cols = 80;
    t1.labels = labels(&[("herdr.space", "ovis-s"), ("herdr.tab", "ovis-t")]);
    let mut t2 = terminal("t2");
    t2.cols = 60;
    t2.labels = labels(&[("herdr.space", "ovis-s"), ("herdr.tab", "ovis-t")]);
    let snap = build_snapshot(&[t1, t2], None, "0.1.14", SnapshotOptions::default());
    assert_eq!(
        snap.layouts[0]
            .panes
            .iter()
            .map(|p| (p.pane_id.as_str(), p.rect.x))
            .collect::<Vec<_>>(),
        vec![("t1", 0), ("t2", 500)]
    );
}

#[test]
// 37. "keeps the name a person gave once the app adopts the terminal into an unnamed space and tab"
fn keeps_user_name_once_app_adopts_into_unnamed_space_and_tab() {
    let layout = json!({ "spaces": [{ "id": "ovis-s", "name": "", "tabs": [{ "id": "ovis-t", "name": "", "root": block("t1") }] }] });
    let mut t1 = terminal("t1");
    t1.labels = labels(&[
        ("herdr.space", "ovis-s"),
        ("herdr.tab", "ovis-t"),
        ("ovis.workspace", "web"),
        ("ovis.tab", "logs"),
    ]);
    let mut t2 = terminal("t2");
    t2.labels = labels(&[("ovis.tab", "scratch")]);
    let snap = build_snapshot(
        &[t1, t2],
        Some(&layout),
        "0.1.14",
        SnapshotOptions::default(),
    );
    assert_eq!(snap.workspaces[0].label, "web");
    assert_eq!(
        snap.tabs
            .iter()
            .map(|t| t.label.as_str())
            .collect::<Vec<_>>(),
        vec!["logs", "scratch"]
    );
}

#[test]
// 38. "puts a terminal another one started right after its parent's tab, a helper's helper after it, and keeps the rest with the other terminals"
fn puts_helper_after_parent_and_nested_helper_after_helper() {
    let layout = json!({
        "spaces": [{
            "id": "s1", "name": "web", "tabs": [
                { "id": "s1t1", "name": "main", "root": block("t1") },
                { "id": "s1t2", "name": "logs", "root": block("t2") },
            ]
        }]
    });
    let mut t3 = terminal("t3");
    t3.parent = Some("t1".to_string());
    t3.name = Some("tests".to_string());
    let mut t4 = terminal("t4");
    t4.parent = Some("t1".to_string());
    let mut t5 = terminal("t5");
    t5.parent = Some("t3".to_string());
    let mut t6 = terminal("t6");
    t6.parent = Some("t9".to_string());
    let snap = build_snapshot(
        &[
            terminal("t1"),
            terminal("t2"),
            t3,
            t4,
            t5,
            t6,
            terminal("t7"),
        ],
        Some(&layout),
        "0.1.17",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.tabs
            .iter()
            .map(|t| (t.tab_id.as_str(), t.workspace_id.as_str(), t.label.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("s1t1", "s1", "main"),
            ("s1:t3", "s1", "tests"),
            ("s1:t5", "s1", "t5"),
            ("s1:t4", "s1", "t4"),
            ("s1t2", "s1", "logs"),
            ("hc-other:t6", OTHER_WORKSPACE_ID, "t6"),
            ("hc-other:t7", OTHER_WORKSPACE_ID, "t7"),
        ]
    );
    assert_eq!(
        snap.panes
            .iter()
            .map(|p| (p.pane_id.as_str(), p.parent_pane_id.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("t1", None),
            ("t3", Some("t1")),
            ("t5", Some("t3")),
            ("t4", Some("t1")),
            ("t2", None),
            ("t6", None),
            ("t7", None),
        ]
    );
}

#[test]
// 39. "keeps a helper of a terminal under Other terminals right after it there"
fn keeps_helper_under_other_terminals_right_after_parent() {
    let mut t3 = terminal("t3");
    t3.parent = Some("t1".to_string());
    let snap = build_snapshot(
        &[terminal("t1"), terminal("t2"), t3],
        None,
        "0.1.17",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.tabs
            .iter()
            .map(|t| t.tab_id.as_str())
            .collect::<Vec<_>>(),
        vec!["hc-other:t1", "hc-other:t3", "hc-other:t2"]
    );
    assert_eq!(
        snap.panes
            .iter()
            .find(|p| p.pane_id == "t3")
            .unwrap()
            .parent_pane_id
            .as_deref(),
        Some("t1")
    );
}

#[test]
// 40. "marks the panes in a tab of their own terminal, in Other terminals or a helper's, which take no split (#2806)"
fn marks_own_tab_panes_in_other_or_helper_tabs() {
    let kept = labels(&[("herdr.space", "s1"), ("herdr.tab", "tb1")]);
    let mut t1 = terminal("t1");
    t1.labels = kept.clone();
    let mut t2 = terminal("t2");
    t2.labels = kept;
    let mut t3 = terminal("t3");
    t3.parent = Some("t1".to_string());
    let snap = build_snapshot(
        &[t1, t2, t3, terminal("t4")],
        None,
        "0.1.17",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.panes
            .iter()
            .map(|p| (p.pane_id.as_str(), p.tab_id.as_str(), p.own_tab))
            .collect::<Vec<_>>(),
        vec![
            ("t1", "tb1", None),
            ("t2", "tb1", None),
            ("t3", "s1:t3", Some(true)),
            ("t4", "hc-other:t4", Some(true)),
        ]
    );
}

#[test]
// 41. "leaves a terminal the app placed where the app put it, and names its parent"
fn leaves_app_placed_terminal_where_app_put_it_with_parent() {
    let layout = json!({ "spaces": [{ "id": "s1", "name": "web", "tabs": [{ "id": "s1t1", "name": "", "root": block("t1") }, { "id": "s1t2", "name": "", "root": block("t2") }] }] });
    let mut t2 = terminal("t2");
    t2.parent = Some("t1".to_string());
    let snap = build_snapshot(
        &[terminal("t1"), t2],
        Some(&layout),
        "0.1.17",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.panes
            .iter()
            .map(|p| (
                p.pane_id.as_str(),
                p.tab_id.as_str(),
                p.parent_pane_id.as_deref()
            ))
            .collect::<Vec<_>>(),
        vec![("t1", "s1t1", None), ("t2", "s1t2", Some("t1"))]
    );
}

#[test]
// 42. "shows no terminal of another hc machine, labeled, placed or neither, as this PC's (#2768)"
fn excludes_terminals_from_other_machines() {
    let layout = json!({ "spaces": [{ "id": "s1", "name": "here", "tabs": [{ "id": "s1t1", "name": "", "root": { "type": "row", "id": "r", "children": [block("t1"), block("vps/t2")] } }] }] });
    let mut remote_labeled = terminal("vps/t14");
    remote_labeled.labels = labels(&[
        ("herdr.space", "spcRemote"),
        ("herdr.tab", "tbRemote"),
        ("where", "ubuntu / 1"),
    ]);
    let mut t3 = terminal("t3");
    t3.parent = Some("vps/t14".to_string());
    let snap = build_snapshot(
        &[
            terminal("t1"),
            terminal("vps/t2"),
            remote_labeled,
            terminal("vps/t15"),
            t3,
        ],
        Some(&layout),
        "0.1.17",
        SnapshotOptions::default(),
    );
    assert_eq!(
        snap.workspaces
            .iter()
            .map(|w| (w.workspace_id.as_str(), w.label.as_str()))
            .collect::<Vec<_>>(),
        vec![("s1", "here"), (OTHER_WORKSPACE_ID, "Other terminals")]
    );
    assert_eq!(
        snap.panes
            .iter()
            .map(|p| (
                p.pane_id.as_str(),
                p.tab_id.as_str(),
                p.parent_pane_id.as_deref()
            ))
            .collect::<Vec<_>>(),
        vec![("t1", "s1t1", None), ("t3", "hc-other:t3", None)]
    );
}

#[test]
// 43. "carries a blocked agent's kind, its message as written and its progress, and only what it reported"
fn carries_blocked_agent_kind_message_and_progress() {
    let mut t1 = terminal("t1");
    t1.status = Some(HcStatus {
        state: "blocked".to_string(),
        app: Some("codex".to_string()),
        kind: Some("permission".to_string()),
        msg: Some("Allow bash?".to_string()),
        progress: Some(json!(40)),
        title: None,
    });
    let mut t2 = terminal("t2");
    t2.status = Some(HcStatus {
        state: "working".to_string(),
        app: Some("claude".to_string()),
        kind: Some("question".to_string()),
        msg: Some("  ".to_string()),
        progress: Some(json!(150)),
        title: None,
    });
    let mut t3 = terminal("t3");
    t3.status = Some(HcStatus {
        state: "working".to_string(),
        app: Some("claude".to_string()),
        progress: Some(json!(0)),
        ..HcStatus::default()
    });
    let mut t4 = terminal("t4");
    t4.status = Some(HcStatus {
        state: "idle".to_string(),
        app: Some("claude".to_string()),
        progress: Some(json!(90)),
        msg: Some("Done reading".to_string()),
        ..HcStatus::default()
    });
    let snap = build_snapshot(
        &[t1, t2, t3, t4, terminal("t5")],
        None,
        "0.1.17",
        SnapshotOptions::default(),
    );
    let facts: Vec<_> = snap
        .panes
        .iter()
        .map(|p| {
            (
                p.pane_id.as_str(),
                p.agent_kind.as_deref(),
                p.agent_message.as_deref(),
                p.agent_progress,
            )
        })
        .collect();
    assert_eq!(
        facts,
        vec![
            ("t1", Some("permission"), Some("Allow bash?"), Some(40)),
            ("t2", None, None, None),
            ("t3", None, None, Some(0)),
            ("t4", None, None, None),
            ("t5", None, None, None),
        ]
    );
}

#[test]
// 44. "reads OpenCode's own pending records only, by their ids"
fn reads_opencode_pending_records_only() {
    let val = json!({
        "ses_a": { "app": "opencode", "state": "working" },
        "deploy": { "app": "make", "state": "working" },
        "ses_b": "working"
    });
    assert_eq!(opencode_records(Some(&val)), vec!["ses_a".to_string()]);
    assert!(opencode_records(None).is_empty());
}

#[test]
// 45. "puts the session it is given on the pane and its agent"
fn puts_session_on_pane_and_agent() {
    let session = AgentSessionInfo {
        agent: "opencode".to_string(),
        source: "herdr:opencode".to_string(),
        kind: "id".to_string(),
        value: "ses_a".to_string(),
    };
    let mut t1 = terminal("t1");
    t1.status = status("opencode", "idle");
    let session_clone = session.clone();
    let session_fn = move |entry: &HcTerminal| -> Option<AgentSessionInfo> {
        if entry.address == "t1" {
            Some(session_clone.clone())
        } else {
            None
        }
    };
    let snap = build_snapshot(
        &[t1, terminal("t2")],
        None,
        "0.1.18",
        SnapshotOptions {
            session_of: Some(&session_fn),
            ..SnapshotOptions::default()
        },
    );
    assert_eq!(
        snap.panes
            .iter()
            .map(|p| p.agent_session.clone())
            .collect::<Vec<_>>(),
        vec![Some(session.clone()), None]
    );
    assert_eq!(
        snap.agents
            .iter()
            .map(|a| a.agent_session.clone())
            .collect::<Vec<_>>(),
        vec![Some(session)]
    );
}

#[test]
// 46. "types printable characters, Enter, Tab, Backspace, and Alt or Shift on a character hc has no key for; leaves the rest to hc's encoder"
fn key_bytes_handles_printable_stable_and_modifiers() {
    let typed: Vec<_> = [
        "x",
        "A",
        "한",
        " ",
        "Enter",
        "tab",
        "Backspace",
        "plus",
        "shift+plus",
        "alt+|",
        "alt+shift+plus",
    ]
    .iter()
    .map(|k| key_bytes(k))
    .collect();
    assert_eq!(
        typed,
        vec![
            Some("x".to_string()),
            Some("A".to_string()),
            Some("한".to_string()),
            Some(" ".to_string()),
            Some("\r".to_string()),
            Some("\t".to_string()),
            Some("\x7f".to_string()),
            Some("+".to_string()),
            Some("+".to_string()),
            Some("\x1b|".to_string()),
            Some("\x1b+".to_string()),
        ]
    );
    for key in [
        "\x7f",
        "\x1b",
        "esc",
        "Up",
        "ctrl+enter",
        "shift+tab",
        "ctrl+c",
        "C-d",
        "alt+x",
        "ctrl+|",
        "constructor",
        "ctrl+alt+shift+left",
    ] {
        assert_eq!(key_bytes(key), None, "key={key}");
    }
}

#[test]
// 9-engine catalog verification: all 9 retained engines recognized; trimmed engines return None
fn nine_engine_catalog_trim_verification() {
    assert_eq!(SUPPORTED_ENGINES.len(), 9);
    for engine in SUPPORTED_ENGINES {
        let mut t = terminal("t1");
        t.foreground = Some(HcForeground {
            pid: 10,
            name: engine.to_string(),
            argv: Some(vec![engine.to_string()]),
            cwd: None,
        });
        assert_eq!(agent_of(&t, CoreHost::Linux).as_deref(), Some(engine));
    }
    for trimmed in [
        "copilot",
        "devin",
        "gemini",
        "kiro-cli",
        "omo",
        "gjc",
        "letta",
        "cmd",
        "droid",
        "muse",
        "dsh-tui",
        "qwen",
        "prime-agent",
        "hermes",
    ] {
        let mut t = terminal("t1");
        t.foreground = Some(HcForeground {
            pid: 10,
            name: trimmed.to_string(),
            argv: Some(vec![trimmed.to_string()]),
            cwd: None,
        });
        assert_eq!(
            agent_of(&t, CoreHost::Linux),
            None,
            "trimmed engine {trimmed} should not match"
        );
    }
}

#[test]
fn t855r3_herdr_pane_serializes_only_role_and_project_labels() {
    let mut t1 = terminal("t-lead-a");
    t1.labels = Some(indexmap::IndexMap::from([
        ("codinghub.role".to_string(), "leader".to_string()),
        ("codinghub.project".to_string(), "proj-a".to_string()),
        ("codinghub.dir".to_string(), "/secret/proj-a".to_string()),
        ("codinghub.token".to_string(), "secret-tok".to_string()),
        ("custom.internal".to_string(), "hidden".to_string()),
    ]));
    let t2 = terminal("t-plain");
    let snap = build_snapshot(&[t1, t2], None, "host", SnapshotOptions::default());
    let p1 = snap.panes.iter().find(|p| p.pane_id == "t-lead-a").unwrap();
    let p2 = snap.panes.iter().find(|p| p.pane_id == "t-plain").unwrap();

    let v1 = serde_json::to_value(p1).unwrap();
    let labels = v1.get("labels").and_then(|v| v.as_object()).expect("pane should serialize allowlisted labels");
    assert_eq!(labels.len(), 2, "must serialize ONLY codinghub.role and codinghub.project: {labels:?}");
    assert_eq!(labels.get("codinghub.role").and_then(|v| v.as_str()), Some("leader"));
    assert_eq!(labels.get("codinghub.project").and_then(|v| v.as_str()), Some("proj-a"));
    assert!(!labels.contains_key("codinghub.dir"));
    assert!(!labels.contains_key("codinghub.token"));
    assert!(!labels.contains_key("custom.internal"));

    let v2 = serde_json::to_value(p2).unwrap();
    assert!(v2.get("labels").is_none(), "plain pane without role/project must omit labels: {v2}");
}
