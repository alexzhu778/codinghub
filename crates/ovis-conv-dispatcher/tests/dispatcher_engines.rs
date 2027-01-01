//! Tests for 9-engine routing, pruned-engine rejection, process probing,
//! stopped-job detection, `hc attach` parsing, OMP store validation,
//! and `ConversationDispatcher::pane_transcript` / `pane_conversation`.

use std::fs;
use std::path::Path;

use ovis_conv_dispatcher::{
    AgyStoreRef, ConvDispatcherError, ConversationDispatcher, ConversationPage, ConversationSource,
    DispatchOptions, InMemoryPaneRuntime, NativeTranscript, OmpRouteResolution, SupportedEngine,
    agent_processes_checked, claude_pane_pid, claude_processes, hc_attach_word,
    omp_authorized_transcript, omp_session_store, pane_process_roots, parse_proc_stat,
    resolve_omp_transcript, stopped_agent_job, supported_agent_process_in_front,
};
use ovis_conversation_and_ledgers::transcript_store::authorized_transcript;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_pane_state::{AgentStatus, HerdrPane};
use tempfile::tempdir;

fn make_pane(pane_id: &str, agent: Option<&str>, cwd: Option<&str>) -> HerdrPane {
    HerdrPane {
        pane_id: pane_id.to_string(),
        workspace_id: "w1".to_string(),
        tab_id: "t1".to_string(),
        focused: true,
        cwd: cwd.map(str::to_string),
        foreground_cwd: None,
        agent: agent.map(str::to_string),
        agent_status: AgentStatus::Idle,
        agent_session: None,
        agent_kind: None,
        agent_message: None,
    }
}

fn proc_entry(pid: u64, argv: &[&str], name: Option<&str>) -> PaneProcessInfoProcess {
    PaneProcessInfoProcess {
        pid,
        name: name.unwrap_or_default().to_string(),
        argv0: argv.first().map(|s| (*s).to_string()),
        argv: Some(argv.iter().map(|s| (*s).to_string()).collect()),
        cmdline: Some(argv.join(" ")),
        cwd: None,
    }
}

#[test]
fn rejects_all_pruned_and_unknown_engines_with_typed_error() {
    let pruned = [
        "hermes", "dsh", "kiro", "letta", "cmd", "omo", "omo-v2", "gjc", "unknown",
    ];
    for engine in pruned {
        assert!(SupportedEngine::parse(engine).is_err());
        let runtime = InMemoryPaneRuntime::new();
        runtime.add_pane(make_pane("p1", Some(engine), Some("/work")));
        let mut dispatcher = ConversationDispatcher::new(runtime);

        let err = dispatcher
            .pane_transcript("p1", None, &DispatchOptions::default())
            .expect_err("pruned engine must be rejected");
        assert!(
            matches!(err, ConvDispatcherError::UnsupportedEngine(ref name) if name == engine),
            "expected UnsupportedEngine({engine}), got {err:?}"
        );
    }
}

