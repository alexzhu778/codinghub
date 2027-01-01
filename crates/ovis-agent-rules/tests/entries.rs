use ovis_agent_rules::entries::{
    assets_root, bun_env, entries_table, entry_command, is_compiled_path, launcher_action,
    project_safe_command, resolve_entry_invocation, server_root, unknown_serve_argument,
    usage_line, EntryDispatch, EntryName, LauncherAction,
};

fn sv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

// Original: "starts each entry from its own file when run from source"
#[test]
fn starts_each_entry_from_its_own_file_when_run_from_source() {
    assert!(!is_compiled_path("/repo/ovis/server/entries.ts"));
    let root = server_root(false, "/usr/local/bin/bun", "/repo/ovis/server");
    assert_eq!(root, "/repo/ovis");
    let table = entries_table();
    for &name in EntryName::ALL {
        let [runtime, file] = entry_command(name, "/usr/local/bin/bun", &root, false);
        assert_eq!(runtime, "/usr/local/bin/bun");
        assert_eq!(file, format!("/repo/ovis/{}", table[name.as_str()]));
    }
    assert_eq!(
        entry_command(EntryName::Serve, "/usr/local/bin/bun", "/elsewhere", false)[1],
        "/elsewhere/server/index.ts"
    );
}

// Original: "refuses an unknown entry with exit 2, naming every entry"
#[test]
fn refuses_an_unknown_entry_with_exit_2_naming_every_entry() {
    match resolve_entry_invocation(&sv(&["nosuch"])) {
        EntryDispatch::Exit { code, stderr, .. } => {
            assert_eq!(code, 2);
            for &name in EntryName::ALL {
                assert!(stderr.contains(name.as_str()));
            }
        }
        other => panic!("expected Exit, got {other:?}"),
    }
    match resolve_entry_invocation(&[]) {
        EntryDispatch::Exit { code, .. } => assert_eq!(code, 2),
        other => panic!("expected Exit, got {other:?}"),
    }
}

// Original: "prints the usage for -h or --help instead of running the entry, so serve exits without listening"
#[test]
fn prints_the_usage_for_help_instead_of_running_the_entry() {
    for args in [
        sv(&["serve", "--help"]),
        sv(&["serve", "-h"]),
        sv(&["serve", "--desktop-owner-fd", "3", "--help"]),
        sv(&["machine", "--help"]),
    ] {
        match resolve_entry_invocation(&args) {
            EntryDispatch::Exit {
                code,
                stdout,
                stderr,
            } => {
                assert_eq!(code, 0, "args={args:?}");
                assert!(stdout.contains("usage: ovis-server <"));
                assert!(stderr.is_empty());
            }
            other => panic!("expected Exit for {args:?}, got {other:?}"),
        }
    }
}

// Original: "leaves -h and --help to the entries that answer them with their own usage"
#[test]
fn leaves_help_to_the_entries_that_answer_them_with_their_own_usage() {
    for help in ["--help", "-h"] {
        assert_eq!(
            resolve_entry_invocation(&sv(&["remote", help])),
            EntryDispatch::Run {
                entry: EntryName::Remote,
                args: sv(&[help]),
            }
        );
    }
}

// Original: "hands askpass a prompt of -h or --help as the prompt, not as a request for the usage"
#[test]
fn hands_askpass_a_prompt_of_help_as_the_prompt_not_usage() {
    for prompt in ["--help", "-h"] {
        assert_eq!(
            resolve_entry_invocation(&sv(&["askpass", prompt])),
            EntryDispatch::Run {
                entry: EntryName::Askpass,
                args: sv(&[prompt]),
            }
        );
    }
}

// Original: "refuses an argument serve does not take, before it starts"
#[test]
fn refuses_an_argument_serve_does_not_take_before_it_starts() {
    assert_eq!(
        unknown_serve_argument(&sv(&["--desktop-owner-fd", "3"])),
        None
    );
    assert_eq!(unknown_serve_argument(&sv(&["--desktop-owner-fd=3"])), None);
    assert_eq!(
        unknown_serve_argument(&sv(&["--port", "8080"])),
        Some("--port")
    );
    match resolve_entry_invocation(&sv(&["serve", "--port", "8080"])) {
        EntryDispatch::Exit {
            code,
            stdout,
            stderr,
        } => {
            assert_eq!(code, 2);
            assert!(stderr.contains("ovis-server serve: unknown argument --port"));
            assert!(stderr.contains("usage: ovis-server <"));
            assert!(stdout.is_empty());
        }
        other => panic!("expected Exit, got {other:?}"),
    }
}

// Original: "runs the named entry, which refuses a machine start nothing asked for"
#[test]
fn runs_the_named_entry_machine() {
    assert_eq!(
        resolve_entry_invocation(&sv(&["machine"])),
        EntryDispatch::Run {
            entry: EntryName::Machine,
            args: vec![],
        }
    );
}

