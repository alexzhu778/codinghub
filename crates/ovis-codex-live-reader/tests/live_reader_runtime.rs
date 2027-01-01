//! Layer 3 runtime discovery, executable parsing, held-file parsing, and live reader facade tests.

use indexmap::IndexMap;
use ovis_codex_live_reader::{
    AgentSessionInfo, CodexConversationMode, CodexLiveReader, CodexLiveReaderError, CodexProcess,
    CodexThreadRecord, CodexTranscriptOptions, CodexTranscriptSource, HeldRollouts,
    HeldThreadHolder, HerdrError, HerdrPane, MemoryCodexThreadStore, MockCodexLiveEnv,
    OwnServerRolloutResult, PaneProcessInfo, PaneProcessInfoProcess, ProcessHomeCache, ProcessRow,
    RolloutDescriptorProof, RuntimePlatform, ServedConversationsResult, ServedThread,
    WindowsHeldFileResult, certain_process_codex_home, codex_app_server_socket, codex_args_at,
    codex_conversation_mode, codex_open_rollout, codex_processes_of, codex_shown_rollout,
    codex_transcript_path, decoded_escapes, deep_strings, entity_form, env_entry, home_in_ps_line,
    is_codex_executable, is_codex_interpreter, is_exec_run, is_remote_codex, line_forms,
    option_value, pane_codex_home, pane_codex_home_placed, pane_codex_process,
    parse_lsof_held_rollouts, parse_proc_locks, process_codex_home, question_reply, shown_markup,
    windows_shell_codex,
};
use serde_json::json;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn make_pane(pane_id: &str, cwd: Option<&str>, agent: Option<&str>) -> HerdrPane {
    serde_json::from_value(json!({
        "pane_id": pane_id,
        "agent": agent,
        "agent_status": "idle",
        "cwd": cwd,
    }))
    .expect("valid pane json")
}

fn make_proc_info(
    pane_id: &str,
    shell_pid: Option<u64>,
    fg: Vec<(u64, &str, Option<Vec<&str>>)>,
) -> PaneProcessInfo {
    PaneProcessInfo {
        pane_id: pane_id.to_string(),
        shell_pid,
        foreground_process_group_id: fg.first().map(|(p, _, _)| *p),
        tty: None,
        foreground_processes: fg
            .into_iter()
            .map(|(pid, name, argv)| PaneProcessInfoProcess {
                pid,
                name: name.to_string(),
                argv: argv.map(|a| a.into_iter().map(String::from).collect()),
                argv0: None,
                cmdline: None,
                cwd: None,
            })
            .collect(),
    }
}

fn create_rollout(home: &Path, uuid: &str, lines: &[serde_json::Value]) -> String {
    let dir = home.join("sessions/2026/12/13");
    fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join(format!("rollout-2026-12-13T10-00-00-{uuid}.jsonl"));
    let mut content = String::new();
    content.push_str(
        &json!({
            "type": "session_meta",
            "payload": { "id": uuid, "source": "cli", "thread_source": "user" }
        })
        .to_string(),
    );
    content.push('\n');
    for line in lines {
        content.push_str(&line.to_string());
        content.push('\n');
    }
    fs::write(&path, content).expect("write rollout");
    fs::canonicalize(&path)
        .expect("canonicalize")
        .to_string_lossy()
        .into_owned()
}