#[test]
fn routes_all_nine_supported_engines_cleanly() {
    let tmp = tempdir().expect("tempdir");
    let claude_path = tmp.path().join("claude.jsonl");
    fs::write(
        &claude_path,
        concat!(
            r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"Hello Claude"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"role":"assistant","model":"claude-sonnet-4-6","stop_reason":"end_turn","content":[{"type":"text","text":"Hi there!"}]}}"#,
            "\n"
        ),
    )
    .expect("write claude jsonl");

    let codex_path = tmp.path().join("codex.jsonl");
    fs::write(
        &codex_path,
        concat!(
            r#"{"type":"session_meta","payload":{"id":"t1","cwd":"/work"}}"#,
            "\n",
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"Hello Codex"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hi from Codex"}]}}"#,
            "\n"
        ),
    )
    .expect("write codex jsonl");

    let pi_path = tmp.path().join("pi.jsonl");
    fs::write(
        &pi_path,
        concat!(
            r#"{"type":"session","id":"pi-1","cwd":"/work"}"#,
            "\n",
            r#"{"type":"message","id":"m1","message":{"role":"user","content":"Hello Pi"}}"#,
            "\n",
            r#"{"type":"message","id":"m2","parentId":"m1","message":{"role":"assistant","content":[{"type":"text","text":"Hi from Pi"}]}}"#,
            "\n"
        ),
    )
    .expect("write pi jsonl");

    let omp_path = tmp.path().join("omp.jsonl");
    fs::write(
        &omp_path,
        concat!(
            r#"{"type":"session","id":"omp-1","cwd":"/work"}"#,
            "\n",
            r#"{"type":"message","id":"m1","message":{"role":"user","content":"Hello OMP"}}"#,
            "\n",
            r#"{"type":"message","id":"m2","parentId":"m1","message":{"role":"assistant","content":[{"type":"text","text":"Hi from OMP"}]}}"#,
            "\n"
        ),
    )
    .expect("write omp jsonl");

    let grok_path = tmp.path().join("grok.jsonl");
    fs::write(
        &grok_path,
        concat!(
            r#"{"role":"user","content":"Hello Grok"}"#,
            "\n",
            r#"{"role":"assistant","content":"Hi from Grok"}"#,
            "\n"
        ),
    )
    .expect("write grok jsonl");

    let kimi_path = tmp.path().join("kimi.jsonl");
    fs::write(
        &kimi_path,
        concat!(
            r#"{"role":"user","content":"Hello Kimi"}"#,
            "\n",
            r#"{"role":"assistant","content":"Hi from Kimi"}"#,
            "\n"
        ),
    )
    .expect("write kimi jsonl");

    let cases: Vec<(&str, SupportedEngine, NativeTranscript)> = vec![
        (
            "claude",
            SupportedEngine::Claude,
            NativeTranscript::Claude {
                path: claude_path.to_string_lossy().to_string(),
                file_identity: None,
            },
        ),
        (
            "codex",
            SupportedEngine::Codex,
            NativeTranscript::Codex {
                path: codex_path.to_string_lossy().to_string(),
                codex_home: None,
                file_identity: None,
            },
        ),
        (
            "pi",
            SupportedEngine::Pi,
            NativeTranscript::Pi {
                path: pi_path.to_string_lossy().to_string(),
                agent_dir: None,
                file_identity: None,
            },
        ),
        (
            "omp",
            SupportedEngine::Omp,
            NativeTranscript::Omp {
                path: omp_path.to_string_lossy().to_string(),
                blobs: None,
                file_identity: None,
            },
        ),
        (
            "grok",
            SupportedEngine::Grok,
            NativeTranscript::Grok {
                path: grok_path.to_string_lossy().to_string(),
            },
        ),
        (
            "kimi",
            SupportedEngine::Kimi,
            NativeTranscript::Kimi {
                path: kimi_path.to_string_lossy().to_string(),
                owner: None,
            },
        ),
        (
            "agy",
            SupportedEngine::Agy,
            NativeTranscript::Agy {
                path: tmp.path().join("agy.jsonl").to_string_lossy().to_string(),
                store: AgyStoreRef {
                    path: tmp.path().join("agy.db").to_string_lossy().to_string(),
                    session: "agy-1".to_string(),
                    pid: 0,
                    started: 0,
                },
            },
        ),
        (
            "opencode",
            SupportedEngine::Opencode,
            NativeTranscript::Opencode {
                path: tmp.path().join("opencode.db").to_string_lossy().to_string(),
                session: "oc-1".to_string(),
            },
        ),
        (
            "zcode",
            SupportedEngine::Zcode,
            NativeTranscript::Acp {
                path: "acp://zcode/1".to_string(),
            },
        ),
    ];

    assert_eq!(cases.len(), 9);
    for (name, engine, transcript) in cases {
        let runtime = InMemoryPaneRuntime::new();
        let pane_id = format!("pane-{name}");
        runtime.add_pane(make_pane(&pane_id, Some(name), Some("/work")));
        runtime.set_transcript(&pane_id, transcript);

        let mut dispatcher = ConversationDispatcher::new(runtime);
        let resolved = dispatcher
            .pane_transcript(&pane_id, None, &DispatchOptions::default())
            .expect("supported engine resolves");
        assert_eq!(resolved.source(), engine.conversation_source());
    }
}

#[test]
fn pane_conversation_reads_claude_transcript_and_applies_hc_notes() {
    let tmp = tempdir().expect("tempdir");
    let claude_path = tmp.path().join("hc.jsonl");
    fs::write(
        &claude_path,
        concat!(
            r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"<hc from=\"child-1\">build finished</hc>"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"role":"assistant","model":"claude-sonnet-4-6","stop_reason":"end_turn","content":[{"type":"text","text":"Noted."}]}}"#,
            "\n"
        ),
    )
    .expect("write claude jsonl");

    let runtime = InMemoryPaneRuntime::new();
    runtime.add_pane(make_pane("p-hc", Some("claude"), Some("/work")));
    runtime.set_transcript(
        "p-hc",
        NativeTranscript::Claude {
            path: claude_path.to_string_lossy().to_string(),
            file_identity: None,
        },
    );

    let mut dispatcher = ConversationDispatcher::new(runtime);
    let conv = dispatcher
        .pane_conversation(
            "p-hc",
            &ConversationPage::default(),
            &DispatchOptions::default(),
        )
        .expect("pane_conversation succeeds");
    assert_eq!(conv.source, ConversationSource::ClaudeTranscript.as_str());
    assert_eq!(conv.turns.len(), 2);
    assert_eq!(
        conv.turns[0].parts[0].get("kind").and_then(|v| v.as_str()),
        Some("notice"),
        "hc note should be rewritten into a notice part"
    );
}

