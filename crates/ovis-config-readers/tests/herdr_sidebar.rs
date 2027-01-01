//! 1:1 port of `work/ovis/server/herdr-sidebar.test.ts`.
//! All filesystem tests run strictly inside `tempfile::tempdir()`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use indexmap::IndexMap;
use serde_json::{Value, json};
use tempfile::TempDir;

use ovis_config_readers::{
    AgentRecord, AgentRowTokens, HerdrSidebarConfig, Machine, PaneRecord, PaneTokenRule,
    PaneTokenSpec, SessionSnapshot, agent_row_tokens, decided_row_tokens, herdr_config_path,
    pane_token_values, parse_toml, read_herdr_config, reported_token_values,
    snapshot_without_hidden_tokens, without_hidden_tokens,
};

fn parse(text: &str) -> Option<AgentRowTokens> {
    let val = parse_toml(text).expect("valid TOML");
    agent_row_tokens(&val)
}

fn config_file(dir: &TempDir, name: &str, text: Option<&str>) -> PathBuf {
    let path = dir.path().join(name);
    if let Some(content) = text {
        fs::write(&path, content).expect("write config");
    }
    path
}

fn make_tokens(map: Value) -> IndexMap<String, Value> {
    match map {
        Value::Object(obj) => obj.into_iter().collect(),
        _ => panic!("expected object"),
    }
}

fn pane(pane_id: &str, agent: Option<&str>, tokens: Option<Value>) -> PaneRecord {
    PaneRecord {
        pane_id: pane_id.to_string(),
        agent: agent.map(str::to_string),
        tokens: tokens.map(make_tokens),
        extra: IndexMap::new(),
    }
}

fn agent_rec(pane_id: &str, agent: &str, tokens: Option<Value>) -> AgentRecord {
    AgentRecord {
        pane_id: pane_id.to_string(),
        agent: Some(agent.to_string()),
        tokens: tokens.map(make_tokens),
        extra: IndexMap::new(),
    }
}

fn machine_with(panes: Vec<PaneRecord>, agents: Vec<AgentRecord>) -> Machine {
    Machine {
        id: "local".to_string(),
        state: Some("connected".to_string()),
        snapshot: Some(SessionSnapshot {
            panes,
            agents,
            extra: IndexMap::new(),
        }),
        extra: IndexMap::new(),
    }
}

fn wait_for_change(config: &HerdrSidebarConfig, edit: impl FnOnce()) {
    let (tx, rx) = mpsc::channel();
    let sub = config.subscribe(move |_| {
        let _ = tx.send(());
    });
    edit();
    rx.recv_timeout(Duration::from_secs(5))
        .expect("timed out waiting for sidebar config change");
    sub.unsubscribe();
}

// Original: herdrConfigPath > follows herdr: HERDR_CONFIG_PATH, then XDG_CONFIG_HOME on any platform, then the platform's own place
#[test]
fn herdr_config_path_follows_herdr_precedence() {
    let env1 = HashMap::from([
        ("HERDR_CONFIG_PATH".to_string(), "/etc/h.toml".to_string()),
        ("XDG_CONFIG_HOME".to_string(), "/x".to_string()),
    ]);
    assert_eq!(herdr_config_path(&env1, "linux", "/home/me"), "/etc/h.toml");

    let env2 = HashMap::from([("XDG_CONFIG_HOME".to_string(), "/x".to_string())]);
    assert_eq!(
        herdr_config_path(&env2, "win32", "/home/me"),
        Path::new("/x")
            .join("herdr")
            .join("config.toml")
            .to_string_lossy()
    );

    let empty = HashMap::new();
    assert_eq!(
        herdr_config_path(&empty, "darwin", "/home/me"),
        Path::new("/home/me")
            .join(".config")
            .join("herdr")
            .join("config.toml")
            .to_string_lossy()
    );

    let env4 = HashMap::from([(
        "APPDATA".to_string(),
        "C:/Users/me/AppData/Roaming".to_string(),
    )]);
    assert_eq!(
        herdr_config_path(&env4, "win32", "C:/Users/me"),
        Path::new("C:/Users/me/AppData/Roaming")
            .join("herdr")
            .join("config.toml")
            .to_string_lossy()
    );

    assert_eq!(
        herdr_config_path(&empty, "win32", "C:/Users/me"),
        Path::new("C:/Users/me")
            .join("AppData")
            .join("Roaming")
            .join("herdr")
            .join("config.toml")
            .to_string_lossy()
    );
}

// Original: agentRowTokens > takes the `$name` tokens of herdr's agent rows, in order, each place of one named twice, and leaves the built-ins and styles
#[test]
fn agent_row_tokens_takes_dollar_tokens_in_order_and_leaves_builtins_and_styles() {
    assert_eq!(
        parse(
            r##"
[ui.sidebar.agents]
rows = [["state_icon", "machine", "workspace", { token = "tab", rules = [{ equals = "Agent", hide = true }] }], ["agent"], [{ token = "$summary", dim = true, fg = "#89b4fa" }, "$progress"]]

[ui.sidebar.spaces]
rows = [["state_icon", "workspace"], ["$workspace_only"]]
"##
        ),
        Some(AgentRowTokens {
            rows: Some(vec![
                PaneTokenSpec {
                    name: "summary".to_string(),
                    rules: None,
                },
                PaneTokenSpec {
                    name: "progress".to_string(),
                    rules: None,
                },
            ]),
            by_agent: IndexMap::new(),
        })
    );

    assert_eq!(
        parse(
            r#"[ui.sidebar.agents]
rows = [["state_icon", "workspace"], ["agent", { token = "$quota", rules = [{ equals = "unknown", hide = true }] }], ["$quota"]]"#
        ),
        Some(AgentRowTokens {
            rows: Some(vec![
                PaneTokenSpec {
                    name: "quota".to_string(),
                    rules: Some(vec![PaneTokenRule {
                        equals: Some("unknown".to_string()),
                        hide: Some(true),
                        ..Default::default()
                    }]),
                },
                PaneTokenSpec {
                    name: "quota".to_string(),
                    rules: None,
                },
            ]),
            by_agent: IndexMap::new(),
        })
    );
}