#[test]
fn executable_detection_and_option_parsing() {
    assert!(is_codex_executable(&["codex"]));
    assert!(is_codex_executable(&[
        "/usr/local/bin/codex-aarch64-apple-darwin"
    ]));
    assert!(is_codex_executable(&["C:\\bin\\CODEX.EXE"]));
    assert!(is_codex_executable(&[
        "node",
        "--no-warnings",
        "/opt/codex.js",
        "resume"
    ]));
    assert_eq!(
        codex_args_at(&["node", "--no-warnings", "/opt/codex.js", "resume"]),
        Some(3)
    );
    assert!(!is_codex_executable(&["node", "--eval", "codex.js"]));
    assert!(!is_codex_executable(&[
        "node",
        "--unknown-flag",
        "codex.js"
    ]));
    assert!(!is_codex_executable(&["python3", "codex.js"]));
    assert!(is_codex_interpreter("/usr/bin/node"));
    assert!(is_codex_interpreter("bun.exe"));
    assert!(!is_codex_interpreter("/usr/bin/python3"));

    assert_eq!(
        option_value(&["codex", "--remote", "unix:///tmp/a.sock"], "--remote").as_deref(),
        Some("unix:///tmp/a.sock")
    );
    assert_eq!(
        option_value(&["codex", "--remote=unix:///tmp/b.sock"], "--remote").as_deref(),
        Some("unix:///tmp/b.sock")
    );
    assert_eq!(
        option_value(
            &["codex", "--", "--remote", "unix:///tmp/c.sock"],
            "--remote"
        ),
        None
    );

    assert_eq!(
        codex_app_server_socket(&["codex", "app-server", "--listen", "unix:///tmp/s.sock"])
            .as_deref(),
        Some("unix:///tmp/s.sock")
    );
    assert_eq!(
        codex_app_server_socket(&[
            "codex",
            "--",
            "app-server",
            "--listen",
            "unix:///tmp/s.sock"
        ]),
        None
    );

    assert_eq!(
        codex_conversation_mode::<&str>(None),
        CodexConversationMode::Unavailable
    );
    assert_eq!(
        codex_conversation_mode(Some(&["bash"][..])),
        CodexConversationMode::Rejected
    );
    assert_eq!(
        codex_conversation_mode(Some(&["codex"][..])),
        CodexConversationMode::Local
    );
    assert_eq!(
        codex_conversation_mode(Some(&["codex", "--remote=unix:///tmp/x"][..])),
        CodexConversationMode::Remote
    );
    assert!(is_remote_codex(&["codex", "--remote", "unix:///x"]));
    assert!(!is_remote_codex(&["codex", "--", "--remote", "unix:///x"]));
    assert!(is_exec_run(&["codex", "exec", "hi"]));
    assert!(is_exec_run(&["codex", "e", "hi"]));
    assert!(!is_exec_run(&["codex", "resume", "abc"]));
    assert_eq!(
        env_entry(&["FOO=1", "CODEX_HOME=/tmp/h", "EMPTY="], "CODEX_HOME").as_deref(),
        Some("/tmp/h")
    );
    assert_eq!(env_entry(&["EMPTY="], "EMPTY"), None);
}

#[test]
fn process_home_and_pane_home_resolution_with_ttl_cache() {
    let dir = tempdir().expect("tempdir");
    let custom_home = dir.path().join("custom-codex");
    let default_home = dir.path().join("default-codex");
    fs::create_dir_all(&custom_home).expect("mkdir");
    fs::create_dir_all(&default_home).expect("mkdir");

    let custom_str = custom_home.to_string_lossy().into_owned();
    let default_str = default_home.to_string_lossy().into_owned();

    let mut env = MockCodexLiveEnv::new(&default_str);
    env.linux_environs
        .insert(42, vec![format!("CODEX_HOME={custom_str}")]);
    let pane = make_pane("p1", Some("/repo"), Some("codex"));
    env.register_codex_pane(
        pane,
        Some(make_proc_info(
            "p1",
            Some(10),
            vec![(42, "codex", Some(vec!["codex"]))],
        )),
    );

    let mut cache = ProcessHomeCache::new();
    let placed = pane_codex_home_placed(&env, &mut cache, "p1", None, None);
    assert_eq!(placed.home, custom_str);
    assert!(placed.placed);
    assert_eq!(pane_codex_home(&env, &mut cache, "p1", None), custom_str);

    let explicit = pane_codex_home_placed(&env, &mut cache, "p1", Some("/explicit/home"), None);
    assert_eq!(explicit.home, "/explicit/home");
    assert!(explicit.placed);

    env.linux_environs.shift_remove(&42);
    env.now_ms += 10_000;
    assert_eq!(
        process_codex_home(&env, &mut cache, 42, &["codex".into()]).as_deref(),
        Some(custom_str.as_str())
    );

    env.now_ms += 25_000;
    assert_eq!(
        process_codex_home(&env, &mut cache, 42, &["codex".into()]),
        None
    );

    let empty_placed = pane_codex_home_placed(&env, &mut cache, "unknown", None, None);
    assert_eq!(empty_placed.home, default_str);
    assert!(!empty_placed.placed);
}