#[test]
fn pane_conversation_returns_not_begun_for_newly_launched_pane() {
    let runtime = InMemoryPaneRuntime::new();
    runtime.add_pane(make_pane("p-new", Some("claude"), Some("/work")));
    runtime.set_not_started("p-new", "s-1", ConversationSource::ClaudeTranscript, None);

    let mut dispatcher = ConversationDispatcher::new(runtime);
    let conv = dispatcher
        .pane_conversation(
            "p-new",
            &ConversationPage::default(),
            &DispatchOptions::default(),
        )
        .expect("not-started pane returns greeting");
    assert_eq!(conv.source, ConversationSource::ClaudeTranscript.as_str());
    assert!(conv.turns.is_empty());
}

#[test]
fn hc_attach_word_parses_local_target_and_rejects_remote_or_flags() {
    let args1 = vec!["hc".into(), "attach".into(), "t1".into()];
    assert_eq!(hc_attach_word(Some(&args1)), Some("t1"));

    let args2 = vec![
        "/usr/local/bin/herdr-core".into(),
        "attach".into(),
        "term42".into(),
    ];
    assert_eq!(hc_attach_word(Some(&args2)), Some("term42"));

    let args3 = vec!["hc".into(), "attach".into(), "--".into(), "-weird".into()];
    assert_eq!(hc_attach_word(Some(&args3)), None);

    // Remote core flags must be rejected.
    let remote1 = vec![
        "hc".into(),
        "--socket".into(),
        "/tmp/other.sock".into(),
        "attach".into(),
        "t1".into(),
    ];
    assert_eq!(hc_attach_word(Some(&remote1)), None);

    let remote2 = vec![
        "hc".into(),
        "attach".into(),
        "--url=http://other:9000".into(),
        "t1".into(),
    ];
    assert_eq!(hc_attach_word(Some(&remote2)), None);

    let non_hc = vec!["ssh".into(), "attach".into(), "t1".into()];
    assert_eq!(hc_attach_word(Some(&non_hc)), None);

    let missing = vec!["hc".into(), "attach".into()];
    assert_eq!(hc_attach_word(Some(&missing)), None);
    assert_eq!(hc_attach_word(None), None);
}

#[test]
fn stopped_agent_job_detects_stopped_child_in_synthetic_proc_tree() {
    let proc_dir = tempdir().expect("tempdir");

    // Shell pid 100 -> child 200 (claude) in stopped state 'T'
    let p100_task = proc_dir.path().join("100/task/100");
    fs::create_dir_all(&p100_task).expect("mkdir 100");
    fs::write(
        proc_dir.path().join("100/stat"),
        "100 (bash) S 1 100 100 0\n",
    )
    .expect("stat 100");
    fs::write(p100_task.join("children"), "200\n").expect("children 100");

    let p200 = proc_dir.path().join("200");
    fs::create_dir_all(&p200).expect("mkdir 200");
    fs::write(p200.join("stat"), "200 (claude) T 100 200 100 0\n").expect("stat 200");
    fs::write(p200.join("cmdline"), b"claude\0--resume\0").expect("cmdline 200");

    assert!(
        stopped_agent_job(100, "claude", None, proc_dir.path()).expect("valid engine"),
        "stopped claude child under shell must be detected"
    );

    // Running state 'S' -> not stopped.
    fs::write(p200.join("stat"), "200 (claude) S 100 200 100 0\n").expect("stat 200 running");
    assert!(!stopped_agent_job(100, "claude", None, proc_dir.path()).expect("valid engine"));

    // Pruned engine rejected.
    let err = stopped_agent_job(100, "hermes", None, proc_dir.path())
        .expect_err("pruned engine must fail");
    assert!(matches!(err, ConvDispatcherError::UnsupportedEngine(_)));

    // parse_proc_stat handles comm containing spaces and parentheses.
    let parsed = parse_proc_stat("42 (my (app) 1) t 10 42 10").expect("parse");
    assert_eq!(parsed.0, "my (app) 1");
    assert_eq!(parsed.1, "t");
    assert_eq!(parsed.2, "10");
}