// Original: agentRowTokens > keeps a token's rules only when one of them hides it, without their styles
#[test]
fn agent_row_tokens_keeps_rules_only_when_one_hides_without_styles() {
    let parsed = parse(
        r##"
[ui.sidebar.agents]
rows = [[
  { token = "$quota", rules = [{ starts_with = "5h", fg = "#f55" }, { equals = "none", ignore_case = true, hide = true }] },
  { token = "$load", fg = "#fff", rules = [{ gt = 80, fg = "#f55", bold = true }, { gt = 50, fg = "#fc0" }] },
  { token = "$eta", rules = [{ lt = 1, hide = true }, { gt = 1, ignore_case = true, hide = true }, { equals = "a", contains = "b", hide = true }, { hide = true }] },
]]
"##,
    )
    .expect("parsed");

    assert_eq!(
        parsed.rows,
        Some(vec![
            PaneTokenSpec {
                name: "quota".to_string(),
                rules: Some(vec![
                    PaneTokenRule {
                        starts_with: Some("5h".to_string()),
                        ..Default::default()
                    },
                    PaneTokenRule {
                        equals: Some("none".to_string()),
                        ignore_case: Some(true),
                        hide: Some(true),
                        ..Default::default()
                    },
                ]),
            },
            PaneTokenSpec {
                name: "load".to_string(),
                rules: None,
            },
            PaneTokenSpec {
                name: "eta".to_string(),
                rules: Some(vec![PaneTokenRule {
                    lt: Some(1.0),
                    hide: Some(true),
                    ..Default::default()
                }]),
            },
        ])
    );
}

// Original: agentRowTokens > an agent's own rows stand beside `rows`, which may be unset
#[test]
fn agent_row_tokens_by_agent_stands_beside_rows_which_may_be_unset() {
    let mut expected_by_agent = IndexMap::new();
    expected_by_agent.insert(
        "claude".to_string(),
        vec![
            PaneTokenSpec {
                name: "quota".to_string(),
                rules: None,
            },
            PaneTokenSpec {
                name: "model".to_string(),
                rules: None,
            },
        ],
    );
    expected_by_agent.insert("codex".to_string(), vec![]);

    assert_eq!(
        parse(
            r#"
[ui.sidebar.agents]
rows = [["state_icon", "agent"]]

[ui.sidebar.agents.rows_by_agent]
claude = [["state_icon", "agent"], ["$quota", "$model"]]
codex = [["agent"]]
"#
        ),
        Some(AgentRowTokens {
            rows: Some(vec![]),
            by_agent: expected_by_agent,
        })
    );

    let mut only_claude = IndexMap::new();
    only_claude.insert(
        "claude".to_string(),
        vec![PaneTokenSpec {
            name: "quota".to_string(),
            rules: None,
        }],
    );
    assert_eq!(
        parse("[ui.sidebar.agents.rows_by_agent]\nclaude = [[\"$quota\"]]"),
        Some(AgentRowTokens {
            rows: None,
            by_agent: only_claude,
        })
    );
}

// Original: agentRowTokens > a config that sets no agent rows, or rows herdr would refuse, names no token
#[test]
fn agent_row_tokens_unset_or_invalid_rows_returns_none() {
    assert_eq!(parse("onboarding = false"), None);
    assert_eq!(parse("[ui]\nsidebar_width = 30"), None);
    assert_eq!(parse("[ui.sidebar.agents]\nrow_gap = 1"), None);
    assert_eq!(parse("[ui.sidebar.agents]\nrows = [\"$quota\"]"), None);
    assert_eq!(
        parse(
            r#"[ui.sidebar.agents]\nrows = [["$", "$has space", 3, { dim = true }, "$ok"]]"#
                .replace("\\n", "\n")
                .as_str()
        ),
        Some(AgentRowTokens {
            rows: Some(vec![PaneTokenSpec {
                name: "ok".to_string(),
                rules: None,
            }]),
            by_agent: IndexMap::new(),
        })
    );
    assert_eq!(agent_row_tokens(&Value::Null), None);
    assert_eq!(agent_row_tokens(&json!({ "ui": [] })), None);
}