#[test]
fn certain_process_codex_home_on_linux_and_darwin() {
    let dir = tempdir().expect("tempdir");
    let home_dir = dir.path().join("home-a");
    fs::create_dir_all(&home_dir).expect("mkdir");
    let home_str = home_dir.to_string_lossy().into_owned();

    let mut env = MockCodexLiveEnv::new(&home_str);
    env.platform = RuntimePlatform::Linux;
    env.linux_environs
        .insert(10, vec!["CODEX_HOME=".into(), format!("HOME={home_str}")]);
    assert_eq!(
        certain_process_codex_home(&env, 10, &["codex".into()]).as_deref(),
        Some(home_dir.join(".codex").to_string_lossy().as_ref())
    );

    env.platform = RuntimePlatform::Darwin;
    env.ps_lines.insert(
        20,
        format!("codex --model gpt-5 HOME={home_str} CODEX_HOME={home_str} TERM=xterm"),
    );
    assert_eq!(
        certain_process_codex_home(&env, 20, &["codex".into()]).as_deref(),
        Some(home_str.as_str())
    );
    assert_eq!(
        certain_process_codex_home(&env, 20, &["codex".into(), "HOME=/fake".into()]),
        None
    );
    assert_eq!(
        home_in_ps_line("cmd HOME=/first HOME=/second with space TERM=xterm").as_deref(),
        Some("/second with space")
    );
}

#[test]
fn windows_shell_codex_and_codex_processes_of_platforms() {
    let rows = vec![
        ProcessRow {
            pid: 100,
            parent: 1,
            path: Some("C:\\Windows\\System32\\pwsh.exe".into()),
            command_line: Some("pwsh.exe".into()),
            started: Some(1000),
        },
        ProcessRow {
            pid: 200,
            parent: 100,
            path: Some("C:\\bin\\codex.exe".into()),
            command_line: Some("C:\\bin\\codex.exe --model gpt-5".into()),
            started: Some(2000),
        },
        ProcessRow {
            pid: 201,
            parent: 100,
            path: Some("C:\\bin\\git.exe".into()),
            command_line: Some("git status".into()),
            started: Some(2100),
        },
    ];
    let found = windows_shell_codex(100, &rows).expect("some");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].pid, 200);
    assert_eq!(windows_shell_codex(100, &[]), None);

    let mut env = MockCodexLiveEnv::new("/tmp/home");
    env.platform = RuntimePlatform::Win32;
    env.process_table = rows;
    let pane = make_pane("wp1", Some("C:\\repo"), Some("codex"));
    env.register_codex_pane(
        pane,
        Some(make_proc_info(
            "wp1",
            Some(100),
            vec![(100, "pwsh.exe", Some(vec!["pwsh.exe"]))],
        )),
    );
    let res = codex_processes_of(&env, "wp1", None);
    assert_eq!(res.list.len(), 1);
    assert_eq!(res.list[0].pid, 200);
    assert_eq!(res.key, "200");
    assert_eq!(
        pane_codex_process(&env, "wp1", None).map(|p| p.pid),
        Some(200)
    );

    env.platform = RuntimePlatform::Linux;
    env.linux_cmdlines
        .insert(300, vec!["/usr/bin/codex".into(), "resume".into()]);
    let lp = make_pane("lp1", Some("/repo"), Some("codex"));
    env.register_codex_pane(
        lp,
        Some(make_proc_info("lp1", Some(10), vec![(300, "codex", None)])),
    );
    let lres = codex_processes_of(&env, "lp1", None);
    assert_eq!(lres.key, "300");
    assert_eq!(lres.list.len(), 1);
}

#[test]
fn parse_lsof_and_proc_locks_helpers() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path();
    let r1 = create_rollout(home, "01a0c7a1-56d9-7e20-9f08-f7a2d973bc01", &[]);
    let r2 = create_rollout(home, "01a0c7a1-56d9-7e20-9f08-f7a2d973bc02", &[]);
    let lsof_text = format!(
        "p1234\nf5\nD0x10\ni999\nn{r1}\nf6\nD0x10\ni888\nn{r2}\nf7\nD0x10\ni889\nn{r2}\nftxt\nD0x10\ni777\nn{r1}\n"
    );
    let parsed = parse_lsof_held_rollouts(&lsof_text, &home.to_string_lossy());
    assert!(parsed.complete);
    assert_eq!(parsed.open.len(), 2);
    assert_eq!(parsed.held.get(&r1).map(String::as_str), Some("16:999"));
    assert!(!parsed.held.contains_key(&r2));

    let locks_table = "1: FLOCK  ADVISORY  WRITE 555 00:20:12345 0 EOF\n2: FLOCK  ADVISORY  READ 555 00:20:99999 0 EOF\n3: FLOCK  ADVISORY  WRITE 777 00:20:54321 0 EOF\n";
    let inos = parse_proc_locks(locks_table, 555);
    assert!(inos.contains("12345"));
    assert!(!inos.contains("99999"));
    assert!(!inos.contains("54321"));
}

