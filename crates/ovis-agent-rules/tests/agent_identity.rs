use ovis_agent_rules::agent_identity::{
    pane_agent, pane_session, reported_status, title_status, AgentSessionInfo, AgentStatus,
    LauncherInfo, PaneFacts, ProgramPlatform, SessionFacts, UntitledShown,
    OPENCODE_LAST_SEEN_SOURCE,
};

fn sv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

// Original: "takes the app the program reported, in herdr's names"
#[test]
fn takes_the_app_the_program_reported_in_herdrs_names() {
    assert_eq!(
        pane_agent(
            &PaneFacts {
                reported: Some("codex".into()),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        Some("codex".into())
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                reported: Some("claude-code".into()),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        Some("claude".into())
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                reported: Some("antigravity".into()),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        Some("agy".into())
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                reported: Some("kimi-code".into()),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        Some("kimi".into())
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                reported: Some("grok-build".into()),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        Some("grok".into())
    );
}

// Original: "prefers the report to the process in front"
#[test]
fn prefers_the_report_to_the_process_in_front() {
    assert_eq!(
        pane_agent(
            &PaneFacts {
                reported: Some("claude-code".into()),
                foreground: Some(sv(&["/usr/bin/letta"])),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        Some("claude".into())
    );
}

// Original: "names an agent that reports nothing from its process in front"
#[test]
fn names_an_agent_that_reports_nothing_from_its_process_in_front() {
    let cases: &[(&[&str], ProgramPlatform, &str)] = &[
        (
            &[
                "node",
                "/home/u/.npm-global/lib/node_modules/.bin/codex",
                "--backend",
                "local",
            ],
            ProgramPlatform::Linux,
            "codex",
        ),
        (&["grok"], ProgramPlatform::Linux, "grok"),
        (&["copilot"], ProgramPlatform::Linux, "copilot"),
        (&["devin"], ProgramPlatform::Linux, "devin"),
        (&["muse"], ProgramPlatform::Linux, "muse"),
        (
            &["/home/u/.local/bin/kimi", "chat"],
            ProgramPlatform::Macos,
            "kimi",
        ),
        (
            &[r"C:\Users\u\AppData\Roaming\npm\codex.cmd"],
            ProgramPlatform::Windows,
            "codex",
        ),
        (
            &["bun", "/opt/x/node_modules/.bin/pi"],
            ProgramPlatform::Linux,
            "pi",
        ),
        (
            &[
                "node",
                "--enable-source-maps",
                "--no-warnings",
                "/home/u/.bin/codex",
                "--backend",
                "local",
            ],
            ProgramPlatform::Linux,
            "codex",
        ),
        (
            &["python3", "-u", "/home/u/.local/bin/kimi"],
            ProgramPlatform::Linux,
            "kimi",
        ),
        (
            &[r"C:\Program Files\Claude\Claude.EXE"],
            ProgramPlatform::Windows,
            "claude",
        ),
    ];
    for &(fg, platform, expected) in cases {
        assert_eq!(
            pane_agent(
                &PaneFacts {
                    foreground: Some(sv(fg)),
                    ..Default::default()
                },
                Some(platform)
            ),
            Some(expected.to_string()),
            "failed for fg={fg:?} platform={platform:?}"
        );
    }
}

// Original: "names nothing a platform would decide when it is unknown, and no shim off Windows"
#[test]
fn names_nothing_a_platform_would_decide_when_it_is_unknown_and_no_shim_off_windows() {
    let inputs: &[&[&str]] = &[
        &["claude"],
        &["node", "/home/u/.bin/codex"],
        &["cmd"],
        &[r"C:\Users\u\codex.cmd"],
        &[r"C:\Program Files\Claude\Claude.EXE"],
    ];
    let got: Vec<Option<String>> = inputs
        .iter()
        .map(|fg| {
            pane_agent(
                &PaneFacts {
                    foreground: Some(sv(fg)),
                    ..Default::default()
                },
                None,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            Some("claude".into()),
            Some("codex".into()),
            None,
            None,
            None
        ]
    );

    let posix_got: Vec<Option<String>> = [&["cmd"][..], &["/mnt/c/Users/u/codex.cmd"][..]]
        .iter()
        .map(|fg| {
            pane_agent(
                &PaneFacts {
                    foreground: Some(sv(fg)),
                    ..Default::default()
                },
                Some(ProgramPlatform::Posix),
            )
        })
        .collect();
    assert_eq!(posix_got, vec![None, None]);
}

// Original: "splits a name at a backslash only where the platform does"
#[test]
fn splits_a_name_at_a_backslash_only_where_the_platform_does() {
    for platform in [
        ProgramPlatform::Posix,
        ProgramPlatform::Linux,
        ProgramPlatform::Macos,
    ] {
        assert_eq!(
            pane_agent(
                &PaneFacts {
                    foreground: Some(sv(&[r"/home/u/a\claude"])),
                    ..Default::default()
                },
                Some(platform)
            ),
            None
        );
    }
    assert_eq!(
        pane_agent(
            &PaneFacts {
                foreground: Some(sv(&[r"/home/u/a\claude"])),
                ..Default::default()
            },
            Some(ProgramPlatform::Windows)
        ),
        Some("claude".into())
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                foreground: Some(sv(&[r"/home/u/a\claude"])),
                ..Default::default()
            },
            None
        ),
        None
    );
}

// Original: "names a terminal from its start only while that same process is still in front"
#[test]
fn names_a_terminal_from_its_start_only_while_that_same_process_is_still_in_front() {
    assert_eq!(
        pane_agent(
            &PaneFacts {
                foreground_pid: Some(7),
                launcher: Some(LauncherInfo {
                    argv: sv(&["node", "/home/u/.bin/codex"]),
                    pid: Some(7),
                }),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        Some("codex".into())
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                foreground: Some(vec![]),
                foreground_pid: Some(7),
                launcher: Some(LauncherInfo {
                    argv: sv(&[r"C:\Users\u\codex.cmd"]),
                    pid: Some(7),
                }),
                ..Default::default()
            },
            Some(ProgramPlatform::Windows)
        ),
        Some("codex".into())
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                foreground: Some(sv(&["bash"])),
                foreground_pid: Some(7),
                launcher: Some(LauncherInfo {
                    argv: sv(&["claude"]),
                    pid: Some(7),
                }),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        None
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                foreground: Some(sv(&["cmd.exe"])),
                foreground_pid: Some(7),
                launcher: Some(LauncherInfo {
                    argv: sv(&[r"C:\Users\u\letta.cmd"]),
                    pid: Some(7),
                }),
                ..Default::default()
            },
            Some(ProgramPlatform::Windows)
        ),
        None
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                foreground: Some(sv(&["codex"])),
                foreground_pid: Some(9),
                launcher: Some(LauncherInfo {
                    argv: sv(&["claude"]),
                    pid: Some(7),
                }),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        Some("codex".into())
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                foreground: Some(sv(&["bash"])),
                foreground_pid: Some(9),
                launcher: Some(LauncherInfo {
                    argv: sv(&["claude"]),
                    pid: Some(7),
                }),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        None
    );
    for facts in [
        PaneFacts {
            launcher: Some(LauncherInfo {
                argv: sv(&["claude"]),
                pid: Some(7),
            }),
            ..Default::default()
        },
        PaneFacts {
            launcher: Some(LauncherInfo {
                argv: sv(&["claude"]),
                pid: Some(7),
            }),
            foreground: None,
            foreground_pid: None,
            ..Default::default()
        },
        PaneFacts {
            launcher: Some(LauncherInfo {
                argv: sv(&["claude"]),
                pid: None,
            }),
            foreground_pid: Some(7),
            ..Default::default()
        },
        PaneFacts {
            launcher: Some(LauncherInfo {
                argv: sv(&["bash"]),
                pid: Some(7),
            }),
            foreground_pid: Some(7),
            ..Default::default()
        },
    ] {
        assert_eq!(pane_agent(&facts, Some(ProgramPlatform::Linux)), None);
    }
}

// Original: "names none for a shell, an unknown program, or a program merely given an agent's name"
#[test]
fn names_none_for_a_shell_unknown_program_or_program_merely_given_an_agents_name() {
    let cases: &[&[&str]] = &[
        &["bash"],
        &["-zsh"],
        &["vim", "letta"],
        &["sh", "-c", "letta"],
        &["node", "/srv/app/server.js"],
        &["python3", "-m", "letta"],
        &["node", "-e", "letta"],
        &["node", "--", "-letta"],
        &["node", "/srv/project/pi.js"],
        &["bun", "letta.ts"],
        &["/opt/x/letta.cmd"],
        &[],
    ];
    for &fg in cases {
        assert_eq!(
            pane_agent(
                &PaneFacts {
                    foreground: Some(sv(fg)),
                    ..Default::default()
                },
                Some(ProgramPlatform::Linux)
            ),
            None
        );
    }
    assert_eq!(
        pane_agent(&PaneFacts::default(), Some(ProgramPlatform::Linux)),
        None
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                reported: Some(String::new()),
                foreground: None,
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        None
    );
}

// Original: "takes OpenCode's session as the one it named that alone carries the terminal's title"
#[test]
fn takes_opencodes_session_as_the_one_it_named_that_alone_carries_the_terminals_title() {
    assert_eq!(
        pane_session(
            Some("opencode"),
            &SessionFacts {
                named: Some(sv(&["ses_a", "ses_b"])),
                titled: Some(sv(&["ses_b"])),
                ..Default::default()
            }
        ),
        Some(AgentSessionInfo {
            agent: "opencode".into(),
            source: "herdr:opencode".into(),
            kind: "id".into(),
            value: "ses_b".into(),
        })
    );
    assert_eq!(
        pane_session(
            Some("opencode"),
            &SessionFacts {
                named: Some(sv(&["ses_a", "ses_b"])),
                titled: Some(sv(&["ses_a", "ses_b"])),
                ..Default::default()
            }
        ),
        None
    );
    assert_eq!(
        pane_session(
            Some("opencode"),
            &SessionFacts {
                named: Some(sv(&["ses_a"])),
                titled: Some(sv(&["ses_c"])),
                ..Default::default()
            }
        ),
        None
    );
    assert_eq!(
        pane_session(
            Some("opencode"),
            &SessionFacts {
                named: Some(sv(&["ses_a"])),
                ..Default::default()
            }
        ),
        None
    );
    assert_eq!(
        pane_session(
            Some("claude"),
            &SessionFacts {
                named: Some(sv(&["ses_a"])),
                titled: Some(sv(&["ses_a"])),
                ..Default::default()
            }
        ),
        None
    );

    let shown = |items: &[(&str, bool)]| -> Vec<UntitledShown> {
        items
            .iter()
            .map(|&(id, untitled)| UntitledShown {
                id: id.into(),
                untitled,
            })
            .collect()
    };
    let both = shown(&[("ses_a", true), ("ses_b", true)]);
    let last_seen = Some(AgentSessionInfo {
        agent: "opencode".into(),
        source: OPENCODE_LAST_SEEN_SOURCE.into(),
        kind: "id".into(),
        value: "ses_b".into(),
    });
    assert_eq!(
        pane_session(
            Some("opencode"),
            &SessionFacts {
                named: Some(sv(&["ses_a", "ses_b"])),
                untitled_shown: Some(both.clone()),
                pending: Some(sv(&["ses_b"])),
                ..Default::default()
            }
        ),
        last_seen
    );
    assert_eq!(
        pane_session(
            Some("opencode"),
            &SessionFacts {
                named: Some(sv(&["ses_a", "ses_b"])),
                untitled_shown: Some(both.clone()),
                ..Default::default()
            }
        ),
        last_seen
    );
    assert_eq!(
        pane_session(
            Some("opencode"),
            &SessionFacts {
                named: Some(sv(&["ses_a", "ses_b"])),
                untitled_shown: Some(both),
                pending: Some(sv(&["ses_a", "ses_b"])),
                ..Default::default()
            }
        ),
        None
    );
    assert_eq!(
        pane_session(
            Some("opencode"),
            &SessionFacts {
                named: Some(sv(&["ses_a", "ses_b"])),
                untitled_shown: Some(shown(&[("ses_a", true), ("ses_b", false)])),
                ..Default::default()
            }
        ),
        None
    );
    assert_eq!(
        pane_session(
            Some("opencode"),
            &SessionFacts {
                named: Some(sv(&["ses_a"])),
                untitled_shown: Some(vec![]),
                ..Default::default()
            }
        ),
        None
    );
    assert_eq!(
        pane_session(
            Some("claude"),
            &SessionFacts {
                named: Some(sv(&["ses_a"])),
                untitled_shown: Some(shown(&[("ses_a", true)])),
                ..Default::default()
            }
        ),
        None
    );
}

// Original: "reads a reported status in herdr's words, an error or an unknown word as none"
#[test]
fn reads_a_reported_status_in_herdrs_words_an_error_or_unknown_word_as_none() {
    let inputs = [
        Some("working"),
        Some("blocked"),
        Some("idle"),
        Some("done"),
        Some("error"),
        Some("thinking"),
        Some(""),
        None,
    ];
    let got: Vec<AgentStatus> = inputs.into_iter().map(reported_status).collect();
    assert_eq!(
        got,
        vec![
            AgentStatus::Working,
            AgentStatus::Blocked,
            AgentStatus::Idle,
            AgentStatus::Done,
            AgentStatus::Unknown,
            AgentStatus::Unknown,
            AgentStatus::Unknown,
            AgentStatus::Unknown,
        ]
    );
}

#[test]
fn title_status_returns_none_for_9_engine_set() {
    assert_eq!(title_status(Some("claude"), Some("⠋ Claude Code")), None);
    assert_eq!(title_status(Some("codex"), Some("⠋ Codex")), None);
}

// Original: "does not take a binary whose name proves nothing on that platform"
#[test]
fn does_not_take_a_binary_whose_name_proves_nothing_on_that_platform() {
    assert_eq!(
        pane_agent(
            &PaneFacts {
                foreground: Some(sv(&[r"C:\Windows\System32\cmd.exe"])),
                ..Default::default()
            },
            Some(ProgramPlatform::Windows)
        ),
        None
    );
    assert_eq!(
        pane_agent(
            &PaneFacts {
                foreground: Some(sv(&["cmd"])),
                ..Default::default()
            },
            Some(ProgramPlatform::Linux)
        ),
        None
    );
}