// Original: decidedRowTokens > decides the hide rules for the values the PCs report, as the browser would, and names none of their operands
#[test]
fn decided_row_tokens_decides_hide_rules_without_leaking_operands() {
    let raw = parse(
        r#"
[ui.sidebar.agents]
rows = [
  ["agent", { token = "$quota", rules = [{ equals = "private-literal", hide = true }, { starts_with = "5h 100%", hide = true }] }, { token = "$load", rules = [{ gt = 80, hide = true }] }],
  [{ token = "$eta", rules = [{ equals = "soon", hide = true }] }, "$eta", "$model"],
]

[ui.sidebar.agents.rows_by_agent]
codex = [[{ token = "$quota", rules = [{ starts_with = "5h 4" }, { contains = "WK", ignore_case = true, hide = true }] }]]
"#,
    );
    let panes = vec![
        pane(
            "w1:p1",
            Some("claude"),
            Some(
                json!({ "quota": "5h 100% · Wk 3%", "load": "95", "eta": "soon", "model": "opus" }),
            ),
        ),
        pane(
            "w1:p2",
            Some("codex"),
            Some(json!({ "quota": "5h 40% · wk 70%", "load": "12", "eta": "  " })),
        ),
        pane("w1:p3", Some("codex"), None),
    ];
    let agents = vec![agent_rec(
        "w1:p3",
        "codex",
        Some(json!({ "quota": "5h 10% · Wk 9%", "load": 99 })),
    )];
    let away = Machine {
        id: "away".to_string(),
        state: Some("disconnected".to_string()),
        snapshot: None,
        extra: IndexMap::new(),
    };
    let rep = reported_token_values(&[machine_with(panes.clone(), agents.clone()), away]);
    let told = decided_row_tokens(raw.as_ref(), &[&rep]);
    let rest = PaneTokenRule {
        contains: Some(String::new()),
        hide: Some(true),
        ..Default::default()
    };

    let mut expected_by_agent = IndexMap::new();
    expected_by_agent.insert(
        "codex".to_string(),
        vec![PaneTokenSpec {
            name: "quota".to_string(),
            rules: Some(vec![
                PaneTokenRule {
                    equals: Some("5h 40% · wk 70%".to_string()),
                    ..Default::default()
                },
                rest.clone(),
            ]),
        }],
    );

    assert_eq!(
        told,
        Some(AgentRowTokens {
            rows: Some(vec![
                PaneTokenSpec {
                    name: "quota".to_string(),
                    rules: Some(vec![
                        PaneTokenRule {
                            equals: Some("5h 10% · Wk 9%".to_string()),
                            ..Default::default()
                        },
                        PaneTokenRule {
                            equals: Some("5h 40% · wk 70%".to_string()),
                            ..Default::default()
                        },
                        rest.clone(),
                    ]),
                },
                PaneTokenSpec {
                    name: "load".to_string(),
                    rules: Some(vec![
                        PaneTokenRule {
                            equals: Some("12".to_string()),
                            ..Default::default()
                        },
                        rest.clone(),
                    ]),
                },
                PaneTokenSpec {
                    name: "eta".to_string(),
                    rules: Some(vec![rest.clone()]),
                },
                PaneTokenSpec {
                    name: "eta".to_string(),
                    rules: None,
                },
                PaneTokenSpec {
                    name: "model".to_string(),
                    rules: None,
                },
            ]),
            by_agent: expected_by_agent,
        })
    );

    let text = serde_json::to_string(&told).expect("serialize");
    for operand in [
        "private-literal",
        "80",
        "WK",
        "starts_with",
        "\"contains\":\"W",
        "gt",
        "ignore_case",
    ] {
        assert!(!text.contains(operand), "leaked operand {operand}");
    }

    for agent in [Some("claude"), Some("codex"), None] {
        for p in &panes {
            assert_eq!(
                pane_token_values(told.as_ref(), agent, p.tokens.as_ref()),
                pane_token_values(raw.as_ref(), agent, p.tokens.as_ref())
            );
        }
        for a in &agents {
            assert_eq!(
                pane_token_values(told.as_ref(), agent, a.tokens.as_ref()),
                pane_token_values(raw.as_ref(), agent, a.tokens.as_ref())
            );
        }
    }

    let rep1 = reported_token_values(&[machine_with(
        vec![pane("w1:p1", None, Some(json!({ "load": "50" })))],
        vec![],
    )]);
    let rep2 = reported_token_values(&[machine_with(
        vec![
            pane("w1:p1", None, Some(json!({ "load": "95" }))),
            pane("w1:p2", None, Some(json!({ "load": "12" }))),
        ],
        vec![],
    )]);
    let multi = decided_row_tokens(raw.as_ref(), &[&rep1, &rep2]).expect("multi");
    assert_eq!(
        multi.rows.as_ref().expect("rows")[1],
        PaneTokenSpec {
            name: "load".to_string(),
            rules: Some(vec![
                PaneTokenRule {
                    equals: Some("12".to_string()),
                    ..Default::default()
                },
                PaneTokenRule {
                    equals: Some("50".to_string()),
                    ..Default::default()
                },
                rest.clone(),
            ]),
        }
    );

    let rep_panes = reported_token_values(&[machine_with(panes, vec![])]);
    assert_eq!(decided_row_tokens(None, &[&rep_panes]), None);

    let mut empty_by_agent = IndexMap::new();
    empty_by_agent.insert(
        "codex".to_string(),
        vec![PaneTokenSpec {
            name: "quota".to_string(),
            rules: Some(vec![rest.clone()]),
        }],
    );
    assert_eq!(
        decided_row_tokens(raw.as_ref(), &[]),
        Some(AgentRowTokens {
            rows: Some(vec![
                PaneTokenSpec {
                    name: "quota".to_string(),
                    rules: Some(vec![rest.clone()]),
                },
                PaneTokenSpec {
                    name: "load".to_string(),
                    rules: Some(vec![rest.clone()]),
                },
                PaneTokenSpec {
                    name: "eta".to_string(),
                    rules: Some(vec![rest.clone()]),
                },
                PaneTokenSpec {
                    name: "eta".to_string(),
                    rules: None,
                },
                PaneTokenSpec {
                    name: "model".to_string(),
                    rules: None,
                },
            ]),
            by_agent: empty_by_agent,
        })
    );
}