#[test]
fn codex_shown_open_and_transcript_path_served_held_inferred() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path();
    let home_str = home.to_string_lossy().into_owned();
    let uuid1 = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc01";
    let answer = "The implementation preserves request metadata and trace identifiers while masking sensitive values before recording responses cleanly.";
    let r1 = create_rollout(
        home,
        uuid1,
        &[json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{ "type": "output_text", "text": answer }]
            }
        })],
    );

    let mut env = MockCodexLiveEnv::new(&home_str);
    let pane = make_pane("p1", Some("/repo"), Some("codex"));
    env.register_codex_pane(
        pane,
        Some(make_proc_info(
            "p1",
            Some(10),
            vec![(200, "codex", Some(vec!["codex"]))],
        )),
    );

    env.served.insert(
        "p1".into(),
        ServedConversationsResult::Threads(vec![ServedThread {
            thread_id: uuid1.into(),
            path: Some(r1.clone()),
            running: false,
        }]),
    );
    let mut reader = CodexLiveReader::new();
    let mut proofs = IndexMap::new();
    assert_eq!(
        codex_shown_rollout(&mut reader, &env, "p1", Some(&home_str))
            .expect("shown")
            .as_deref(),
        Some(r1.as_str())
    );
    let res = codex_transcript_path(
        &mut reader,
        &env,
        "p1",
        "/repo",
        Some(&home_str),
        CodexTranscriptOptions::default(),
        Some(&mut proofs),
    )
    .expect("resolve")
    .expect("some");
    assert_eq!(res.path, r1);
    assert_eq!(res.how, CodexTranscriptSource::Served);
    assert!(proofs.contains_key(&r1));

    env.served.clear();
    let mut held_map = IndexMap::new();
    held_map.insert(r1.clone(), "1:42".into());
    env.held_rollouts.insert(
        "200".into(),
        HeldRollouts {
            open: vec![r1.clone()],
            held: held_map,
            complete: true,
        },
    );
    let mut proofs2 = IndexMap::new();
    let res_held = reader
        .codex_transcript_path(
            &env,
            "p1",
            "/repo",
            Some(&home_str),
            CodexTranscriptOptions::default(),
            Some(&mut proofs2),
        )
        .expect("resolve")
        .expect("some");
    assert_eq!(res_held.path, r1);
    assert_eq!(res_held.how, CodexTranscriptSource::Held);
    assert_eq!(proofs2.get(&r1).map(String::as_str), Some("1:42"));

    env.held_rollouts.clear();
    let mut store = MemoryCodexThreadStore::new();
    store.insert(CodexThreadRecord {
        id: uuid1.into(),
        rollout_path: r1.clone(),
        cwd: "/repo".into(),
        updated_at: 1_700_000_000,
        created_at: 1_700_000_000,
        created_at_ms: Some(1_700_000_000_000),
        archived: false,
        agent_role: None,
        source: Some("cli".into()),
        first_user_message: Some("Explain the policy".into()),
        name: None,
        title: None,
    });
    env.insert_store(&home_str, store);
    env.screens.insert(
        "p1".into(),
        format!("› Explain the policy\n\n• {answer}\n\n› Ask Codex to do anything\n"),
    );

    let res_inferred = reader
        .codex_transcript_path(
            &env,
            "p1",
            "/repo",
            Some(&home_str),
            CodexTranscriptOptions::default(),
            None,
        )
        .expect("resolve")
        .expect("some");
    assert_eq!(res_inferred.path, r1);
    assert_eq!(res_inferred.how, CodexTranscriptSource::Inferred);

    // Without held or served files, codex_open_rollout returns None (it only reports open/held rollouts).
    assert_eq!(
        codex_open_rollout(&mut reader, &env, "p1", Some("/repo"), Some(&home_str)).expect("open"),
        None
    );
    // Re-attaching a held rollout makes codex_open_rollout return it.
    let mut held_map2 = IndexMap::new();
    held_map2.insert(r1.clone(), "1:42".into());
    env.held_rollouts.insert(
        "200".into(),
        HeldRollouts {
            open: vec![r1.clone()],
            held: held_map2,
            complete: true,
        },
    );
    assert_eq!(
        codex_open_rollout(&mut reader, &env, "p1", Some("/repo"), Some(&home_str))
            .expect("open")
            .as_deref(),
        Some(r1.as_str())
    );
}