#[test]
fn agent_processes_and_pane_process_roots_resolve_supported_agents() {
    let procs = vec![
        proc_entry(10, &["zsh"], Some("zsh")),
        proc_entry(20, &["node", "/usr/local/bin/codex"], Some("node")),
        proc_entry(21, &["/usr/local/lib/codex/codex"], Some("codex")),
    ];

    let matched = agent_processes_checked(&procs, "codex").expect("codex supported");
    assert!(!matched.is_empty());

    let runtime = InMemoryPaneRuntime::new();
    runtime.set_process_info(
        "p1",
        PaneProcessInfo {
            pane_id: "p1".to_string(),
            shell_pid: Some(10),
            foreground_process_group_id: Some(20),
            tty: Some("/dev/pts/1".to_string()),
            foreground_processes: procs,
        },
    );
    runtime.set_process_environ(21, vec!["CODEX_HOME=/custom/codex".to_string()]);

    let roots = pane_process_roots("p1", Some("codex"), &runtime).expect("roots ok");
    assert_eq!(roots.pid, Some(21));
    assert!(
        roots
            .environ
            .as_ref()
            .is_some_and(|e| e.iter().any(|kv| kv == "CODEX_HOME=/custom/codex"))
    );

    // Claude processes and PID selection.
    let claude_info = PaneProcessInfo {
        pane_id: "p2".to_string(),
        shell_pid: Some(10),
        foreground_process_group_id: Some(30),
        tty: Some("/dev/pts/2".to_string()),
        foreground_processes: vec![
            proc_entry(10, &["bash"], Some("bash")),
            proc_entry(30, &["claude", "--resume"], Some("claude")),
        ],
    };
    runtime.set_process_info("p2", claude_info.clone());
    assert_eq!(
        claude_processes("p2", Some(Some(&claude_info)), false, &runtime).len(),
        1
    );

    let claude_pane = make_pane("p2", Some("claude"), Some("/work"));
    assert_eq!(claude_pane_pid(&claude_pane, &runtime), Some(30));
    assert!(
        supported_agent_process_in_front(Some(&claude_info), Some("claude"), None, None)
            .expect("supported")
            .is_some()
    );
}

#[test]
fn omp_session_store_accepts_own_and_profile_stores_and_rejects_escapes() {
    // Default store on POSIX
    assert_eq!(
        omp_session_store(
            "/home/alice/.omp/agent/sessions/proj/s1.jsonl",
            "/home/alice",
            false
        )
        .as_deref(),
        Some("/home/alice/.omp/agent/sessions")
    );
    // Profile store on POSIX
    assert_eq!(
        omp_session_store(
            "/home/alice/.omp/profiles/work/agent/sessions/proj/s1.jsonl",
            "/home/alice",
            false
        )
        .as_deref(),
        Some("/home/alice/.omp/profiles/work/agent/sessions")
    );
    // Reject outside .omp
    assert_eq!(
        omp_session_store("/tmp/evil/sessions/s1.jsonl", "/home/alice", false),
        None
    );
    // Reject traversal out of store
    assert_eq!(
        omp_session_store(
            "/home/alice/.omp/agent/sessions/../../etc/passwd",
            "/home/alice",
            false
        ),
        None
    );
    // Reject non-sessions dir under profile
    assert_eq!(
        omp_session_store(
            "/home/alice/.omp/profiles/work/config.json",
            "/home/alice",
            false
        ),
        None
    );
    // Windows native path
    assert_eq!(
        omp_session_store(
            r"C:\Users\alice\.omp\agent\sessions\proj\s1.jsonl",
            r"C:\Users\alice",
            true
        )
        .as_deref(),
        Some(r"C:\Users\alice\.omp\agent\sessions")
    );
    assert_eq!(
        omp_session_store(
            r"D:\other\.omp\agent\sessions\s1.jsonl",
            r"C:\Users\alice",
            true
        ),
        None
    );
}

#[test]
fn omp_authorized_transcript_and_resolve_omp_transcript_verify_containment() {
    let tmp = tempdir().expect("tempdir");
    let store_dir = tmp.path().join(".omp").join("agent").join("sessions");
    let sessions_dir = store_dir.join("proj");
    fs::create_dir_all(&sessions_dir).expect("mkdir");
    let file_path = sessions_dir.join("s1.jsonl");
    fs::write(&file_path, "{\"type\":\"session\",\"id\":\"s1\"}\n").expect("write");

    let home = tmp.path().to_string_lossy().to_string();
    let fp = file_path.to_string_lossy().to_string();

    let authorized = authorized_transcript(&file_path, &store_dir).expect("authorized_transcript");
    let omp_auth = omp_authorized_transcript(&authorized);
    assert_eq!(Path::new(&omp_auth.path), file_path.as_path());
    assert!(omp_auth.blobs.is_none());

    // Outside file must be rejected by authorized_transcript.
    let outside = tmp.path().join("outside.jsonl");
    fs::write(&outside, "{}\n").expect("write outside");
    assert!(authorized_transcript(&outside, &store_dir).is_none());

    // resolve_omp_transcript with reported session path.
    let resolved =
        resolve_omp_transcript(Some(&fp), "/work", &home, OmpRouteResolution::None, None)
            .expect("resolve reported omp transcript");
    assert_eq!(Path::new(&resolved.path), file_path.as_path());
}