// Original: withoutHiddenTokens > leaves out the values the rules hide wherever they name them, under each row's own agent, and changes no machine
#[test]
fn without_hidden_tokens_leaves_out_hidden_values_and_preserves_input() {
    let raw = parse(
        r#"
[ui.sidebar.agents]
rows = [
  ["agent", { token = "$quota", rules = [{ equals = "private-literal", hide = true }, { starts_with = "5h 100%", hide = true }] }, { token = "$load", rules = [{ gt = 80, hide = true }] }],
  [{ token = "$eta", rules = [{ equals = "soon", hide = true }] }, "$eta", "$model"],
]

[ui.sidebar.agents.rows_by_agent]
codex = [[{ token = "$quota", rules = [{ starts_with = "5h 4" }, { contains = "WK", ignore_case = true, hide = true }] }]]
"#,
    );
    let panes = vec![
        pane(
            "w1:p1",
            Some("claude"),
            Some(
                json!({ "quota": "5h 100% · Wk 3%", "load": "95", "eta": "soon", "model": "opus" }),
            ),
        ),
        pane(
            "w1:p2",
            Some("codex"),
            Some(json!({ "quota": "5h 40% · wk 70%", "load": "12", "eta": "  " })),
        ),
        pane("w1:p3", Some("codex"), None),
        pane("w1:p4", Some("  "), Some(json!({ "load": "95" }))),
        pane("w1:p5", Some("claude"), Some(json!({ "load": "95" }))),
    ];
    let agents = vec![
        agent_rec(
            "w1:p3",
            "codex",
            Some(json!({ "quota": "5h 10% · Wk 9%", "load": 99 })),
        ),
        agent_rec("w1:p4", "codex", None),
        agent_rec("w1:p5", "codex", None),
    ];
    let machines = vec![
        machine_with(panes.clone(), agents.clone()),
        Machine {
            id: "away".to_string(),
            state: Some("disconnected".to_string()),
            snapshot: None,
            extra: IndexMap::new(),
        },
    ];
    let before = serde_json::to_string(&machines).expect("serialize before");
    let shown = without_hidden_tokens(raw.as_ref(), &machines);
    assert_eq!(serde_json::to_string(&machines).expect("after"), before);

    let snap = shown[0].snapshot.as_ref().expect("snapshot");
    assert_eq!(
        snap.panes[0].tokens,
        Some(make_tokens(json!({ "eta": "soon", "model": "opus" })))
    );
    assert_eq!(
        snap.panes[1].tokens,
        Some(make_tokens(
            json!({ "quota": "5h 40% · wk 70%", "load": "12", "eta": "  " })
        ))
    );
    assert_eq!(snap.panes[2].tokens, None);
    assert_eq!(
        snap.panes[3].tokens,
        Some(make_tokens(json!({ "load": "95" })))
    );
    assert_eq!(snap.panes[4].tokens, Some(IndexMap::new()));

    assert_eq!(
        snap.agents[0].tokens,
        Some(make_tokens(json!({ "load": 99 })))
    );
    assert_eq!(snap.agents[1].tokens, None);
    assert_eq!(snap.agents[2].tokens, None);
    assert_eq!(shown[1], machines[1]);

    let rep = reported_token_values(&shown);
    let told = decided_row_tokens(raw.as_ref(), &[&rep]);
    let told_json = serde_json::to_string(&told).expect("told json");
    assert!(!told_json.contains("private-literal"));
    assert!(!told_json.contains("starts_with"));
    assert!(!told_json.contains("\"gt\""));
    assert!(!told_json.contains("ignore_case"));

    for (index, p) in panes.iter().enumerate() {
        let record = agents.iter().find(|c| c.pane_id == p.pane_id);
        let agent = p
            .agent
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| record.and_then(|r| r.agent.as_deref()));
        let shown_record = snap.agents.iter().find(|c| c.pane_id == p.pane_id);
        assert_eq!(
            pane_token_values(
                told.as_ref(),
                agent,
                snap.panes[index]
                    .tokens
                    .as_ref()
                    .or_else(|| shown_record.and_then(|r| r.tokens.as_ref()))
            ),
            pane_token_values(
                raw.as_ref(),
                agent,
                p.tokens
                    .as_ref()
                    .or_else(|| record.and_then(|r| r.tokens.as_ref()))
            )
        );
    }

    assert_eq!(without_hidden_tokens(None, &machines), machines);
}

// Original: withoutHiddenTokens > keeps the background tag a rule hides, so the row still files under background agents, and the row still draws none of it
#[test]
fn without_hidden_tokens_keeps_background_role_tag() {
    let raw = parse(
        r#"
[ui.sidebar.agents]
rows = [["agent", { token = "$role", rules = [{ equals = "background", ignore_case = true, hide = true }] }]]
"#,
    );
    let shown = without_hidden_tokens(
        raw.as_ref(),
        &[machine_with(
            vec![
                pane(
                    "w1:p1",
                    Some("claude"),
                    Some(json!({ "role": "Background" })),
                ),
                pane(
                    "w1:p2",
                    Some("claude"),
                    Some(json!({ "role": "BACKGROUND-ish" })),
                ),
            ],
            vec![],
        )],
    );
    let snap = shown[0].snapshot.as_ref().expect("snapshot");
    assert_eq!(
        snap.panes[0].tokens,
        Some(make_tokens(json!({ "role": "Background" })))
    );
    assert_eq!(
        snap.panes[1].tokens,
        Some(make_tokens(json!({ "role": "BACKGROUND-ish" })))
    );
    let rep = reported_token_values(&shown);
    let told = decided_row_tokens(raw.as_ref(), &[&rep]);
    assert_eq!(
        pane_token_values(
            told.as_ref(),
            Some("claude"),
            Some(&make_tokens(json!({ "role": "Background" })))
        ),
        Vec::<String>::new()
    );
}