#[test]
fn tmux_and_own_server_and_windows_held_file_paths() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path();
    let home_str = home.to_string_lossy().into_owned();
    let uuid = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc09";
    let r1 = create_rollout(home, uuid, &[]);

    let mut env = MockCodexLiveEnv::new(&home_str);
    let pane = make_pane("tp1", Some("/repo"), Some("codex"));
    env.register_codex_pane(pane, Some(make_proc_info("tp1", Some(10), vec![])));
    env.tmux_attached.insert(
        "tp1".into(),
        Some(CodexProcess {
            pid: 900,
            argv: Some(vec!["codex".into()]),
            argv_state: Some(CodexConversationMode::Local),
            identity: Some("900:born1".into()),
        }),
    );
    let mut held_map = IndexMap::new();
    held_map.insert(r1.clone(), "2:99".into());
    env.held_rollouts.insert(
        "900".into(),
        HeldRollouts {
            open: vec![r1.clone()],
            held: held_map,
            complete: true,
        },
    );

    let mut reader = CodexLiveReader::new();
    assert_eq!(
        reader
            .codex_shown_rollout(&env, "tp1", Some(&home_str))
            .expect("shown"),
        None
    );
    let res = reader
        .codex_transcript_path(
            &env,
            "tp1",
            "/repo",
            Some(&home_str),
            CodexTranscriptOptions::default(),
            None,
        )
        .expect("resolve")
        .expect("some");
    assert_eq!(res.path, r1);
    assert_eq!(res.how, CodexTranscriptSource::Held);

    let mut env2 = MockCodexLiveEnv::new(&home_str);
    let pane2 = make_pane("sp1", Some("/repo"), Some("codex"));
    env2.register_codex_pane(
        pane2,
        Some(make_proc_info(
            "sp1",
            Some(10),
            vec![(
                500,
                "codex",
                Some(vec!["codex", "--remote", "unix:///tmp/s.sock"]),
            )],
        )),
    );
    env2.own_server_rollouts.insert(
        "500".into(),
        OwnServerRolloutResult::Proven(RolloutDescriptorProof {
            path: r1.clone(),
            identity: "3:77".into(),
            server: Some("501:b:peer".into()),
        }),
    );
    let res2 = reader
        .codex_transcript_path(
            &env2,
            "sp1",
            "/repo",
            Some(&home_str),
            CodexTranscriptOptions::default(),
            None,
        )
        .expect("resolve")
        .expect("some");
    assert_eq!(res2.how, CodexTranscriptSource::Held);

    let mut env3 = MockCodexLiveEnv::new(&home_str);
    env3.platform = RuntimePlatform::Win32;
    let pane3 = make_pane("wp1", Some("/repo"), Some("codex"));
    env3.register_codex_pane(
        pane3,
        Some(make_proc_info(
            "wp1",
            Some(10),
            vec![(600, "codex.exe", Some(vec!["codex.exe"]))],
        )),
    );
    env3.windows_held_files.insert(
        "wp1".into(),
        WindowsHeldFileResult {
            name: r1.clone(),
            id: "win:1:2".into(),
        },
    );
    let res3 = reader
        .codex_transcript_path(
            &env3,
            "wp1",
            "/repo",
            Some(&home_str),
            CodexTranscriptOptions::default(),
            None,
        )
        .expect("resolve")
        .expect("some");
    assert_eq!(res3.how, CodexTranscriptSource::Held);
}