// Original: "keeps the supervisor's own code to what it runs: no other entry's"
#[test]
fn keeps_the_supervisors_own_code_entry_table_distinct_from_other_entries() {
    let table = entries_table();
    assert_eq!(table.get("supervisor"), Some(&"server/supervisor.ts"));
    assert_ne!(table.get("supervisor"), table.get("serve"));
    assert_ne!(table.get("supervisor"), table.get("managed"));
    assert_ne!(table.get("supervisor"), table.get("remote"));
    assert_ne!(table.get("supervisor"), table.get("plugin"));
}

// Original: "starts each entry by its name in the compiled binary, never by a file"
#[test]
fn starts_each_entry_by_its_name_in_the_compiled_binary_never_by_a_file() {
    assert!(is_compiled_path("/$bunfs/root/server/entries.ts"));
    assert!(is_compiled_path(r"B:\~BUN\root\server\entries.ts"));
    assert_eq!(
        bun_env(true).get("BUN_BE_BUN").map(String::as_str),
        Some("1")
    );
    assert!(bun_env(false).is_empty());
    for &name in EntryName::ALL {
        assert_eq!(
            entry_command(name, "/opt/ovis-server", "/elsewhere", true),
            ["/opt/ovis-server".to_string(), name.as_str().to_string()]
        );
    }
}

// Original: "serves every entry the installers, bundles and Windows task name"
#[test]
fn serves_every_entry_the_installers_bundles_and_windows_task_name() {
    let mut keys: Vec<&str> = entries_table().keys().copied().collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "agent-mcp",
            "approval-hook",
            "askpass",
            "browser-cdp",
            "launch-plan",
            "machine",
            "managed",
            "plugin",
            "remote",
            "serve",
            "supervisor",
            "tui",
            "windows-launch",
        ]
    );
}

// Original: "roots the server in its checkout from source and in the binary's folder when compiled"
#[test]
fn roots_the_server_in_its_checkout_from_source_and_in_the_binarys_folder_when_compiled() {
    assert_eq!(
        server_root(false, "/usr/local/bin/bun", "/repo/ovis/server"),
        "/repo/ovis"
    );
    assert_eq!(
        server_root(true, "/opt/ovis/ovis-server", "/$bunfs/root/server"),
        "/opt/ovis"
    );
    assert_eq!(assets_root(None, "/server"), "/server");
    assert_eq!(assets_root(Some("/assets"), "/server"), "/assets");
    assert_eq!(assets_root(Some(""), "/server"), "/server");
}

// Original: "serves dist/ from OVIS_ASSETS when it is set"
#[test]
fn serves_dist_from_ovis_assets_when_it_is_set() {
    assert_eq!(
        assets_root(Some("/tmp/ovis-assets"), "/opt/ovis"),
        "/tmp/ovis-assets"
    );
    assert_eq!(
        project_safe_command(EntryName::ApprovalHook, "/bin/bun", "/repo/ovis", false),
        vec![
            "/bin/bun",
            "--config=/repo/ovis/bunfig.toml",
            "--no-env-file",
            "/repo/ovis/server/approvals/relay.ts",
        ]
    );
    assert_eq!(
        project_safe_command(EntryName::ApprovalHook, "/bin/ovis", "/repo/ovis", true),
        vec!["/bin/ovis", "approval-hook"]
    );
}

// Original: "hands an entry the arguments after its name, where it reads them from source"
#[test]
fn hands_an_entry_the_arguments_after_its_name() {
    assert_eq!(
        resolve_entry_invocation(&sv(&["askpass", "Password for fixture:"])),
        EntryDispatch::Run {
            entry: EntryName::Askpass,
            args: sv(&["Password for fixture:"]),
        }
    );
}

// Original: "runs the Windows desktop launcher file the scheduled task names"
#[test]
fn runs_the_windows_desktop_launcher_file_the_scheduled_task_names() {
    assert_eq!(
        resolve_entry_invocation(&sv(&["windows-launch", "/tmp/start.ts"])),
        EntryDispatch::Run {
            entry: EntryName::WindowsLaunch,
            args: sv(&["/tmp/start.ts"]),
        }
    );
    assert!(usage_line().contains("windows-launch"));
}

// Original: "names the Windows task's program as from source, and the launcher entry only when compiled"
#[test]
fn names_the_windows_tasks_program_as_from_source_and_launcher_entry_only_when_compiled() {
    assert_eq!(
        launcher_action("/usr/bin/bun", "/repo/ovis", false),
        LauncherAction {
            bun: "/usr/bin/bun".into(),
            prefix: None,
        }
    );
    assert_eq!(
        launcher_action("/opt/ovis-server.exe", "/repo/ovis", true),
        LauncherAction {
            bun: "/opt/ovis-server.exe".into(),
            prefix: Some("windows-launch ".into()),
        }
    );
}