// Original: HerdrSidebarConfig > reads the file, and tells a listener when what the rows draw changes, not when the file merely changes
#[test]
fn herdr_sidebar_config_notifies_only_when_drawn_rows_change() {
    let dir = TempDir::new().expect("tempdir");
    let path = config_file(
        &dir,
        "config-1.toml",
        Some("[ui.sidebar.agents]\nrows = [[\"agent\", \"$quota\"]]"),
    );
    let config = HerdrSidebarConfig::new(&path, 10);
    assert_eq!(
        config.get(),
        Some(AgentRowTokens {
            rows: Some(vec![PaneTokenSpec {
                name: "quota".to_string(),
                rules: None,
            }]),
            by_agent: IndexMap::new(),
        })
    );

    let told: Arc<Mutex<Vec<Option<AgentRowTokens>>>> = Arc::new(Mutex::new(Vec::new()));
    let told_clone = Arc::clone(&told);
    let sub = config.subscribe(move |layout| {
        told_clone.lock().expect("lock").push(layout);
    });

    // Comment/builtin-only change -> size changes, parsed rows equal -> no notification.
    fs::write(
        &path,
        "# a comment\n[ui.sidebar.agents]\nrows = [[\"state_icon\", \"agent\", \"$quota\"]]",
    )
    .expect("write");
    assert_eq!(
        config.get(),
        Some(AgentRowTokens {
            rows: Some(vec![PaneTokenSpec {
                name: "quota".to_string(),
                rules: None,
            }]),
            by_agent: IndexMap::new(),
        })
    );
    assert!(told.lock().expect("lock").is_empty());

    // Add $summary -> notifies.
    fs::write(
        &path,
        "[ui.sidebar.agents]\nrows = [[\"agent\", \"$quota\", \"$summary\"]]",
    )
    .expect("write");
    assert_eq!(
        config.get(),
        Some(AgentRowTokens {
            rows: Some(vec![
                PaneTokenSpec {
                    name: "quota".to_string(),
                    rules: None,
                },
                PaneTokenSpec {
                    name: "summary".to_string(),
                    rules: None,
                },
            ]),
            by_agent: IndexMap::new(),
        })
    );
    assert_eq!(told.lock().expect("lock").len(), 1);

    // Invalid TOML -> notifies with None via poller.
    wait_for_change(&config, || {
        fs::write(&path, "[ui.sidebar.agents\nrows = [[").expect("write bad toml");
    });
    assert_eq!(told.lock().expect("lock")[1], None);

    // Recreate valid TOML -> notifies with $eta.
    wait_for_change(&config, || {
        fs::remove_file(&path).expect("rm");
        fs::write(&path, "[ui.sidebar.agents]\nrows = [[\"$eta\"]]").expect("write eta");
    });
    assert_eq!(
        told.lock().expect("lock")[2],
        Some(AgentRowTokens {
            rows: Some(vec![PaneTokenSpec {
                name: "eta".to_string(),
                rules: None,
            }]),
            by_agent: IndexMap::new(),
        })
    );

    sub.unsubscribe();

    fs::write(
        &path,
        "[ui.sidebar.agents]\nrows = [[\"$other\", \"$names\"]]",
    )
    .expect("write after unsub");
    assert_eq!(
        config.get(),
        Some(AgentRowTokens {
            rows: Some(vec![
                PaneTokenSpec {
                    name: "other".to_string(),
                    rules: None,
                },
                PaneTokenSpec {
                    name: "names".to_string(),
                    rules: None,
                },
            ]),
            by_agent: IndexMap::new(),
        })
    );
    assert_eq!(told.lock().expect("lock").len(), 3);
}

// Original: HerdrSidebarConfig > a missing config names no token
#[test]
fn herdr_sidebar_config_missing_file_returns_none() {
    let dir = TempDir::new().expect("tempdir");
    let path = config_file(&dir, "missing.toml", None);
    assert_eq!(HerdrSidebarConfig::with_default_poll(path).get(), None);
}