#[test]
fn loaded_conversation_fallback_and_incremental_reader() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path();
    let home_str = home.to_string_lossy().into_owned();
    let uuid = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc55";
    let answer = "Picker-resumed conversation from another folder with enough unique alphanumeric letters to exceed sixty-four characters cleanly.";
    let r1 = create_rollout(
        home,
        uuid,
        &[json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{ "type": "output_text", "text": answer }]
            }
        })],
    );

    let mut env = MockCodexLiveEnv::new(&home_str);
    let pane = make_pane("p1", Some("/other-repo"), Some("codex"));
    env.register_codex_pane(
        pane,
        Some(make_proc_info(
            "p1",
            Some(10),
            vec![(700, "codex", Some(vec!["codex"]))],
        )),
    );
    let mut store = MemoryCodexThreadStore::new();
    store.insert(CodexThreadRecord {
        id: uuid.into(),
        rollout_path: r1.clone(),
        cwd: "/original-repo".into(),
        updated_at: 1_700_000_000,
        created_at: 1_700_000_000,
        created_at_ms: Some(1_700_000_000_000),
        archived: false,
        agent_role: None,
        source: Some("cli".into()),
        first_user_message: Some("Hello".into()),
        name: None,
        title: None,
    });
    env.insert_store(&home_str, store);
    let mut held_ids = IndexMap::new();
    held_ids.insert(
        uuid.into(),
        HeldThreadHolder {
            exec: false,
            loaded_at: 1_700_000_000_000,
        },
    );
    env.held_threads.insert(home_str.clone(), held_ids);
    env.screens.insert(
        "p1".into(),
        format!("› Hello\n\n• {answer}\n\n› Ask Codex to do anything\n"),
    );

    let mut reader = CodexLiveReader::new();
    let res = reader
        .codex_transcript_path(
            &env,
            "p1",
            "/other-repo",
            Some(&home_str),
            CodexTranscriptOptions::default(),
            None,
        )
        .expect("resolve")
        .expect("loaded fallback found");
    assert_eq!(res.path, r1);
    assert_eq!(res.how, CodexTranscriptSource::Inferred);

    let snap1 = reader
        .read_incremental_transcript(&r1, 50)
        .expect("read snap1");
    assert_eq!(snap1.len(), 1);
    let mut existing = fs::read_to_string(&r1).expect("read");
    existing.push_str(
        &json!({
            "type": "event_msg",
            "payload": { "type": "user_message", "message": "Next question" }
        })
        .to_string(),
    );
    existing.push('\n');
    fs::write(&r1, existing).expect("append");
    let snap2 = reader
        .read_incremental_transcript(&r1, 50)
        .expect("read snap2");
    assert_eq!(snap2.len(), 2);
}

#[test]
fn pure_text_helpers_and_error_propagation() {
    assert_eq!(
        shown_markup("See [doc][ref] at file.rs#L12C3-L14C9\n[ref]: https://example.com"),
        "See [doc] at file.rs:12:3:14:9\n"
    );
    assert_eq!(decoded_escapes("&#101;&#x66;%67%68"), "efgh");
    assert_eq!(entity_form("a &amp; b"), "a\x01b");
    assert_eq!(entity_form("plain"), "");
    assert_eq!(
        question_reply(
            "<send_user_message_question_reply>[{\"answer\":\"Yes\"}]</send_user_message_question_reply>"
        )
        .as_deref(),
        Some("Yes")
    );
    let nested = json!({ "a": "{\"inner\":\"hello\"}" });
    let ds = deep_strings(&nested);
    assert!(ds.iter().any(|s| s == "hello"));

    let msg = json!({
        "type": "event_msg",
        "payload": { "type": "agent_message", "message": "Hello &#101; [x][r]\n[r]: u" }
    });
    let forms = line_forms(&msg);
    assert!(forms.iter().any(|f| f.contains("Hello e")));

    let env = MockCodexLiveEnv::new("/tmp/missing");
    let mut reader = CodexLiveReader::new();
    let err = reader
        .codex_transcript_path(
            &env,
            "missing_pane",
            "/repo",
            None,
            CodexTranscriptOptions::default(),
            None,
        )
        .expect_err("pane_not_found should error");
    assert!(
        matches!(err, CodexLiveReaderError::Herdr { ref code, .. } if code == "pane_not_found")
    );

    let converted: CodexLiveReaderError = HerdrError::new("timeout", "timed out").into();
    assert!(converted.to_string().contains("timeout"));
    let _ = AgentSessionInfo {
        agent: "codex".into(),
        kind: "id".into(),
        source: "hook".into(),
        value: "x".into(),
    };
}