// Original: HerdrSidebarConfig > keeps custom rows with line-start BOMs using "\n" line endings
#[test]
fn herdr_sidebar_config_keeps_custom_rows_with_line_start_boms_lf() {
    let dir = TempDir::new().expect("tempdir");
    let content = [
        "\u{FEFF}# herdr config",
        "\u{FEFF}[ui.sidebar.agents]",
        "\u{FEFF}rows = [[\"$quota\", { token = \"$summary\", rules = [{ equals = \"a\u{FEFF}b\", hide = true }] }]]",
        "\u{FEFF}[ui.sidebar.agents.rows_by_agent]",
        "\u{FEFF}codex = [[\"$progress\"]]",
    ]
    .join("\n");
    let path = config_file(&dir, "bom-lf.toml", Some(&content));
    let mut by_agent = IndexMap::new();
    by_agent.insert(
        "codex".to_string(),
        vec![PaneTokenSpec {
            name: "progress".to_string(),
            rules: None,
        }],
    );
    assert_eq!(
        HerdrSidebarConfig::with_default_poll(path).get(),
        Some(AgentRowTokens {
            rows: Some(vec![
                PaneTokenSpec {
                    name: "quota".to_string(),
                    rules: None,
                },
                PaneTokenSpec {
                    name: "summary".to_string(),
                    rules: Some(vec![PaneTokenRule {
                        equals: Some("a\u{FEFF}b".to_string()),
                        hide: Some(true),
                        ..Default::default()
                    }]),
                },
            ]),
            by_agent,
        })
    );
}

// Original: HerdrSidebarConfig > keeps custom rows with line-start BOMs using "\r\n" line endings
#[test]
fn herdr_sidebar_config_keeps_custom_rows_with_line_start_boms_crlf() {
    let dir = TempDir::new().expect("tempdir");
    let content = [
        "\u{FEFF}# herdr config",
        "\u{FEFF}[ui.sidebar.agents]",
        "\u{FEFF}rows = [[\"$quota\", { token = \"$summary\", rules = [{ equals = \"a\u{FEFF}b\", hide = true }] }]]",
        "\u{FEFF}[ui.sidebar.agents.rows_by_agent]",
        "\u{FEFF}codex = [[\"$progress\"]]",
    ]
    .join("\r\n");
    let path = config_file(&dir, "bom-crlf.toml", Some(&content));
    let mut by_agent = IndexMap::new();
    by_agent.insert(
        "codex".to_string(),
        vec![PaneTokenSpec {
            name: "progress".to_string(),
            rules: None,
        }],
    );
    assert_eq!(
        HerdrSidebarConfig::with_default_poll(path).get(),
        Some(AgentRowTokens {
            rows: Some(vec![
                PaneTokenSpec {
                    name: "quota".to_string(),
                    rules: None,
                },
                PaneTokenSpec {
                    name: "summary".to_string(),
                    rules: Some(vec![PaneTokenRule {
                        equals: Some("a\u{FEFF}b".to_string()),
                        hide: Some(true),
                        ..Default::default()
                    }]),
                },
            ]),
            by_agent,
        })
    );
}

// Original: HerdrSidebarConfig > falls back when a config becomes a directory
#[test]
fn herdr_sidebar_config_falls_back_when_config_becomes_directory() {
    let dir = TempDir::new().expect("tempdir");
    let path = config_file(
        &dir,
        "becomes-dir.toml",
        Some("[ui.sidebar.agents]\nrows = [[\"$quota\"]]"),
    );
    let config = HerdrSidebarConfig::with_default_poll(&path);
    assert_eq!(
        config.get(),
        Some(AgentRowTokens {
            rows: Some(vec![PaneTokenSpec {
                name: "quota".to_string(),
                rules: None,
            }]),
            by_agent: IndexMap::new(),
        })
    );
    fs::remove_file(&path).expect("rm");
    fs::create_dir(&path).expect("mkdir");
    assert_eq!(config.get(), None);
}

// Original: HerdrSidebarConfig > preserves line-start BOMs inside """ multiline rule values
#[test]
fn herdr_sidebar_config_preserves_bom_in_multiline_basic_string() {
    let dir = TempDir::new().expect("tempdir");
    let content = [
        "# Delimiters in comments do not open strings: \"\"\" '''",
        "literal = '\"\"\"'",
        "basic = \"''' and \\\"quoted\\\"\"",
        "\u{FEFF}[ui.sidebar.agents]",
        "rows = [[{ token = \"$summary\", rules = [{ equals = \"\"\"first",
        "\u{FEFF}second",
        "\"\"\", hide = true }] }]]",
        "\u{FEFF}[ui.sidebar.agents.rows_by_agent]",
        "codex = [[\"$progress\"]]",
    ]
    .join("\n");
    let path = config_file(&dir, "ml-basic.toml", Some(&content));
    let mut by_agent = IndexMap::new();
    by_agent.insert(
        "codex".to_string(),
        vec![PaneTokenSpec {
            name: "progress".to_string(),
            rules: None,
        }],
    );
    assert_eq!(
        HerdrSidebarConfig::with_default_poll(path).get(),
        Some(AgentRowTokens {
            rows: Some(vec![PaneTokenSpec {
                name: "summary".to_string(),
                rules: Some(vec![PaneTokenRule {
                    equals: Some("first\n\u{FEFF}second\n".to_string()),
                    hide: Some(true),
                    ..Default::default()
                }]),
            }]),
            by_agent,
        })
    );
}

// Original: HerdrSidebarConfig > preserves line-start BOMs inside ''' multiline rule values
#[test]
fn herdr_sidebar_config_preserves_bom_in_multiline_literal_string() {
    let dir = TempDir::new().expect("tempdir");
    let content = [
        "# Delimiters in comments do not open strings: \"\"\" '''",
        "literal = '\"\"\"'",
        "basic = \"''' and \\\"quoted\\\"\"",
        "\u{FEFF}[ui.sidebar.agents]",
        "rows = [[{ token = \"$summary\", rules = [{ equals = '''first",
        "\u{FEFF}second",
        "''', hide = true }] }]]",
        "\u{FEFF}[ui.sidebar.agents.rows_by_agent]",
        "codex = [[\"$progress\"]]",
    ]
    .join("\n");
    let path = config_file(&dir, "ml-literal.toml", Some(&content));
    let mut by_agent = IndexMap::new();
    by_agent.insert(
        "codex".to_string(),
        vec![PaneTokenSpec {
            name: "progress".to_string(),
            rules: None,
        }],
    );
    assert_eq!(
        HerdrSidebarConfig::with_default_poll(path).get(),
        Some(AgentRowTokens {
            rows: Some(vec![PaneTokenSpec {
                name: "summary".to_string(),
                rules: Some(vec![PaneTokenRule {
                    equals: Some("first\n\u{FEFF}second\n".to_string()),
                    hide: Some(true),
                    ..Default::default()
                }]),
            }]),
            by_agent,
        })
    );
}

// Original: HerdrSidebarConfig > honours escaped quotes and quote runs in multiline basic strings
#[test]
fn herdr_sidebar_config_honours_escaped_quotes_and_quote_runs_in_multiline_basic_strings() {
    let dir = TempDir::new().expect("tempdir");
    let content = [
        "[ui.sidebar.agents]",
        r#"rows = [[{ token = "$summary", rules = [{ equals = """first\""""#,
        "\u{FEFF}second",
        r#"last""""", hide = true }] }]]"#,
        "\u{FEFF}rows_by_agent = { codex = [[\"$progress\"]] }",
    ]
    .join("\r\n");
    let path = config_file(&dir, "ml-quotes.toml", Some(&content));
    let mut by_agent = IndexMap::new();
    by_agent.insert(
        "codex".to_string(),
        vec![PaneTokenSpec {
            name: "progress".to_string(),
            rules: None,
        }],
    );
    assert_eq!(
        HerdrSidebarConfig::with_default_poll(path).get(),
        Some(AgentRowTokens {
            rows: Some(vec![PaneTokenSpec {
                name: "summary".to_string(),
                rules: Some(vec![PaneTokenRule {
                    equals: Some("first\"\"\"\n\u{FEFF}second\nlast\"\"".to_string()),
                    hide: Some(true),
                    ..Default::default()
                }]),
            }]),
            by_agent,
        })
    );
}

// Original: HerdrSidebarConfig > falls back for a config larger than the size cap
#[test]
fn herdr_sidebar_config_falls_back_for_oversized_config() {
    let dir = TempDir::new().expect("tempdir");
    let big = format!(
        "[ui.sidebar.agents]\nrows = [[\"$quota\"]]\n#{}",
        "x".repeat(1024 * 1024)
    );
    let path = config_file(&dir, "big.toml", Some(&big));
    assert_eq!(HerdrSidebarConfig::with_default_poll(path).get(), None);
}

// Original: HerdrSidebarConfig > does not wait for a writer when the config is a FIFO
// Uses a Unix domain socket special file (non-regular inode, no subprocesses or unsafe code).
#[cfg(unix)]
#[test]
fn herdr_sidebar_config_does_not_block_on_non_regular_special_file() {
    use std::os::unix::net::UnixListener;
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("special.sock");
    let _listener = UnixListener::bind(&path).expect("bind unix socket");
    assert_eq!(read_herdr_config(&path), None);
    assert_eq!(HerdrSidebarConfig::with_default_poll(&path).get(), None);
}

// Original: the machine events > say herdr's agent rows when a browser connects, and again when they change
#[test]
fn machine_events_herdr_sidebar_initial_and_change_notifications() {
    let dir = TempDir::new().expect("tempdir");
    let path = config_file(
        &dir,
        "events-1.toml",
        Some("[ui.sidebar.agents]\nrows = [[\"$quota\"]]"),
    );
    let config = HerdrSidebarConfig::new(&path, 10);
    let (tx, rx) = mpsc::channel();
    let initial = config.get();
    assert_eq!(
        initial,
        Some(AgentRowTokens {
            rows: Some(vec![PaneTokenSpec {
                name: "quota".to_string(),
                rules: None,
            }]),
            by_agent: IndexMap::new(),
        })
    );
    let sub = config.subscribe(move |layout| {
        let _ = tx.send(layout);
    });
    fs::write(
        &path,
        "[ui.sidebar.agents]\nrows = [[\"$quota\", \"$progress\"]]",
    )
    .expect("update config");
    let updated = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("received update");
    assert_eq!(
        updated,
        Some(AgentRowTokens {
            rows: Some(vec![
                PaneTokenSpec {
                    name: "quota".to_string(),
                    rules: None,
                },
                PaneTokenSpec {
                    name: "progress".to_string(),
                    rules: None,
                },
            ]),
            by_agent: IndexMap::new(),
        })
    );
    sub.unsubscribe();
}

// Original: the machine events > tell a PC's relayed snapshot without the token values the rows hide, as the roster (#2160)
#[test]
fn machine_events_relayed_snapshot_strips_hidden_tokens_without_mutating_source() {
    let dir = TempDir::new().expect("tempdir");
    let path = config_file(
        &dir,
        "events-2.toml",
        Some(
            r#"[ui.sidebar.agents]
rows = [[{ token = "$quota", rules = [{ starts_with = "off", hide = true }] }, "$eta"]]"#,
        ),
    );
    let config = HerdrSidebarConfig::new(&path, 10);
    let layout = config.get();
    let snapshot = machine_with(
        vec![pane(
            "w1:p1",
            Some("claude"),
            Some(json!({ "quota": "off · private", "eta": "soon" })),
        )],
        vec![],
    )
    .snapshot
    .expect("snapshot");
    let relayed = snapshot_without_hidden_tokens(layout.as_ref(), &snapshot);
    assert_eq!(
        relayed.panes[0].tokens,
        Some(make_tokens(json!({ "eta": "soon" })))
    );
    let serialized = serde_json::to_string(&relayed).expect("json");
    assert!(!serialized.contains("off · private"));
    assert_eq!(
        snapshot.panes[0].tokens,
        Some(make_tokens(
            json!({ "quota": "off · private", "eta": "soon" })
        ))
    );
}

// Original: the machine events > never let a browser draw a value the rules hide, streamed, polled or after a reconnect, nor tell it their operands
#[test]
fn machine_events_never_draws_hidden_values_or_leaks_operands() {
    let dir = TempDir::new().expect("tempdir");
    let path = config_file(
        &dir,
        "events-3.toml",
        Some(
            r#"[ui.sidebar.agents]
rows = [[{ token = "$quota", rules = [{ equals = "private-literal", hide = true }, { starts_with = "off", hide = true }] }, { token = "$eta", rules = [{ equals = "soon", hide = true }] }, "$eta"]]"#,
        ),
    );
    let config = HerdrSidebarConfig::new(&path, 10);
    let mut rows: Option<AgentRowTokens> = None;
    let mut held: Vec<Machine>;
    let mut wire_log = String::new();

    let drawn = |rows: Option<&AgentRowTokens>, held: &[Machine]| -> Vec<String> {
        let tokens = held
            .first()
            .and_then(|m| m.snapshot.as_ref())
            .and_then(|s| s.panes.first())
            .and_then(|p| p.tokens.as_ref());
        pane_token_values(rows, Some("claude"), tokens)
    };

    let make_machine = |tokens: Value| -> Vec<Machine> {
        vec![machine_with(
            vec![pane("w1:p1", Some("claude"), Some(tokens))],
            vec![],
        )]
    };

    // Poll before stream
    let m1 = make_machine(json!({ "quota": "off · Z", "eta": "soon" }));
    let layout = config.get();
    held = without_hidden_tokens(layout.as_ref(), &m1);
    wire_log.push_str(&serde_json::to_string(&held).expect("json"));
    assert_eq!(drawn(rows.as_ref(), &held), vec!["soon"]);

    // First stream open with visible quota
    let m2 = make_machine(json!({ "quota": "5h 95%", "eta": "later" }));
    held = without_hidden_tokens(layout.as_ref(), &m2);
    let rep2 = reported_token_values(&held);
    rows = decided_row_tokens(layout.as_ref(), &[&rep2]);
    wire_log.push_str(&serde_json::to_string(&rows).expect("json"));
    wire_log.push_str(&serde_json::to_string(&held).expect("json"));
    assert_eq!(drawn(rows.as_ref(), &held), vec!["5h 95%", "later"]);

    // Hidden value reported -> stripped from roster, eta still drawn at second place
    let m3 = make_machine(json!({ "quota": "off · A", "eta": "soon" }));
    held = without_hidden_tokens(layout.as_ref(), &m3);
    wire_log.push_str(&serde_json::to_string(&held).expect("json"));
    assert_eq!(drawn(rows.as_ref(), &held), vec!["soon"]);

    // Config updated to hide eta containing "late"
    fs::write(
        &path,
        r#"[ui.sidebar.agents]
rows = [[{ token = "$eta", rules = [{ contains = "late", hide = true }] }, { token = "$quota", rules = [{ starts_with = "off", hide = true }] }]]"#,
    )
    .expect("update config");
    let layout2 = config.get();
    let m4 = make_machine(json!({ "quota": "5h 50%", "eta": "later" }));
    held = without_hidden_tokens(layout2.as_ref(), &m4);
    let rep4 = reported_token_values(&held);
    rows = decided_row_tokens(layout2.as_ref(), &[&rep4]);
    wire_log.push_str(&serde_json::to_string(&rows).expect("json"));
    wire_log.push_str(&serde_json::to_string(&held).expect("json"));
    assert_eq!(drawn(rows.as_ref(), &held), vec!["5h 50%"]);

    for forbidden in ["private-literal", "starts_with", "off ·"] {
        assert!(!wire_log.contains(forbidden), "leaked {forbidden}");
    }

    // Reconnect with old kept roster containing previously un-named quota "off · D"
    fs::write(&path, "[ui.sidebar.agents]\nrows = [[\"$eta\"]]").expect("write");
    let layout3 = config.get();
    let m5 = make_machine(json!({ "quota": "off · D", "eta": "soon" }));
    let kept_old_roster = without_hidden_tokens(layout3.as_ref(), &m5);

    fs::write(
        &path,
        r#"[ui.sidebar.agents]
rows = [[{ token = "$quota", rules = [{ starts_with = "off", hide = true }] }, "$eta"]]"#,
    )
    .expect("write");
    let layout4 = config.get();
    let fresh_roster = without_hidden_tokens(layout4.as_ref(), &m5);
    let rep_fresh = reported_token_values(&fresh_roster);
    let decided_reconnect = decided_row_tokens(layout4.as_ref(), &[&rep_fresh]);
    // Even if evaluated against kept_old_roster before its own roster lands, "off · D" is hidden
    assert_eq!(
        drawn(decided_reconnect.as_ref(), &kept_old_roster),
        vec!["soon"]
    );
}
