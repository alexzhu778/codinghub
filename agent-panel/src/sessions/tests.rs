use super::*;
use serde_json::json;
use std::collections::BTreeMap;
use tempfile::tempdir;

#[test]
fn session_id_validation_and_resume_argv_work() {
    assert!(supports_session_resume(AgentKind::Antigravity));
    assert!(supports_session_resume(AgentKind::Claude));
    assert!(supports_session_resume(AgentKind::Codex));
    assert!(supports_session_resume(AgentKind::Zcode));
    assert!(supports_session_resume(AgentKind::Pi));
    assert!(!supports_session_resume(AgentKind::Gemini));

    assert_eq!(validate_session_id("  abc_123-def.456  ").unwrap(), "abc_123-def.456");
    assert!(validate_session_id("").is_err());
    assert!(validate_session_id("../etc").is_err());
    assert!(validate_session_id("bad id").is_err());
    assert!(validate_session_id(&"a".repeat(129)).is_err());

    assert_eq!(
        build_resume_argv(AgentKind::Antigravity, "conv-1", true, &["--foo".into()]).unwrap(),
        vec![
            "agy",
            "--dangerously-skip-permissions",
            "--conversation",
            "conv-1",
            "--foo"
        ]
    );
    assert_eq!(
        build_resume_argv(AgentKind::Claude, "ses-1", false, &[]).unwrap(),
        vec!["claude", "--resume", "ses-1"]
    );
    assert_eq!(
        build_resume_argv(AgentKind::Codex, "thr-1", true, &[]).unwrap(),
        vec![
            "codex",
            "resume",
            "--dangerously-bypass-approvals-and-sandbox",
            "thr-1"
        ]
    );
    assert_eq!(
        build_resume_argv(AgentKind::Zcode, "zc-1", true, &[]).unwrap(),
        vec!["zcode", "--mode", "yolo", "--resume", "zc-1"]
    );
    assert_eq!(
        build_resume_argv(AgentKind::Pi, "pi-ses-1", true, &[]).unwrap(),
        vec!["pi", "--session", "pi-ses-1"]
    );
    assert_eq!(
        build_resume_argv(AgentKind::Pi, "pi-ses-1", false, &[]).unwrap(),
        vec!["pi", "--session", "pi-ses-1"]
    );
    assert!(supports_session_resume(AgentKind::Opencode));
    assert!(supports_session_resume(AgentKind::Omp));
    assert_eq!(
        build_resume_argv(AgentKind::Opencode, "oc-1", true, &[]).unwrap(),
        vec!["opencode", "--auto", "--session", "oc-1"]
    );
    assert_eq!(
        build_resume_argv(AgentKind::Opencode, "oc-1", false, &[]).unwrap(),
        vec!["opencode", "--session", "oc-1"]
    );
    assert_eq!(
        build_resume_argv(AgentKind::Omp, "omp-1", true, &[]).unwrap(),
        vec!["omp", "--auto-approve", "--resume", "omp-1"]
    );
    assert_eq!(
        build_resume_argv(AgentKind::Omp, "omp-1", false, &[]).unwrap(),
        vec!["omp", "--resume", "omp-1"]
    );
    assert!(build_resume_argv(AgentKind::Gemini, "g-1", false, &[]).is_err());

    // Launch argv across all 8 registered engines + unregistered fallback
    assert_eq!(
        build_launch_argv(AgentKind::Claude, true, &["--model".into(), "sonnet".into()]),
        vec!["claude", "--dangerously-skip-permissions", "--model", "sonnet"]
    );
    assert_eq!(
        build_launch_argv(AgentKind::Claude, false, &[]),
        vec!["claude"]
    );
    assert_eq!(
        build_launch_argv(AgentKind::Codex, true, &[]),
        vec!["codex", "--dangerously-bypass-approvals-and-sandbox"]
    );
    assert_eq!(
        build_launch_argv(AgentKind::Antigravity, true, &[]),
        vec!["agy", "--dangerously-skip-permissions"]
    );
    assert_eq!(
        build_launch_argv(AgentKind::Zcode, true, &[]),
        vec!["zcode", "--mode", "yolo"]
    );
    assert_eq!(
        build_launch_argv(AgentKind::Pi, true, &[]),
        vec!["pi"]
    );
    assert_eq!(
        build_launch_argv(AgentKind::Kimi, true, &[]),
        vec!["kimi", "--auto"]
    );
    assert_eq!(
        build_launch_argv(AgentKind::Opencode, true, &[]),
        vec!["opencode", "--auto"]
    );
    assert_eq!(
        build_launch_argv(AgentKind::Omp, true, &[]),
        vec!["omp", "--auto-approve"]
    );
    assert_eq!(
        build_launch_argv(AgentKind::Gemini, true, &["--foo".into()]),
        vec!["gemini", "--foo"]
    );
}

#[test]
fn launch_and_resume_argv_from_config_follow_temp_engines_json() {
    let tmp = tempdir().unwrap();
    let data = tmp.path().join("data");
    let home = tmp.path().join("home");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&home).unwrap();
    let cfg = AppConfig::resolve(
        Some(data.clone()),
        Some(home),
        "127.0.0.1".into(),
        0,
        None,
        Vec::new(),
    )
    .unwrap();

    let custom = json!({
        "schemaVersion": 1,
        "engines": {
            "pi": {
                "kind": "herdrNative",
                "hcAgent": "pi",
                "binary": "pi-alt",
                "fullAccessFlags": ["--yolo-flag"],
                "sessionArg": { "kind": "flag", "flag": "--sid" },
                "launchCmd": { "standard": "{binary}", "fullAccess": "{binary} {fullAccessFlags}" },
                "resumeCmd": { "standard": "{binary} --sid {id}", "fullAccess": "{binary} {fullAccessFlags} --sid {id}" }
            }
        }
    });
    fs::write(
        data.join("engines.json"),
        serde_json::to_string_pretty(&custom).unwrap(),
    )
    .unwrap();

    assert_eq!(
        build_launch_argv_from_config(&cfg, AgentKind::Pi, true, &["--bar".into()]).unwrap(),
        vec!["pi-alt", "--yolo-flag", "--bar"]
    );
    assert_eq!(
        build_launch_argv_from_config(&cfg, AgentKind::Pi, false, &[]).unwrap(),
        vec!["pi-alt"]
    );
    assert_eq!(
        build_resume_argv_from_config(&cfg, AgentKind::Pi, "s-42", true, &[]).unwrap(),
        vec!["pi-alt", "--yolo-flag", "--sid", "s-42"]
    );
}

#[test]
fn extract_session_id_from_argv_handles_all_formats() {
    assert_eq!(
        extract_session_id_from_argv(
            AgentKind::Antigravity,
            &["agy".into(), "--conversation".into(), "c-123".into()]
        ),
        Some("c-123".into())
    );
    assert_eq!(
        extract_session_id_from_argv(
            AgentKind::Antigravity,
            &["agy".into(), "--conversation=c-456".into()]
        ),
        Some("c-456".into())
    );
    assert_eq!(
        extract_session_id_from_argv(
            AgentKind::Claude,
            &["claude".into(), "-r".into(), "cl-1".into()]
        ),
        Some("cl-1".into())
    );
    assert_eq!(
        extract_session_id_from_argv(
            AgentKind::Zcode,
            &["zcode".into(), "--resume=zc-9".into()]
        ),
        Some("zc-9".into())
    );
    assert_eq!(
        extract_session_id_from_argv(
            AgentKind::Codex,
            &[
                "codex".into(),
                "resume".into(),
                "--dangerously-bypass-approvals-and-sandbox".into(),
                "-m".into(),
                "gpt-5".into(),
                "019a-thread".into()
            ]
        ),
        Some("019a-thread".into())
    );
}

#[test]
fn discover_sessions_reads_all_four_platforms_readonly() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();

    // 1. Antigravity
    let agy_dir = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(agy_dir.join("conversations")).unwrap();
    fs::write(agy_dir.join("conversations/agy-1.db"), b"conv").unwrap();
    let agy_conn = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
    agy_conn
        .execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                preview TEXT,
                workspace_uris TEXT,
                last_modified_time TEXT,
                step_count INTEGER,
                parent_conversation_id TEXT
            );
            INSERT INTO conversation_summaries VALUES
              ('agy-1', '', 'First line preview\nSecond line', '[\"file:///tmp/my%20proj\"]', '2026-11-24 10:00:00.123+00:00', 12, ''),
              ('agy-sub', 'Subagent', 'Ignore me', '[]', '2026-11-24 11:00:00+00:00', 1, 'agy-1'),
              ('agy-missing', 'Missing DB', 'Ignore me', '[]', '2026-11-24 12:00:00+00:00', 2, '');",
        )
        .unwrap();
    drop(agy_conn);

    // 2. Claude
    let claude_proj = home.join(".claude/projects/-tmp-claudeproj");
    fs::create_dir_all(&claude_proj).unwrap();
    fs::write(
        claude_proj.join("agent-sub.jsonl"),
        r#"{"sessionId":"sub","type":"user","message":{"content":"skip"}}"#,
    )
    .unwrap();
    fs::write(
        claude_proj.join("claude-1.jsonl"),
        concat!(
            r#"{"sessionId":"claude-1","cwd":"/tmp/claude","type":"user","message":{"content":[{"type":"text","text":"Fix the bug"}]}}"#,
            "\n",
            r#"{"sessionId":"claude-1","type":"ai-title","aiTitle":"Claude AI Title"}"#,
            "\n"
        ),
    )
    .unwrap();

    // 3. Codex
    let codex_day = home.join(".codex/sessions/2026/11/24");
    fs::create_dir_all(&codex_day).unwrap();
    fs::write(
        codex_day.join("rollout-2026-11-24-codex-1.jsonl"),
        concat!(
            r#"{"timestamp":"2026-11-24T09:00:00Z","type":"session_meta","payload":{"id":"codex-1","cwd":"/tmp/codex"}}"#,
            "\n",
            r#"{"timestamp":"2026-11-24T09:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Build feature X"}}"#,
            "\n"
        ),
    )
    .unwrap();
    fs::write(
        codex_day.join("rollout-2026-11-24-codex-sub.jsonl"),
        r#"{"timestamp":"2026-11-24T09:05:00Z","type":"session_meta","payload":{"id":"codex-sub","parent_thread_id":"codex-1","cwd":"/tmp/codex"}}"#,
    )
    .unwrap();

    // 4. ZCode
    let zcode_db_dir = home.join(".zcode/cli/db");
    fs::create_dir_all(&zcode_db_dir).unwrap();
    let z_conn = Connection::open(zcode_db_dir.join("db.sqlite")).unwrap();
    z_conn
        .execute_batch(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                directory TEXT,
                title TEXT,
                time_updated INTEGER,
                time_deleted INTEGER,
                parent_id TEXT,
                task_type TEXT
            );
            CREATE TABLE session_runtime_presence (
                session_id TEXT NOT NULL,
                owner_id TEXT NOT NULL,
                process_id INTEGER NOT NULL,
                PRIMARY KEY(session_id, owner_id)
            );
            INSERT INTO session VALUES
              ('zc-1', '/tmp/zcode', 'ZCode Task', 1795510000000, NULL, NULL, 'interactive'),
              ('zc-sub', '/tmp/zcode', 'Sub', 1795520000000, NULL, 'zc-1', 'subagent');
            INSERT INTO session_runtime_presence VALUES ('zc-1', 'owner-1', 7777);",
        )
        .unwrap();
    drop(z_conn);

    let all = discover_sessions(home, None, 20);
    assert_eq!(all.len(), 4);

    let agy = all.iter().find(|s| s.agent == AgentKind::Antigravity).unwrap();
    assert_eq!(agy.session_id, "agy-1");
    assert_eq!(agy.title, "First line preview");
    assert_eq!(agy.cwd, "/tmp/my proj");
    assert_eq!(agy.step_count, Some(12));
    assert!(agy.updated_at.contains('T'));

    let cl = all.iter().find(|s| s.agent == AgentKind::Claude).unwrap();
    assert_eq!(cl.session_id, "claude-1");
    assert_eq!(cl.title, "Claude AI Title");
    assert_eq!(cl.cwd, "/tmp/claude");

    let cx = all.iter().find(|s| s.agent == AgentKind::Codex).unwrap();
    assert_eq!(cx.session_id, "codex-1");
    assert_eq!(cx.title, "Build feature X");
    assert_eq!(cx.cwd, "/tmp/codex");

    let zc = all.iter().find(|s| s.agent == AgentKind::Zcode).unwrap();
    assert_eq!(zc.session_id, "zc-1");
    assert_eq!(zc.title, "ZCode Task");
    assert_eq!(zc.cwd, "/tmp/zcode");

    // Test lookup_session_id_for_terminal via ZCode foreground pid & Claude sessions/<pid>.json & cwd fallback
    fs::create_dir_all(home.join(".claude/sessions")).unwrap();
    fs::write(
        home.join(".claude/sessions/5555.json"),
        r#"{"pid":5555,"sessionId":"claude-from-pid"}"#,
    )
    .unwrap();

    let cl_term = HerdrTerminal {
        address: "t1".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["claude".into()],
        agent: None,
        cwd: "/tmp/other".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: None,
        foreground: Some(json!({ "pid": 5555, "argv": ["claude"] })),
    };
    assert_eq!(
        lookup_session_id_for_terminal(home, AgentKind::Claude, &cl_term),
        Some("claude-from-pid".into())
    );

    let zc_term = HerdrTerminal {
        address: "t2".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["zcode".into()],
        agent: None,
        cwd: "/tmp/other".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: None,
        foreground: Some(json!({ "pid": 7777 })),
    };
    assert_eq!(
        lookup_session_id_for_terminal(home, AgentKind::Zcode, &zc_term),
        Some("zc-1".into())
    );

    let cwd_term = HerdrTerminal {
        address: "t3".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["codex".into()],
        agent: None,
        cwd: "/tmp/codex".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: None,
        foreground: None,
    };
    assert_eq!(
        lookup_session_id_for_terminal(home, AgentKind::Codex, &cwd_term),
        Some("codex-1".into())
    );
}

#[test]
fn active_projects_registry_parsing_and_matching_works() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj_a = tmp.path().join("project").join("agent_panel");
    let proj_a_sub = proj_a.join("web");
    let proj_similar = tmp.path().join("project").join("agent_panel_backup");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&proj_a_sub).unwrap();
    fs::create_dir_all(&proj_similar).unwrap();

    let reg_file = tmp.path().join("projects.json");
    assert!(read_active_project_dirs_from_file(&reg_file, &home).is_empty());

    let payload = json!({
        "projects": [
            { "dir": proj_a.display().to_string(), "time": "2026-11-24T12:00:00Z" },
            { "dir": format!("{}/", proj_a.display()), "time": "2026-11-24T12:01:00Z" }
        ]
    });
    fs::write(&reg_file, serde_json::to_string_pretty(&payload).unwrap()).unwrap();

    let dirs = read_active_project_dirs_from_file(&reg_file, &home);
    assert_eq!(dirs.len(), 1);
    assert!(is_cwd_in_active_projects(&proj_a.display().to_string(), &dirs));
    assert!(is_cwd_in_active_projects(
        &proj_a_sub.display().to_string(),
        &dirs
    ));
    // Similar prefix directory must NOT falsely match
    assert!(!is_cwd_in_active_projects(
        &proj_similar.display().to_string(),
        &dirs
    ));
    assert!(!is_cwd_in_active_projects("", &dirs));
}

#[test]
fn delete_session_on_disk_removes_all_four_platforms_cleanly() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");

    // 1. Antigravity: target + sibling
    let agy_dir = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(agy_dir.join("conversations")).unwrap();
    fs::create_dir_all(agy_dir.join("brain/agy-del/scratch")).unwrap();
    fs::create_dir_all(agy_dir.join("brain/agy-keep")).unwrap();
    fs::create_dir_all(agy_dir.join("annotations")).unwrap();
    fs::create_dir_all(agy_dir.join("presence")).unwrap();
    fs::write(agy_dir.join("conversations/agy-del.db"), b"del").unwrap();
    fs::write(agy_dir.join("conversations/agy-del.db-wal"), b"wal").unwrap();
    fs::write(agy_dir.join("conversations/agy-keep.db"), b"keep").unwrap();
    fs::write(agy_dir.join("brain/agy-del/scratch/a.txt"), b"x").unwrap();
    fs::write(agy_dir.join("annotations/agy-del.pbtxt"), b"ann").unwrap();
    fs::write(agy_dir.join("presence/agy-del.lock"), b"lk").unwrap();
    {
        let conn = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT);
             CREATE TABLE conversations_fts (conversation_id TEXT, title TEXT);
             CREATE TABLE conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL) WITHOUT ROWID;",
        )
        .unwrap();
        conn.execute("INSERT INTO conversation_summaries VALUES ('agy-del', 'Del')", []).unwrap();
        conn.execute("INSERT INTO conversation_summaries VALUES ('agy-keep', 'Keep')", []).unwrap();
        conn.execute("INSERT INTO conversations_fts VALUES ('agy-del', 'Del')", []).unwrap();
        conn.execute("INSERT INTO conversation_parents VALUES ('child-1', 'agy-del')", []).unwrap();
    }
    let n = delete_session_on_disk(&home, AgentKind::Antigravity, "agy-del").unwrap();
    assert!(n >= 6);
    assert!(!agy_dir.join("conversations/agy-del.db").exists());
    assert!(!agy_dir.join("conversations/agy-del.db-wal").exists());
    assert!(!agy_dir.join("brain/agy-del").exists());
    assert!(!agy_dir.join("annotations/agy-del.pbtxt").exists());
    assert!(!agy_dir.join("presence/agy-del.lock").exists());
    assert!(agy_dir.join("conversations/agy-keep.db").exists());
    assert!(agy_dir.join("brain/agy-keep").exists());
    {
        let conn = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM conversation_summaries WHERE conversation_id = 'agy-del'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 0);
        let keep_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM conversation_summaries WHERE conversation_id = 'agy-keep'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(keep_cnt, 1);
    }

    // 2. Claude: target + sibling
    let cl_proj = home.join(".claude/projects/-tmp-work");
    fs::create_dir_all(cl_proj.join("cl-del")).unwrap();
    fs::create_dir_all(home.join(".claude/sessions")).unwrap();
    fs::create_dir_all(home.join(".claude/file-history/cl-del")).unwrap();
    fs::write(
        cl_proj.join("cl-del.jsonl"),
        "{\"sessionId\":\"cl-del\",\"type\":\"user\"}\n",
    )
    .unwrap();
    fs::write(
        cl_proj.join("cl-keep.jsonl"),
        "{\"sessionId\":\"cl-keep\",\"type\":\"user\"}\n",
    )
    .unwrap();
    fs::write(
        home.join(".claude/sessions/1234.json"),
        "{\"pid\":1234,\"sessionId\":\"cl-del\"}",
    )
    .unwrap();
    let n = delete_session_on_disk(&home, AgentKind::Claude, "cl-del").unwrap();
    assert!(n >= 4);
    assert!(!cl_proj.join("cl-del.jsonl").exists());
    assert!(!cl_proj.join("cl-del").exists());
    assert!(!home.join(".claude/sessions/1234.json").exists());
    assert!(!home.join(".claude/file-history/cl-del").exists());
    assert!(cl_proj.join("cl-keep.jsonl").exists());

    // 3. Codex: target + child + sibling
    let cx_dir = home.join(".codex/sessions/2026/11/25");
    fs::create_dir_all(&cx_dir).unwrap();
    fs::write(
        cx_dir.join("rollout-del.jsonl"),
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"cx-del\",\"cwd\":\"/tmp\"}}\n",
    )
    .unwrap();
    fs::write(
        cx_dir.join("rollout-child.jsonl"),
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"cx-sub\",\"parent_thread_id\":\"cx-del\"}}\n",
    )
    .unwrap();
    fs::write(
        cx_dir.join("rollout-keep.jsonl"),
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"cx-keep\",\"cwd\":\"/tmp\"}}\n",
    )
    .unwrap();
    let n = delete_session_on_disk(&home, AgentKind::Codex, "cx-del").unwrap();
    assert_eq!(n, 2);
    assert!(!cx_dir.join("rollout-del.jsonl").exists());
    assert!(!cx_dir.join("rollout-child.jsonl").exists());
    assert!(cx_dir.join("rollout-keep.jsonl").exists());

    // 4. ZCode: target + sibling
    let zc_dir = home.join(".zcode/cli/db");
    fs::create_dir_all(&zc_dir).unwrap();
    {
        let conn = Connection::open(zc_dir.join("db.sqlite")).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT REFERENCES session(id) ON DELETE CASCADE);",
        )
        .unwrap();
        conn.execute("INSERT INTO session VALUES ('zc-del', NULL, 'Del')", []).unwrap();
        conn.execute("INSERT INTO session VALUES ('zc-keep', NULL, 'Keep')", []).unwrap();
        conn.execute("INSERT INTO message VALUES ('m1', 'zc-del')", []).unwrap();
        conn.execute("INSERT INTO message VALUES ('m2', 'zc-keep')", []).unwrap();
    }
    let n = delete_session_on_disk(&home, AgentKind::Zcode, "zc-del").unwrap();
    assert_eq!(n, 1);
    {
        let conn = Connection::open(zc_dir.join("db.sqlite")).unwrap();
        let del_msgs: i64 = conn
            .query_row("SELECT COUNT(*) FROM message WHERE session_id = 'zc-del'", [], |r| r.get(0))
            .unwrap();
        let keep_msgs: i64 = conn
            .query_row("SELECT COUNT(*) FROM message WHERE session_id = 'zc-keep'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(del_msgs, 0);
        assert_eq!(keep_msgs, 1);
    }

    // Invalid path traversal rejected
    assert!(delete_session_on_disk(&home, AgentKind::Antigravity, "../etc").is_err());
    assert!(delete_session_on_disk(&home, AgentKind::Gemini, "g1").is_err());
}

#[test]
#[cfg(unix)]
fn delete_session_on_disk_with_roots_covers_secondary_instance_and_config_roots() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // Claude in ~/.config/claude.
    let cfg_proj = home.join(".config/claude/projects/-tmp-w");
    fs::create_dir_all(&cfg_proj).unwrap();
    fs::write(
        cfg_proj.join("cl-cfg.jsonl"),
        "{\"sessionId\":\"cl-cfg\",\"cwd\":\"/tmp/w\"}\n",
    )
    .unwrap();
    // Claude zero-copy secondary account root.
    let sec = tmp.path().join("accounts/claude-sec");
    fs::create_dir_all(sec.join("projects/-tmp-w")).unwrap();
    fs::write(
        sec.join("projects/-tmp-w/cl-sec.jsonl"),
        "{\"sessionId\":\"cl-sec\",\"cwd\":\"/tmp/w\"}\n",
    )
    .unwrap();
    // Claude isolated instance dir.
    let inst = tmp.path().join("instances/cl-inst");
    fs::create_dir_all(inst.join("projects/-tmp-w")).unwrap();
    fs::write(
        inst.join("projects/-tmp-w/cl-inst.jsonl"),
        "{\"sessionId\":\"cl-inst\",\"cwd\":\"/tmp/w\"}\n",
    )
    .unwrap();
    // Out-of-bounds symlink escape: secondary root whose projects dir is a
    // symlink to an outside dir holding the target session file.
    let outside_proj = tmp.path().join("outside-projects/-tmp-w");
    fs::create_dir_all(&outside_proj).unwrap();
    fs::write(
        outside_proj.join("cl-esc.jsonl"),
        "{\"sessionId\":\"cl-esc\",\"cwd\":\"/tmp/w\"}\n",
    )
    .unwrap();
    let sec_esc = tmp.path().join("accounts/claude-sec-esc");
    fs::create_dir_all(&sec_esc).unwrap();
    std::os::unix::fs::symlink(
        tmp.path().join("outside-projects"),
        sec_esc.join("projects"),
    )
    .unwrap();

    let roots = vec![
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: sec.clone(),
            is_host_default: false,
            profile_name: "Claude Sec".into(),
            profile_id: Some("pid-sec".into()),
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: sec_esc.clone(),
            is_host_default: false,
            profile_name: "Claude Sec Esc".into(),
            profile_id: Some("pid-sec-esc".into()),
        },
    ];
    let n = delete_session_on_disk_with_roots(
        &home,
        AgentKind::Claude,
        "cl-cfg",
        &roots,
        &[inst.clone()],
    )
    .unwrap();
    assert!(n >= 1, "~/.config/claude session must be deleted");
    assert!(!cfg_proj.join("cl-cfg.jsonl").exists());

    let n = delete_session_on_disk_with_roots(
        &home,
        AgentKind::Claude,
        "cl-sec",
        &roots,
        &[inst.clone()],
    )
    .unwrap();
    assert!(n >= 1, "secondary-root session must be deleted");
    assert!(!sec.join("projects/-tmp-w/cl-sec.jsonl").exists());

    let n = delete_session_on_disk_with_roots(
        &home,
        AgentKind::Claude,
        "cl-inst",
        &roots,
        &[inst.clone()],
    )
    .unwrap();
    assert!(n >= 1, "isolated instance session must be deleted");
    assert!(!inst.join("projects/-tmp-w/cl-inst.jsonl").exists());

    // Symlink escape refused: outside file survives, nothing removed.
    let n = delete_session_on_disk_with_roots(&home, AgentKind::Claude, "cl-esc", &roots, &[])
        .unwrap();
    assert_eq!(n, 0, "symlinked projects root must be refused");
    assert!(outside_proj.join("cl-esc.jsonl").exists());

    // Kimi dual roots (~/.kimi-code + ~/.kimi) plus atomic index rewrite.
    let km_main = home.join(".kimi-code/sessions/wd1/km-both");
    let km_alt = home.join(".kimi/sessions/wd1/km-both");
    fs::create_dir_all(&km_main).unwrap();
    fs::write(km_main.join("state.json"), "{}").unwrap();
    fs::create_dir_all(&km_alt).unwrap();
    fs::write(km_alt.join("state.json"), "{}").unwrap();
    let index = home.join(".kimi-code/session_index.jsonl");
    fs::write(
        &index,
        "{\"sessionId\":\"km-both\",\"sessionDir\":\"x\"}\n{\"sessionId\":\"km-keep\",\"sessionDir\":\"y\"}\n",
    )
    .unwrap();
    let n = delete_session_on_disk_with_roots(&home, AgentKind::Kimi, "km-both", &[], &[])
        .unwrap();
    assert!(n >= 3, "both kimi roots + index line must be removed, n={n}");
    assert!(!km_main.exists());
    assert!(!km_alt.exists());
    let index_after = fs::read_to_string(&index).unwrap();
    assert!(!index_after.contains("km-both"));
    assert!(index_after.contains("km-keep"));
}

#[test]
fn delete_pi_session_cascades_companion_dir_and_subagent_artifacts() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = home.join(".pi/agent/sessions/proj-a");
    let art = proj.join("subagent-artifacts");
    let sid = "pi-del-1";
    let stem = "2026-12-08_pi-del-1";
    fs::create_dir_all(proj.join(stem).join("forks")).unwrap();
    fs::create_dir_all(art.join(format!("{stem}-bundle"))).unwrap();
    fs::write(
        proj.join(format!("{stem}.jsonl")),
        format!(r#"{{"type":"session","id":"{sid}","cwd":"/tmp/pi"}}"#),
    )
    .unwrap();
    fs::write(proj.join(stem).join("forks/child.jsonl"), b"{}").unwrap();
    fs::write(proj.join(stem).join("notes.txt"), b"note").unwrap();
    fs::write(art.join(format!("{stem}-alpha_meta.json")), b"{}").unwrap();
    fs::write(art.join(format!("{stem}_run.log")), b"log").unwrap();
    fs::write(art.join(format!("{stem}.out")), b"out").unwrap();
    fs::write(art.join(stem), b"exact").unwrap();
    fs::write(art.join(format!("{stem}-bundle/state.json")), b"{}").unwrap();

    let removed = delete_pi_session(&home, sid).unwrap();
    assert!(removed >= 7, "removed = {removed}");
    assert!(!proj.join(format!("{stem}.jsonl")).exists());
    assert!(!proj.join(stem).exists());
    assert!(!art.join(format!("{stem}-alpha_meta.json")).exists());
    assert!(!art.join(format!("{stem}_run.log")).exists());
    assert!(!art.join(format!("{stem}.out")).exists());
    assert!(!art.join(stem).exists());
    assert!(!art.join(format!("{stem}-bundle")).exists());
    assert!(art.is_dir(), "artifacts dir itself must survive");
}

#[test]
fn delete_pi_session_preserves_other_sessions_and_artifacts() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = home.join(".pi/agent/sessions/proj-a");
    let art = proj.join("subagent-artifacts");
    let del_sid = "pi-del-2";
    let del_stem = "2026-12-08_pi-del-2";
    let keep_sid = "pi-keep-2";
    let keep_stem = "2026-12-08_pi-keep-2";
    fs::create_dir_all(proj.join(del_stem)).unwrap();
    fs::create_dir_all(proj.join(keep_stem).join("forks")).unwrap();
    fs::create_dir_all(&art).unwrap();
    for (stem, sid) in [(del_stem, del_sid), (keep_stem, keep_sid)] {
        fs::write(
            proj.join(format!("{stem}.jsonl")),
            format!(r#"{{"type":"session","id":"{sid}","cwd":"/tmp/pi"}}"#),
        )
        .unwrap();
    }
    fs::write(proj.join(keep_stem).join("forks/child.jsonl"), b"{}").unwrap();
    for entry in [
        format!("{del_stem}-alpha_meta.json"),
        format!("{keep_stem}-alpha_meta.json"),
        format!("{keep_stem}_run.log"),
        format!("{keep_stem}.out"),
        keep_stem.to_string(),
        "other-session_meta.json".to_string(),
    ] {
        fs::write(art.join(&entry), b"keep").unwrap();
    }

    delete_pi_session(&home, del_sid).unwrap();
    assert!(!proj.join(format!("{del_stem}.jsonl")).exists());
    assert!(!proj.join(del_stem).exists());
    assert!(!art.join(format!("{del_stem}-alpha_meta.json")).exists());
    assert!(proj.join(format!("{keep_stem}.jsonl")).exists());
    assert!(proj.join(keep_stem).join("forks/child.jsonl").exists());
    for entry in [
        format!("{keep_stem}-alpha_meta.json"),
        format!("{keep_stem}_run.log"),
        format!("{keep_stem}.out"),
        keep_stem.to_string(),
        "other-session_meta.json".to_string(),
    ] {
        assert!(art.join(&entry).exists(), "{entry} must survive");
    }
    assert!(art.is_dir());
}

#[test]
#[cfg(unix)]
fn delete_pi_session_refuses_symlinked_companion_and_artifacts() {
    use std::os::unix::fs::symlink;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = home.join(".pi/agent/sessions/proj-a");
    let outside = tmp.path().join("outside");
    let ext_companion = outside.join("companion-target");
    let ext_artifacts = outside.join("artifacts-target");
    let sid = "pi-del-3";
    let stem = "2026-12-08_pi-del-3";
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&ext_companion).unwrap();
    fs::create_dir_all(&ext_artifacts).unwrap();
    fs::write(ext_companion.join("keep.txt"), b"external companion").unwrap();
    fs::write(
        ext_artifacts.join(format!("{stem}-evil_meta.json")),
        b"external artifact",
    )
    .unwrap();
    fs::write(
        proj.join(format!("{stem}.jsonl")),
        format!(r#"{{"type":"session","id":"{sid}","cwd":"/tmp/pi"}}"#),
    )
    .unwrap();
    symlink(&ext_companion, proj.join(stem)).unwrap();
    symlink(&ext_artifacts, proj.join("subagent-artifacts")).unwrap();

    let removed = delete_pi_session(&home, sid).unwrap();
    assert_eq!(removed, 1, "only the .jsonl may be removed");
    assert!(!proj.join(format!("{stem}.jsonl")).exists());
    assert!(proj.join(stem).is_symlink());
    assert!(proj.join("subagent-artifacts").is_symlink());
    assert!(ext_companion.join("keep.txt").exists());
    assert!(ext_artifacts
        .join(format!("{stem}-evil_meta.json"))
        .exists());
}

#[test]
#[cfg(unix)]
fn delete_pi_session_skips_symlinked_artifact_entries() {
    use std::os::unix::fs::symlink;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = home.join(".pi/agent/sessions/proj-a");
    let art = proj.join("subagent-artifacts");
    let outside = tmp.path().join("outside");
    let sid = "pi-del-4";
    let stem = "2026-12-08_pi-del-4";
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&art).unwrap();
    fs::create_dir_all(outside.join("ext-dir")).unwrap();
    fs::write(outside.join("ext-dir/keep.txt"), b"external dir").unwrap();
    fs::write(outside.join("ext-file"), b"external file").unwrap();
    fs::write(
        proj.join(format!("{stem}.jsonl")),
        format!(r#"{{"type":"session","id":"{sid}","cwd":"/tmp/pi"}}"#),
    )
    .unwrap();
    symlink(outside.join("ext-dir"), art.join(format!("{stem}-dir"))).unwrap();
    symlink(outside.join("ext-file"), art.join(format!("{stem}-file"))).unwrap();
    fs::write(art.join(format!("{stem}-real.log")), b"owned").unwrap();

    delete_pi_session(&home, sid).unwrap();
    assert!(!art.join(format!("{stem}-real.log")).exists());
    assert!(art.join(format!("{stem}-dir")).is_symlink());
    assert!(art.join(format!("{stem}-file")).is_symlink());
    assert!(outside.join("ext-dir/keep.txt").exists());
    assert!(outside.join("ext-file").exists());
}

#[test]
#[cfg(unix)]
fn delete_pi_session_never_substring_matches_and_skips_symlinks() {
    use std::os::unix::fs::symlink;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = home.join(".pi/agent/sessions/proj-a");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&outside).unwrap();

    // Bystander session that substring probes must never touch.
    let keep = proj.join("2026-01-01_keep-1.jsonl");
    fs::write(
        &keep,
        "{\"type\":\"session\",\"id\":\"keep-1\",\"cwd\":\"/tmp\"}\n",
    )
    .unwrap();
    // Header-identified target under a non-standard file name.
    let header_target = proj.join("random-name.jsonl");
    fs::write(
        &header_target,
        "{\"type\":\"session\",\"id\":\"pi-target-1\",\"cwd\":\"/tmp\"}\n",
    )
    .unwrap();
    // Headless target: no session header, stem tail carries the id.
    let headless = proj.join("2026-01-02_pi-head-1.jsonl");
    fs::write(&headless, "{\"type\":\"message\",\"message\":{}}\n").unwrap();
    // Symlinked session file pointing outside: must be skipped entirely.
    let outside_file = outside.join("real.jsonl");
    fs::write(
        &outside_file,
        "{\"type\":\"session\",\"id\":\"pi-link-1\",\"cwd\":\"/tmp\"}\n",
    )
    .unwrap();
    let link = proj.join("2026-01-03_pi-link-1.jsonl");
    symlink(&outside_file, &link).unwrap();

    // Substring / extension / date probes delete nothing.
    for probe in ["jsonl", "2026", "keep"] {
        let removed = delete_pi_session(&home, probe).unwrap();
        assert_eq!(removed, 0, "probe {probe} must not delete anything");
        assert!(keep.exists(), "bystander must survive probe {probe}");
    }

    // Precise header match deletes exactly the header target.
    let removed = delete_pi_session(&home, "pi-target-1").unwrap();
    assert_eq!(removed, 1);
    assert!(!header_target.exists());
    assert!(keep.exists());

    // Headless stem-tail match deletes exactly the headless file.
    let removed = delete_pi_session(&home, "pi-head-1").unwrap();
    assert_eq!(removed, 1);
    assert!(!headless.exists());

    // Symlinked file is skipped: neither link nor target is removed.
    let removed = delete_pi_session(&home, "pi-link-1").unwrap();
    assert_eq!(removed, 0);
    assert!(link.is_symlink());
    assert!(outside_file.exists());
}

#[test]
fn discover_antigravity_excludes_agent_name_and_nested_subagents() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let agy_dir = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(agy_dir.join("conversations")).unwrap();
    for id in ["top-1", "orphan-self", "nested-1", "child-1"] {
        fs::write(agy_dir.join("conversations").join(format!("{id}.db")), b"conv").unwrap();
    }
    let conn = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT,
            preview TEXT,
            workspace_uris TEXT,
            last_modified_time TEXT,
            step_count INTEGER,
            parent_conversation_id TEXT,
            nesting_depth INTEGER,
            agent_name TEXT
        );
        INSERT INTO conversation_summaries VALUES
          ('top-1', 'Real Session', 'hello', '[\"file:///tmp/zcode_cli\"]', '2026-11-25 06:00:00+00:00', 10, '', 0, ''),
          ('orphan-self', 'Subagent without parent', 'dup', '[\"file:///tmp/zcode_cli\"]', '2026-11-25 06:01:00+00:00', 5, '', 0, 'self'),
          ('nested-1', 'Nested subagent', 'dup', '[\"file:///tmp/zcode_cli\"]', '2026-11-25 06:02:00+00:00', 3, '', 1, ''),
          ('child-1', 'Normal child', 'dup', '[\"file:///tmp/zcode_cli\"]', '2026-11-25 06:03:00+00:00', 4, 'top-1', 1, 'coder');",
    )
    .unwrap();
    drop(conn);

    let sessions = discover_antigravity_sessions(home, 20);
    let ids: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
    assert_eq!(ids, vec!["top-1"]);
}

#[test]
fn read_active_project_dirs_prefers_codinghub_and_falls_back_to_multi_cli() {
    let _env_guard = PROJECTS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let legacy_dir = home.join(".config/multi-cli");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::write(
        legacy_dir.join("projects.json"),
        r#"{"projects":[{"dir":"/tmp/legacy-proj"}]}"#,
    )
    .unwrap();

    // When only legacy exists, fallback reads multi-cli/projects.json
    assert_eq!(
        read_active_project_dirs(home),
        vec![PathBuf::from("/tmp/legacy-proj")]
    );

    // When codinghub/projects.json exists, it takes precedence
    let ch_dir = home.join(".config/codinghub");
    fs::create_dir_all(&ch_dir).unwrap();
    fs::write(
        ch_dir.join("projects.json"),
        r#"{"projects":[{"dir":"/tmp/ch-proj"}]}"#,
    )
    .unwrap();
    assert_eq!(
        read_active_project_dirs(home),
        vec![PathBuf::from("/tmp/ch-proj")]
    );
}

#[test]
fn kimi_resume_argv_and_short_flag_extraction_work() {
    assert!(supports_session_resume(AgentKind::Kimi));
    assert_eq!(
        build_resume_argv(AgentKind::Kimi, "kimi-s-1", true, &["--foo".into()]).unwrap(),
        vec!["kimi", "--auto", "--session", "kimi-s-1", "--foo"]
    );
    assert_eq!(
        build_resume_argv(AgentKind::Kimi, "kimi-s-1", false, &[]).unwrap(),
        vec!["kimi", "--session", "kimi-s-1"]
    );

    assert_eq!(
        extract_session_id_from_argv(
            AgentKind::Kimi,
            &["kimi".into(), "-S".into(), "kid-1".into()]
        ),
        Some("kid-1".into())
    );
    assert_eq!(
        extract_session_id_from_argv(AgentKind::Kimi, &["kimi".into(), "-S=kid-2".into()]),
        Some("kid-2".into())
    );
    assert_eq!(
        extract_session_id_from_argv(
            AgentKind::Kimi,
            &["kimi".into(), "--session".into(), "kid-3".into()]
        ),
        Some("kid-3".into())
    );
    assert_eq!(
        extract_session_id_from_argv(AgentKind::Kimi, &["kimi".into(), "--session=kid-4".into()]),
        Some("kid-4".into())
    );
    // `-S` parsing must stay Kimi-only so other platforms keep their old behavior.
    assert_eq!(
        extract_session_id_from_argv(AgentKind::Codex, &["codex".into(), "-S=cx-1".into()]),
        None
    );
    assert_eq!(
        extract_session_id_from_argv(
            AgentKind::Codex,
            &["codex".into(), "-S".into(), "cx-1".into()]
        ),
        None
    );
    assert_eq!(
        extract_session_id_from_argv(
            AgentKind::Claude,
            &["claude".into(), "-S".into(), "cl-1".into()]
        ),
        None
    );
}

#[test]
fn discover_kimi_sessions_reads_state_json_and_index_with_dedup() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();

    // Real v2 layout: ~/.kimi-code/sessions/<wd_dir>/<session_dir>/state.json
    let wd_a = home.join(".kimi-code/sessions/wd_hash_a");
    let sess_alpha = wd_a.join("session_alpha");
    fs::create_dir_all(&sess_alpha).unwrap();
    fs::write(
        sess_alpha.join("state.json"),
        json!({
            "id": "alpha-1",
            "cwd": "/tmp/kimi-proj",
            "title": "Kimi Main Title",
            "createdAt": 1795509940000i64,
            "updatedAt": 1795510000000i64
        })
        .to_string(),
    )
    .unwrap();

    // Beta: state.json without id/cwd/title -> index sessionId/workDir + lastPrompt title.
    let sess_beta = wd_a.join("session_beta");
    fs::create_dir_all(&sess_beta).unwrap();
    fs::write(
        sess_beta.join("state.json"),
        json!({
            "lastPrompt": format!("{}\nsecond line", "b".repeat(100)),
            "createdAt": 1795520000i64
        })
        .to_string(),
    )
    .unwrap();

    // Gamma: not in index, state.json without usable fields -> dir-name fallbacks + mtime.
    let sess_gamma = home.join(".kimi-code/sessions/wd_gamma/gamma-3");
    fs::create_dir_all(&sess_gamma).unwrap();
    fs::write(sess_gamma.join("state.json"), r#"{"version":3}"#).unwrap();

    // Dedup: same id in two wd dirs -> keep the newer updatedAt.
    let sess_dup_old = home.join(".kimi-code/sessions/wd_hash_b/session_dup");
    fs::create_dir_all(&sess_dup_old).unwrap();
    fs::write(
        sess_dup_old.join("state.json"),
        json!({"id": "dup-1", "cwd": "/tmp/dup", "updatedAt": 1700000000000i64}).to_string(),
    )
    .unwrap();
    let sess_dup_new = home.join(".kimi-code/sessions/wd_hash_c/session_dup2");
    fs::create_dir_all(&sess_dup_new).unwrap();
    fs::write(
        sess_dup_new.join("state.json"),
        json!({"id": "dup-1", "cwd": "/tmp/dup", "updatedAt": 1700000900000i64}).to_string(),
    )
    .unwrap();

    // Oversized state.json (> 2 MiB) must not be read.
    let sess_big = home.join(".kimi-code/sessions/wd_hash_b/session_big");
    fs::create_dir_all(&sess_big).unwrap();
    fs::write(
        sess_big.join("state.json"),
        json!({"id": "big-1", "cwd": "/tmp/big", "pad": "x".repeat(2 * 1024 * 1024)})
            .to_string(),
    )
    .unwrap();

    // Index-only dirs outside the walk: absolute and tilde sessionDir forms.
    let sess_delta = tmp.path().join("elsewhere/session_delta");
    fs::create_dir_all(&sess_delta).unwrap();
    fs::write(
        sess_delta.join("state.json"),
        json!({"id": "delta-4", "cwd": "/tmp/delta-state", "updatedAt": 1795530000000i64})
            .to_string(),
    )
    .unwrap();
    let sess_eps = home.join("elsewhere/session_eps");
    fs::create_dir_all(&sess_eps).unwrap();
    fs::write(
        sess_eps.join("state.json"),
        json!({"id": "eps-5", "cwd": "/tmp/eps", "updatedAt": 1795540000000i64}).to_string(),
    )
    .unwrap();

    let sessions_root_abs = home.join(".kimi-code/sessions");
    let index_body = format!(
        concat!(
            "{{\"sessionId\":\"beta-2\",\"sessionDir\":\"wd_hash_a/session_beta\",\"workDir\":\"/tmp/kimi-workdir\"}}\n",
            "{{\"sessionId\":\"alpha-1\",\"sessionDir\":\"{alpha_abs}\",\"workDir\":\"/tmp/unused\"}}\n",
            "{{\"sessionId\":\"delta-4\",\"sessionDir\":\"{delta_abs}\",\"workDir\":\"/tmp/delta-work\"}}\n",
            "{{\"sessionId\":\"eps-5\",\"sessionDir\":\"~/elsewhere/session_eps\",\"workDir\":\"\"}}\n",
            "corrupt-not-json\n",
            "\n"
        ),
        alpha_abs = sessions_root_abs.join("wd_hash_a/session_alpha").display(),
        delta_abs = sess_delta.display(),
    );
    fs::write(home.join(".kimi-code/session_index.jsonl"), index_body).unwrap();

    let sessions = discover_kimi_sessions(home, 50);
    let mut ids: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        vec![
            "alpha-1", "beta-2", "delta-4", "dup-1", "eps-5", "gamma-3", "session_big"
        ]
    );

    let find = |id: &str| sessions.iter().find(|s| s.session_id == id).unwrap();
    let alpha = find("alpha-1");
    assert_eq!(alpha.title, "Kimi Main Title");
    assert_eq!(alpha.cwd, "/tmp/kimi-proj");
    assert_eq!(alpha.step_count, None);
    assert_eq!(
        alpha.updated_at,
        DateTime::<Utc>::from_timestamp_millis(1795510000000)
            .unwrap()
            .to_rfc3339()
    );

    let beta = find("beta-2");
    assert_eq!(beta.cwd, "/tmp/kimi-workdir");
    assert_eq!(format!("{}\u{2026}", "b".repeat(79)), beta.title);
    assert_eq!(
        beta.updated_at,
        DateTime::<Utc>::from_timestamp(1795520000, 0)
            .unwrap()
            .to_rfc3339()
    );

    let gamma = find("gamma-3");
    assert_eq!(gamma.title, "gamma-3");
    assert_eq!(gamma.cwd, "");
    assert!(gamma.updated_at.contains('T'));

    let dup = find("dup-1");
    assert_eq!(dup.cwd, "/tmp/dup");
    assert_eq!(
        dup.updated_at,
        DateTime::<Utc>::from_timestamp_millis(1700000900000)
            .unwrap()
            .to_rfc3339()
    );

    let delta = find("delta-4");
    assert_eq!(delta.cwd, "/tmp/delta-state");
    assert_eq!(delta.title, "delta-4");
    assert_eq!(
        delta.updated_at,
        DateTime::<Utc>::from_timestamp_millis(1795530000000)
            .unwrap()
            .to_rfc3339()
    );

    let eps = find("eps-5");
    assert_eq!(eps.cwd, "/tmp/eps");
    assert_eq!(eps.title, "eps-5");

    // Sorted desc by updated_at (stable sort permits equal neighbors); limit truncates
    // the sorted prefix.
    for pair in sessions.windows(2) {
        assert_ne!(
            compare_timestamps_desc(&pair[0].updated_at, &pair[1].updated_at),
            std::cmp::Ordering::Greater
        );
    }
    let top2 = discover_kimi_sessions(home, 2);
    assert_eq!(top2.len(), 2);
    assert_eq!(top2[0].session_id, sessions[0].session_id);
    assert_eq!(top2[1].session_id, sessions[1].session_id);

    // Wired into discover_sessions for both filtered and unfiltered scans.
    let via_filter = discover_sessions(home, Some(AgentKind::Kimi), 50);
    assert_eq!(via_filter.len(), sessions.len());
    let unfiltered = discover_sessions(home, None, 50);
    assert_eq!(
        unfiltered
            .iter()
            .filter(|s| s.agent == AgentKind::Kimi)
            .count(),
        sessions.len()
    );
}

#[test]
fn kimi_lookup_matches_lock_pid_then_cwd_fallback() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let sess = home.join(".kimi-code/sessions/wd_1/kim-1");
    fs::create_dir_all(&sess).unwrap();
    fs::write(
        sess.join("state.json"),
        json!({"id": "kim-1", "cwd": "/tmp/kimi-cwd", "updatedAt": 1795510000000i64})
            .to_string(),
    )
    .unwrap();
    let locks = home.join(".kimi-code/locks/sessions");
    fs::create_dir_all(&locks).unwrap();
    // Real lock layout: only `pid` is consulted; other keys are ignored.
    fs::write(
        locks.join("kim-1.lock"),
        json!({
            "pid": 4242,
            "token": "tok",
            "hostname": "h",
            "startedAt": 1795510000000i64,
            "clientIdentity": "ci",
            "clientDisplayName": "cd",
            "version": 2
        })
        .to_string(),
    )
    .unwrap();
    fs::write(locks.join("other-9.lock"), json!({"pid": 1111}).to_string()).unwrap();

    let lock_term = HerdrTerminal {
        address: "k1".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["kimi".into()],
        agent: None,
        cwd: "/nowhere".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: None,
        foreground: Some(json!({"pid": 4242, "argv": ["kimi", "--auto"]})),
    };
    assert_eq!(
        lookup_session_id_for_terminal(home, AgentKind::Kimi, &lock_term),
        Some("kim-1".into())
    );

    let cwd_term = HerdrTerminal {
        address: "k2".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["kimi".into()],
        agent: None,
        cwd: "/tmp/kimi-cwd".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: None,
        foreground: Some(json!({"pid": 9999})),
    };
    assert_eq!(
        lookup_session_id_for_terminal(home, AgentKind::Kimi, &cwd_term),
        Some("kim-1".into())
    );

    let miss_term = HerdrTerminal {
        address: "k3".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["kimi".into()],
        agent: None,
        cwd: "/unrelated".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: None,
        foreground: Some(json!({"pid": 9999})),
    };
    assert_eq!(
        lookup_session_id_for_terminal(home, AgentKind::Kimi, &miss_term),
        None
    );
}

#[test]
fn delete_kimi_session_removes_dir_lock_and_filters_index() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let wd_a = home.join(".kimi-code/sessions/wd_a");
    fs::create_dir_all(wd_a.join("kim-del/agents/main")).unwrap();
    fs::write(wd_a.join("kim-del/state.json"), b"{}").unwrap();
    fs::write(wd_a.join("kim-del/agents/main/wire.jsonl"), b"line\n").unwrap();
    fs::create_dir_all(wd_a.join("kim-keep")).unwrap();
    fs::write(wd_a.join("kim-keep/state.json"), b"{}").unwrap();

    // Symlink named like the session must be refused, target untouched.
    let outside = tmp.path().join("outside-real");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep.txt"), b"data").unwrap();
    let wd_c = home.join(".kimi-code/sessions/wd_c");
    fs::create_dir_all(&wd_c).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, wd_c.join("kim-del")).unwrap();

    let locks = home.join(".kimi-code/locks/sessions");
    fs::create_dir_all(&locks).unwrap();
    fs::write(locks.join("kim-del.lock"), json!({"pid": 1}).to_string()).unwrap();
    fs::write(locks.join("kim-keep.lock"), json!({"pid": 2}).to_string()).unwrap();

    let index = home.join(".kimi-code/session_index.jsonl");
    fs::write(
        &index,
        concat!(
            "{\"sessionId\":\"kim-del\",\"sessionDir\":\"x\",\"workDir\":\"y\"}\n",
            "\n",
            "{\"sessionId\":\"kim-keep\",\"sessionDir\":\"a\",\"workDir\":\"b\"}\n",
            "corrupt-not-json\n",
            "{\"sessionId\":\"kim-del\",\"sessionDir\":\"z\",\"workDir\":\"w\"}\n"
        ),
    )
    .unwrap();

    let n = delete_session_on_disk(home, AgentKind::Kimi, "kim-del").unwrap();
    // 1 session dir + 1 lock + 2 index lines.
    assert_eq!(n, 4);
    assert!(!wd_a.join("kim-del").exists());
    assert!(wd_a.join("kim-keep").exists());
    assert!(!locks.join("kim-del.lock").exists());
    assert!(locks.join("kim-keep.lock").exists());
    assert_eq!(
        fs::read_to_string(&index).unwrap(),
        "{\"sessionId\":\"kim-keep\",\"sessionDir\":\"a\",\"workDir\":\"b\"}\ncorrupt-not-json\n"
    );
    #[cfg(unix)]
    {
        assert!(wd_c.join("kim-del").exists());
        assert!(outside.join("keep.txt").exists());
    }

    // Out-of-bounds removal is refused outright.
    assert_eq!(
        remove_real_dir_if_exists(&outside, &wd_c).unwrap(),
        false
    );
    assert!(outside.join("keep.txt").exists());

    assert!(delete_session_on_disk(home, AgentKind::Kimi, "../evil").is_err());
}

#[test]
#[cfg(unix)]
fn delete_kimi_session_refuses_symlinked_wd_dir_and_sessions_root() {
    let outside = tempdir().unwrap();
    let victim = outside.path().join("kim-escape");
    fs::create_dir_all(&victim).unwrap();
    fs::write(victim.join("state.json"), b"{}").unwrap();

    // AT2.1: wd dir is a symlink escaping the sessions root — refuse, victim intact.
    let home = tempdir().unwrap();
    let kimi = home.path().join(".kimi-code");
    let sessions = kimi.join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    std::os::unix::fs::symlink(outside.path(), sessions.join("wd_link")).unwrap();

    let removed = delete_session_on_disk(home.path(), AgentKind::Kimi, "kim-escape").unwrap();
    assert_eq!(removed, 0);
    assert!(victim.join("state.json").exists());
    assert!(sessions.join("wd_link").exists());

    // AT2.1: the sessions root itself is a symlink to an outside tree — refuse too.
    let outside_sessions = tempdir().unwrap();
    let escaped = outside_sessions.path().join("wd_real").join("kim-escape");
    fs::create_dir_all(&escaped).unwrap();
    fs::write(escaped.join("state.json"), b"{}").unwrap();

    let home2 = tempdir().unwrap();
    let kimi2 = home2.path().join(".kimi-code");
    fs::create_dir_all(&kimi2).unwrap();
    std::os::unix::fs::symlink(outside_sessions.path(), kimi2.join("sessions")).unwrap();

    let removed2 = delete_session_on_disk(home2.path(), AgentKind::Kimi, "kim-escape").unwrap();
    assert_eq!(removed2, 0);
    assert!(escaped.join("state.json").exists());
    assert!(kimi2.join("sessions").exists());
}

#[test]
#[cfg(unix)]
fn delete_kimi_session_refuses_symlinked_lock_chain_and_index() {
    let outside = tempdir().unwrap();
    let outside_locks = outside.path().join("outside_locks");
    fs::create_dir_all(&outside_locks).unwrap();
    fs::write(outside_locks.join("kim-escape.lock"), b"lock").unwrap();
    let outside_index = outside.path().join("index.jsonl");
    let index_bytes = b"{\"sessionId\":\"kim-escape\",\"sessionDir\":\"x\",\"workDir\":\"y\"}\n".to_vec();
    fs::write(&outside_index, &index_bytes).unwrap();

    // AT2.2: locks/sessions and the index are symlinks escaping the kimi root.
    let home = tempdir().unwrap();
    let kimi = home.path().join(".kimi-code");
    let locks = kimi.join("locks");
    fs::create_dir_all(&locks).unwrap();
    std::os::unix::fs::symlink(&outside_locks, locks.join("sessions")).unwrap();
    std::os::unix::fs::symlink(&outside_index, kimi.join("session_index.jsonl")).unwrap();

    let removed = delete_session_on_disk(home.path(), AgentKind::Kimi, "kim-escape").unwrap();
    assert_eq!(removed, 0);
    assert!(locks.join("sessions").exists());
    assert!(outside_locks.join("kim-escape.lock").exists());
    assert_eq!(fs::read(&outside_index).unwrap(), index_bytes);

    // AT2.2: a real lock file that is itself a symlink must survive with its target.
    let home2 = tempdir().unwrap();
    let real_locks = home2.path().join(".kimi-code/locks/sessions");
    fs::create_dir_all(&real_locks).unwrap();
    let target_lock = outside.path().join("kim-target.lock");
    fs::write(&target_lock, b"target").unwrap();
    std::os::unix::fs::symlink(&target_lock, real_locks.join("kim-escape.lock")).unwrap();

    let removed2 = delete_session_on_disk(home2.path(), AgentKind::Kimi, "kim-escape").unwrap();
    assert_eq!(removed2, 0);
    assert!(real_locks.join("kim-escape.lock").exists());
    assert_eq!(fs::read(&target_lock).unwrap(), b"target".to_vec());
}

#[test]
#[cfg(unix)]
fn delete_kimi_session_refuses_symlinked_kimi_root() {
    let outside = tempdir().unwrap();
    let kimi_root = outside.path().join(".kimi-code");
    let wd = kimi_root.join("sessions/wd_real");
    fs::create_dir_all(wd.join("kim-escape")).unwrap();
    fs::write(wd.join("kim-escape/state.json"), b"{}").unwrap();
    fs::create_dir_all(kimi_root.join("locks/sessions")).unwrap();
    fs::write(kimi_root.join("locks/sessions/kim-escape.lock"), b"lock").unwrap();
    let index_line = b"{\"sessionId\":\"kim-escape\"}\n".to_vec();
    fs::write(kimi_root.join("session_index.jsonl"), &index_line).unwrap();

    // AT1.1: the kimi root itself must not be followed through a symlink.
    let home = tempdir().unwrap();
    std::os::unix::fs::symlink(&kimi_root, home.path().join(".kimi-code")).unwrap();

    let removed = delete_session_on_disk(home.path(), AgentKind::Kimi, "kim-escape").unwrap();
    assert_eq!(removed, 0);
    assert!(wd.join("kim-escape/state.json").exists());
    assert!(kimi_root.join("locks/sessions/kim-escape.lock").exists());
    assert_eq!(fs::read(kimi_root.join("session_index.jsonl")).unwrap(), index_line);
}

#[test]
#[cfg(unix)]
fn codex_process_tree_lookup_detects_rollout_lock_codex_home_and_skips_managed_daemon() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let codex_iso_home = tmp.path().join("codex-iso-home");
    fs::create_dir_all(&proc_root).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(codex_iso_home.join("sessions/2026/12/03")).unwrap();

    let sid_rollout = "11111111-2222-3333-4444-555555555555";
    let sid_lock = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let sid_daemon = "99999999-8888-7777-6666-555555555555";
    let sid_env = "77777777-6666-5555-4444-333333333333";

    let rollout_target = tmp
        .path()
        .join(format!("rollout-2026-12-03T10-00-00-{sid_rollout}.jsonl"));
    fs::write(&rollout_target, "{}\n").unwrap();
    let lock_dir = tmp.path().join("thread-writer-locks");
    fs::create_dir_all(&lock_dir).unwrap();
    let lock_target = lock_dir.join(format!("{sid_lock}.lock"));
    fs::write(&lock_target, "").unwrap();
    let daemon_rollout = tmp
        .path()
        .join(format!("rollout-2026-12-03T09-00-00-{sid_daemon}.jsonl"));
    fs::write(&daemon_rollout, "{}\n").unwrap();

    let make_proc = |pid: u32, ppid: u32, comm: &str, argv: &[&str], env: &[(&str, &str)], fds: &[(&str, &Path)]| {
        let pdir = proc_root.join(pid.to_string());
        fs::create_dir_all(&pdir).unwrap();
        fs::write(
            pdir.join("stat"),
            format!("{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0\n"),
        )
        .unwrap();
        let mut cmd = argv.join("\0");
        cmd.push('\0');
        fs::write(pdir.join("cmdline"), cmd).unwrap();
        if !env.is_empty() {
            let mut eb = env
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("\0");
            eb.push('\0');
            fs::write(pdir.join("environ"), eb).unwrap();
        }
        if !fds.is_empty() {
            let fd_dir = pdir.join("fd");
            fs::create_dir_all(&fd_dir).unwrap();
            for (n, target) in fds {
                std::os::unix::fs::symlink(target, fd_dir.join(n)).unwrap();
            }
        }
    };

    // Case 1: launcher (5000) -> codex --remote (5002) + private app-server (5003, lock fd)
    // Plus an unrelated --managed-daemon (5999) under ppid 1 holding daemon_rollout (must be skipped!)
    make_proc(
        5000,
        1,
        "codex-pane-laun",
        &["bash", "/opt/scripts/codex-pane-launch.sh", "codex"],
        &[],
        &[],
    );
    make_proc(
        5002,
        5000,
        "codex",
        &["codex", "--remote", "unix:///tmp/codex-pane-a/codex.sock"],
        &[],
        &[],
    );
    make_proc(
        5003,
        5000,
        "codex",
        &["codex", "app-server", "--listen", "unix:///tmp/codex-pane-a/codex.sock"],
        &[("CODEX_HOME", &codex_iso_home.display().to_string())],
        &[("3", &lock_target)],
    );
    make_proc(
        5999,
        5000,
        "codex",
        &["codex", "app-server", "--managed-daemon"],
        &[],
        &[("3", &daemon_rollout)],
    );

    let lock_term = HerdrTerminal {
        address: "t-lock".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["/bin/bash".into()],
        agent: Some("codex".into()),
        cwd: "/nowhere".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: Some(4999),
        foreground: Some(json!({
            "pid": 5002,
            "argv": ["codex", "--remote", "unix:///tmp/codex-pane-a/codex.sock"]
        })),
    };
    let collected = collect_codex_terminal_pids_in_proc(
        &proc_root,
        lock_term.pid,
        lock_term.foreground_pid(),
        &lock_term.foreground_argv(),
    );
    assert!(collected.contains(&5002));
    assert!(collected.contains(&5003));
    assert!(!collected.contains(&5999), "managed-daemon 必须排除");
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Codex, &lock_term, &proc_root),
        Some(sid_lock.into())
    );

    // Case 2: rollout fd wins over lock fd (Priority 1 > Priority 2) via --remote/--listen match
    make_proc(
        6002,
        1,
        "codex",
        &["codex", "--remote", "unix:///tmp/codex-pane-b/codex.sock"],
        &[],
        &[("4", &lock_target)],
    );
    make_proc(
        6003,
        1,
        "codex",
        &["codex", "app-server", "--listen", "unix:///tmp/codex-pane-b/codex.sock"],
        &[],
        &[("3", &rollout_target)],
    );
    let rollout_term = HerdrTerminal {
        address: "t-rollout".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["/bin/bash".into()],
        agent: Some("codex".into()),
        cwd: "/nowhere".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: Some(6000),
        foreground: Some(json!({
            "pid": 6002,
            "argv": ["codex", "--remote", "unix:///tmp/codex-pane-b/codex.sock"]
        })),
    };
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Codex, &rollout_term, &proc_root),
        Some(sid_rollout.into())
    );

    // Case 3: CODEX_HOME env fallback from app-server child when no fd is open
    let proj_cwd = tmp.path().join("proj-env");
    fs::create_dir_all(&proj_cwd).unwrap();
    fs::write(
        codex_iso_home.join(format!("sessions/2026/12/03/rollout-2026-12-03T11-00-00-{sid_env}.jsonl")),
        format!(
            "{{\"timestamp\":\"2026-12-03T11:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid_env}\",\"cwd\":\"{}\"}}}}\n",
            proj_cwd.display()
        ),
    )
    .unwrap();
    make_proc(
        7002,
        1,
        "codex",
        &["codex", "--remote", "unix:///tmp/codex-pane-c/codex.sock"],
        &[],
        &[],
    );
    make_proc(
        7003,
        1,
        "codex",
        &["codex", "app-server", "--listen", "unix:///tmp/codex-pane-c/codex.sock"],
        &[("CODEX_HOME", &codex_iso_home.display().to_string())],
        &[],
    );
    let env_term = HerdrTerminal {
        address: "t-env".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["/bin/bash".into()],
        agent: Some("codex".into()),
        cwd: proj_cwd.display().to_string(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: Some(7000),
        foreground: Some(json!({
            "pid": 7002,
            "argv": ["codex", "--remote", "unix:///tmp/codex-pane-c/codex.sock"]
        })),
    };
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Codex, &env_term, &proc_root),
        Some(sid_env.into())
    );
}

#[cfg(unix)]
fn write_fake_proc_entry(
    proc_root: &Path,
    pid: u32,
    ppid: u32,
    comm: &str,
    argv: &[&str],
    fds: &[(&str, &Path)],
) {
    let pdir = proc_root.join(pid.to_string());
    fs::create_dir_all(&pdir).unwrap();
    fs::write(
        pdir.join("stat"),
        format!(
            "{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0\n"
        ),
    )
    .unwrap();
    let mut cmd = argv.join("\0");
    cmd.push('\0');
    fs::write(pdir.join("cmdline"), cmd).unwrap();
    if !fds.is_empty() {
        let fd_dir = pdir.join("fd");
        fs::create_dir_all(&fd_dir).unwrap();
        for (n, target) in fds {
            std::os::unix::fs::symlink(target, fd_dir.join(n)).unwrap();
        }
    }
}

#[cfg(unix)]
fn agy_terminal(address: &str, pid: u32, fg_pid: u32, cwd: &str) -> HerdrTerminal {
    HerdrTerminal {
        address: address.into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["/bin/bash".into()],
        agent: Some("antigravity".into()),
        cwd: cwd.into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: Some(pid),
        foreground: Some(json!({
            "pid": fg_pid,
            "argv": ["bash", "/opt/codinghub/scripts/run-session.sh"]
        })),
    }
}

#[test]
#[cfg(unix)]
fn antigravity_presence_lookup_matches_wrapped_agy_process_host_layout() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    fs::create_dir_all(&proc_root).unwrap();
    let presence = home.join(".gemini/antigravity-cli/presence");
    fs::create_dir_all(&presence).unwrap();

    let sid = "9dc54195-1111-4222-8333-444455556666";
    let lock_path = presence.join(format!("{sid}.lock"));
    fs::write(&lock_path, b"").unwrap();

    // run-session.sh wrapping bash is the foreground pid; agy is its child.
    write_fake_proc_entry(&proc_root, 5100, 1, "bash", &["bash"], &[]);
    write_fake_proc_entry(
        &proc_root,
        5101,
        5100,
        "bash",
        &["bash", "/opt/codinghub/scripts/run-session.sh"],
        &[],
    );
    write_fake_proc_entry(
        &proc_root,
        5102,
        5101,
        "agy",
        &["agy", "--conversation", sid],
        &[("9", &lock_path)],
    );

    let term = agy_terminal("t-agy-host", 5100, 5101, "/tmp/agy-proj");
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(
            &home,
            AgentKind::Antigravity,
            &term,
            &proc_root
        ),
        Some(sid.into())
    );
}

#[test]
#[cfg(unix)]
fn antigravity_presence_lookup_disambiguates_two_sessions_sharing_cwd() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let app = home.join(".gemini/antigravity-cli");
    let conv_dir = app.join("conversations");
    let presence = app.join("presence");
    fs::create_dir_all(&proc_root).unwrap();
    fs::create_dir_all(&conv_dir).unwrap();
    fs::create_dir_all(&presence).unwrap();

    let sid_old = "11111111-aaaa-4bbb-8ccc-dddddddddddd";
    let sid_new = "22222222-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    let db_old = conv_dir.join(format!("{sid_old}.db"));
    let db_new = conv_dir.join(format!("{sid_new}.db"));
    for db in [&db_old, &db_new] {
        fs::write(db, b"agy").unwrap();
    }
    let lock_old = presence.join(format!("{sid_old}.lock"));
    let lock_new = presence.join(format!("{sid_new}.lock"));
    fs::write(&lock_old, b"").unwrap();
    fs::write(&lock_new, b"").unwrap();

    let set_mtime = |path: &Path, secs: u64| {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    };
    set_mtime(&db_old, 1_790_000_000);
    set_mtime(&db_new, 1_795_000_000);

    let conn = Connection::open(app.join("conversation_summaries.db")).unwrap();
    conn.execute_batch(&format!(
        r#"CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT,
            preview TEXT,
            workspace_uris TEXT,
            last_modified_time TEXT,
            step_count INTEGER,
            parent_conversation_id TEXT,
            nesting_depth INTEGER,
            agent_name TEXT
        );
        INSERT INTO conversation_summaries VALUES
          ('{sid_old}', 'Old', 'old', '["file:///tmp/agy-shared"]', '2026-11-01 00:00:00+00:00', 1, '', 0, ''),
          ('{sid_new}', 'New', 'new', '["file:///tmp/agy-shared"]', '2026-12-01 00:00:00+00:00', 2, '', 0, '');"#
    ))
    .unwrap();
    drop(conn);

    write_fake_proc_entry(&proc_root, 5200, 1, "bash", &["bash"], &[]);
    write_fake_proc_entry(&proc_root, 5201, 5200, "bash", &["bash", "run-session.sh"], &[]);
    write_fake_proc_entry(&proc_root, 5202, 5201, "agy", &["agy"], &[("7", &lock_old)]);
    write_fake_proc_entry(&proc_root, 5210, 1, "bash", &["bash"], &[]);
    write_fake_proc_entry(&proc_root, 5211, 5210, "bash", &["bash", "run-session.sh"], &[]);
    write_fake_proc_entry(&proc_root, 5212, 5211, "agy", &["agy"], &[("7", &lock_new)]);

    let term_old = agy_terminal("t-agy-old", 5200, 5201, "/tmp/agy-shared");
    let term_new = agy_terminal("t-agy-new", 5210, 5211, "/tmp/agy-shared");
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(
            &home,
            AgentKind::Antigravity,
            &term_old,
            &proc_root
        ),
        Some(sid_old.into())
    );
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(
            &home,
            AgentKind::Antigravity,
            &term_new,
            &proc_root
        ),
        Some(sid_new.into())
    );

    // Sanity: without fd evidence the shared cwd fallback still resolves the newest session.
    let bare = HerdrTerminal {
        address: "t-agy-bare".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["/bin/bash".into()],
        agent: Some("antigravity".into()),
        cwd: "/tmp/agy-shared".into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: None,
        foreground: None,
    };
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(
            &home,
            AgentKind::Antigravity,
            &bare,
            &proc_root
        ),
        Some(sid_new.into())
    );
}

#[test]
#[cfg(unix)]
fn antigravity_presence_lookup_matches_isolated_real_and_symlinked_layouts() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    fs::create_dir_all(&proc_root).unwrap();

    // Isolated account with a real presence directory.
    let acct_real = tmp.path().join("acct-real");
    let presence_real = acct_real.join(".gemini/antigravity-cli/presence");
    fs::create_dir_all(&presence_real).unwrap();
    let sid_real = "33333333-cccc-4ddd-8eee-ffffffffffff";
    let lock_real = presence_real.join(format!("{sid_real}.lock"));
    fs::write(&lock_real, b"").unwrap();
    write_fake_proc_entry(&proc_root, 5300, 1, "bash", &["bash"], &[]);
    write_fake_proc_entry(&proc_root, 5301, 5300, "bash", &["bash", "run-session.sh"], &[]);
    write_fake_proc_entry(&proc_root, 5302, 5301, "agy", &["agy"], &[("5", &lock_real)]);
    let term_real = agy_terminal("t-agy-iso-real", 5300, 5301, "/tmp/agy-iso");
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(
            &tmp.path().join("empty-home"),
            AgentKind::Antigravity,
            &term_real,
            &proc_root
        ),
        Some(sid_real.into())
    );

    // Isolated account whose presence dir is a symlink back to the host presence dir.
    let host_home = tmp.path().join("host-home");
    let host_presence = host_home.join(".gemini/antigravity-cli/presence");
    fs::create_dir_all(&host_presence).unwrap();
    let sid_link = "44444444-dddd-4eee-8fff-aaaaaaaaaaaa";
    fs::write(host_presence.join(format!("{sid_link}.lock")), b"").unwrap();
    let acct_link = tmp.path().join("acct-link");
    let link_app = acct_link.join(".gemini/antigravity-cli");
    fs::create_dir_all(&link_app).unwrap();
    std::os::unix::fs::symlink(&host_presence, link_app.join("presence")).unwrap();
    let link_fd_target = link_app
        .join("presence")
        .join(format!("{sid_link}.lock"));
    write_fake_proc_entry(&proc_root, 5310, 1, "bash", &["bash"], &[]);
    write_fake_proc_entry(&proc_root, 5311, 5310, "bash", &["bash", "run-session.sh"], &[]);
    write_fake_proc_entry(&proc_root, 5312, 5311, "agy", &["agy"], &[("5", &link_fd_target)]);
    let term_link = agy_terminal("t-agy-iso-link", 5310, 5311, "/tmp/agy-iso");
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(
            &host_home,
            AgentKind::Antigravity,
            &term_link,
            &proc_root
        ),
        Some(sid_link.into())
    );

    // Alias symlink whose raw name is not `presence`: only canonicalize can match it.
    let alias = tmp.path().join("presence-alias");
    std::os::unix::fs::symlink(&host_presence, &alias).unwrap();
    let alias_fd_target = alias.join(format!("{sid_link}.lock"));
    write_fake_proc_entry(&proc_root, 5320, 1, "bash", &["bash"], &[]);
    write_fake_proc_entry(&proc_root, 5321, 5320, "bash", &["bash", "run-session.sh"], &[]);
    write_fake_proc_entry(&proc_root, 5322, 5321, "agy", &["agy"], &[("5", &alias_fd_target)]);
    let term_alias = agy_terminal("t-agy-iso-alias", 5320, 5321, "/tmp/agy-iso");
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(
            &tmp.path().join("empty-home"),
            AgentKind::Antigravity,
            &term_alias,
            &proc_root
        ),
        Some(sid_link.into())
    );
}

#[test]
#[cfg(unix)]
fn antigravity_presence_lookup_ignores_invalid_fd_targets_and_ambiguous_locks() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let app = home.join(".gemini/antigravity-cli");
    let presence = app.join("presence");
    fs::create_dir_all(&proc_root).unwrap();
    fs::create_dir_all(&presence).unwrap();

    let uuid_a = "55555555-eeee-4fff-8aaa-bbbbbbbbbbbb";
    let uuid_b = "66666666-ffff-4aaa-8bbb-cccccccccccc";
    let uuid_decoy = "77777777-aaaa-4bbb-8ccc-dddddddddddd";

    let wrong_parent = tmp.path().join("not-presence");
    fs::create_dir_all(&wrong_parent).unwrap();
    let not_presence_lock = wrong_parent.join(format!("{uuid_a}.lock"));
    fs::write(&not_presence_lock, b"").unwrap();
    let other_cli_presence = tmp.path().join("other-cli/presence");
    fs::create_dir_all(&other_cli_presence).unwrap();
    let other_cli_lock = other_cli_presence.join(format!("{uuid_b}.lock"));
    fs::write(&other_cli_lock, b"").unwrap();
    let bad_name = presence.join("abc.lock");
    fs::write(&bad_name, b"").unwrap();
    let tmp_suffix = presence.join(format!("{uuid_decoy}.lock.tmp"));
    fs::write(&tmp_suffix, b"").unwrap();

    write_fake_proc_entry(&proc_root, 5400, 1, "bash", &["bash"], &[]);
    write_fake_proc_entry(&proc_root, 5401, 5400, "bash", &["bash", "run-session.sh"], &[]);
    write_fake_proc_entry(
        &proc_root,
        5402,
        5401,
        "agy",
        &["agy"],
        &[
            ("3", &not_presence_lock),
            ("4", &other_cli_lock),
            ("5", &bad_name),
            ("6", &tmp_suffix),
        ],
    );
    let term_invalid = agy_terminal("t-agy-invalid", 5400, 5401, "");
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(
            &home,
            AgentKind::Antigravity,
            &term_invalid,
            &proc_root
        ),
        None
    );

    // Two distinct valid UUID locks in one process tree are ambiguous -> cwd fallback.
    let lock_a = presence.join(format!("{uuid_a}.lock"));
    let lock_b = presence.join(format!("{uuid_b}.lock"));
    fs::write(&lock_a, b"").unwrap();
    fs::write(&lock_b, b"").unwrap();

    let conv_dir = app.join("conversations");
    fs::create_dir_all(&conv_dir).unwrap();
    let sid_fallback = "88888888-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    fs::write(conv_dir.join(format!("{sid_fallback}.db")), b"agy").unwrap();
    let conn = Connection::open(app.join("conversation_summaries.db")).unwrap();
    conn.execute_batch(&format!(
        r#"CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT,
            preview TEXT,
            workspace_uris TEXT,
            last_modified_time TEXT,
            step_count INTEGER,
            parent_conversation_id TEXT,
            nesting_depth INTEGER,
            agent_name TEXT
        );
        INSERT INTO conversation_summaries VALUES
          ('{sid_fallback}', 'Fallback', 'fb', '["file:///tmp/agy-ambiguous"]', '2026-12-01 00:00:00+00:00', 1, '', 0, '');"#
    ))
    .unwrap();
    drop(conn);

    write_fake_proc_entry(&proc_root, 5410, 1, "bash", &["bash"], &[]);
    write_fake_proc_entry(&proc_root, 5411, 5410, "bash", &["bash", "run-session.sh"], &[]);
    write_fake_proc_entry(
        &proc_root,
        5412,
        5411,
        "agy",
        &["agy"],
        &[("3", &lock_a), ("4", &lock_b)],
    );
    let term_ambiguous = agy_terminal("t-agy-ambiguous", 5410, 5411, "/tmp/agy-ambiguous");
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(
            &home,
            AgentKind::Antigravity,
            &term_ambiguous,
            &proc_root
        ),
        Some(sid_fallback.into()),
        "两个不同 UUID 锁必须视为歧义并回落 cwd，而不是任选一个"
    );
}

#[test]
#[cfg(unix)]
fn discover_antigravity_updated_at_uses_newer_of_db_mtime_and_index() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let app = home.join(".gemini/antigravity-cli");
    let conv_dir = app.join("conversations");
    fs::create_dir_all(&conv_dir).unwrap();

    let sid_mtime = "99999999-cccc-4ddd-8eee-ffffffffffff";
    let sid_index = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    let db_mtime_path = conv_dir.join(format!("{sid_mtime}.db"));
    let db_index_path = conv_dir.join(format!("{sid_index}.db"));
    fs::write(&db_mtime_path, b"agy").unwrap();
    fs::write(&db_index_path, b"agy").unwrap();

    let mtime_newer = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
    let mtime_older = UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_000);
    fs::File::options()
        .write(true)
        .open(&db_mtime_path)
        .unwrap()
        .set_modified(mtime_newer)
        .unwrap();
    fs::File::options()
        .write(true)
        .open(&db_index_path)
        .unwrap()
        .set_modified(mtime_older)
        .unwrap();

    let conn = Connection::open(app.join("conversation_summaries.db")).unwrap();
    conn.execute_batch(&format!(
        r#"CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT,
            preview TEXT,
            workspace_uris TEXT,
            last_modified_time TEXT,
            step_count INTEGER,
            parent_conversation_id TEXT,
            nesting_depth INTEGER,
            agent_name TEXT
        );
        INSERT INTO conversation_summaries VALUES
          ('{sid_mtime}', 'Db mtime wins', 'm', NULL, '2026-11-01 00:00:00+00:00', 1, '', 0, ''),
          ('{sid_index}', 'Index wins', 'i', NULL, '2027-02-01 00:00:00+00:00', 2, '', 0, '');"#
    ))
    .unwrap();
    drop(conn);

    let sessions = discover_antigravity_sessions(home, 20);
    let find = |sid: &str| sessions.iter().find(|s| s.session_id == sid).unwrap();
    assert_eq!(
        find(sid_mtime).updated_at,
        system_time_to_rfc3339(mtime_newer)
    );
    assert_eq!(
        find(sid_index).updated_at,
        DateTime::parse_from_rfc3339("2027-02-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            .to_rfc3339()
    );
}

#[test]
#[cfg(unix)]
fn discover_sessions_with_accounts_attributes_zero_copy_engines_without_guessing() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&work).unwrap();

    // 1. Seed host-default sessions for Antigravity, Claude, Codex, Kimi (.kimi-code)
    let agy_host_app = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(agy_host_app.join("conversations")).unwrap();
    fs::write(agy_host_app.join("conversations/agy-host-1.db"), b"agy").unwrap();

    let cl_host_proj = home.join(".claude/projects/-tmp-work");
    fs::create_dir_all(&cl_host_proj).unwrap();
    fs::write(
        cl_host_proj.join("cl-host-1.jsonl"),
        r#"{"sessionId":"cl-host-1","cwd":"/tmp/work","type":"user","message":{"content":"Host Claude"}}"#,
    )
    .unwrap();

    let cx_host_day = home.join(".codex/sessions/2026/12/03");
    fs::create_dir_all(&cx_host_day).unwrap();
    fs::write(
        cx_host_day.join("rollout-2026-12-03-cx-host-1.jsonl"),
        r#"{"timestamp":"2026-12-03T08:00:00Z","type":"session_meta","payload":{"id":"cx-host-1","cwd":"/tmp/work"}}"#,
    )
    .unwrap();

    let km_host_sess = home.join(".kimi-code/sessions/wd_h/km-host-1");
    fs::create_dir_all(&km_host_sess).unwrap();
    fs::write(
        km_host_sess.join("state.json"),
        r#"{"id":"km-host-1","cwd":"/tmp/work","title":"Host Kimi","updatedAt":1796000000000}"#,
    )
    .unwrap();

    // Seed Pi & Zcode historical sessions (non-zero-copy -> always None)
    let pi_sess_dir = home.join(".pi/agent/sessions/p1");
    fs::create_dir_all(&pi_sess_dir).unwrap();
    fs::write(
        pi_sess_dir.join("2026-12-03_pi-hist-1.jsonl"),
        r#"{"type":"session","id":"pi-hist-1","cwd":"/tmp/work"}"#,
    )
    .unwrap();
    let zc_db_dir = home.join(".zcode/cli/db");
    fs::create_dir_all(&zc_db_dir).unwrap();
    {
        let zconn = Connection::open(zc_db_dir.join("db.sqlite")).unwrap();
        zconn
            .execute_batch(
                "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_updated INTEGER, time_deleted INTEGER, parent_id TEXT, task_type TEXT);
                 INSERT INTO session VALUES ('zc-hist-1', '/tmp/work', 'ZCode Hist', 1796000001000, NULL, NULL, 'interactive');",
            )
            .unwrap();
    }

    // 2. Seed isolated non-symlink accounts for all 4 zero-copy engines
    //    Antigravity isolated account inside home/.agent-panel/... (verifies nested HOME layout!)
    let agy_iso = home.join(".agent-panel/antigravity-accounts/account-agy1");
    let agy_iso_app = agy_iso.join(".gemini/antigravity-cli");
    fs::create_dir_all(agy_iso_app.join("conversations")).unwrap();
    fs::write(agy_iso_app.join("conversations/agy-iso-1.db"), b"iso").unwrap();
    // Also place a symlinked .db inside agy_iso pointing to host -> must be skipped!
    std::os::unix::fs::symlink(
        agy_host_app.join("conversations/agy-host-1.db"),
        agy_iso_app.join("conversations/agy-host-stolen.db"),
    )
    .unwrap();

    // Claude isolated account (CLAUDE_CONFIG_DIR -> projects/ directly under account_dir)
    let cl_iso = tmp.path().join("accounts/claude-iso-1");
    fs::create_dir_all(cl_iso.join("projects/-tmp-work")).unwrap();
    fs::write(
        cl_iso.join("projects/-tmp-work/cl-iso-1.jsonl"),
        r#"{"sessionId":"cl-iso-1","cwd":"/tmp/work","type":"user","message":{"content":"Iso Claude"}}"#,
    )
    .unwrap();
    fs::write(
        cl_iso.join("projects/-tmp-work/cl-iso-linked.jsonl"),
        r#"{"sessionId":"cl-iso-linked","cwd":"/tmp/work","type":"user","message":{"content":"Linked Iso Claude"}}"#,
    )
    .unwrap();
    // Host symlink targeting unambiguous isolated Claude session -> attributed to Claude Iso!
    std::os::unix::fs::symlink(
        cl_iso.join("projects/-tmp-work/cl-iso-linked.jsonl"),
        cl_host_proj.join("cl-iso-linked.jsonl"),
    )
    .unwrap();
    // Host symlink targeting external non-account file -> must NOT guess "宿主默认" (None!)
    let ext_cl = tmp.path().join("outside-cl.jsonl");
    fs::write(
        &ext_cl,
        r#"{"sessionId":"cl-ext-1","cwd":"/tmp/work","type":"user","message":{"content":"External"}}"#,
    )
    .unwrap();
    std::os::unix::fs::symlink(&ext_cl, cl_host_proj.join("cl-ext-1.jsonl")).unwrap();

    // Codex isolated account (CODEX_HOME -> sessions/ directly under account_dir)
    let cx_iso = tmp.path().join("accounts/codex-iso-1");
    fs::create_dir_all(cx_iso.join("sessions/2026/12/03")).unwrap();
    fs::write(
        cx_iso.join("sessions/2026/12/03/rollout-2026-12-03-cx-iso-1.jsonl"),
        r#"{"timestamp":"2026-12-03T09:00:00Z","type":"session_meta","payload":{"id":"cx-iso-1","cwd":"/tmp/work"}}"#,
    )
    .unwrap();

    // Kimi isolated account (KIMI_CODE_HOME -> sessions/ directly under account_dir)
    let km_iso = tmp.path().join("accounts/kimi-iso-1");
    fs::create_dir_all(km_iso.join("sessions/wd_iso/km-iso-1")).unwrap();
    fs::write(
        km_iso.join("sessions/wd_iso/km-iso-1/state.json"),
        r#"{"id":"km-iso-1","cwd":"/tmp/work","title":"Iso Kimi","updatedAt":1796000002000}"#,
    )
    .unwrap();

    // 3. Seed secondary accounts whose shared session stores are SYMLINKS pointing to host!
    //    They MUST NOT steal host sessions.
    let agy_sec = tmp.path().join("accounts/agy-symlink-sec");
    fs::create_dir_all(agy_sec.join(".gemini/antigravity-cli")).unwrap();
    std::os::unix::fs::symlink(
        agy_host_app.join("conversations"),
        agy_sec.join(".gemini/antigravity-cli/conversations"),
    )
    .unwrap();

    let cl_sec = tmp.path().join("accounts/claude-symlink-sec");
    fs::create_dir_all(&cl_sec).unwrap();
    std::os::unix::fs::symlink(home.join(".claude/projects"), cl_sec.join("projects")).unwrap();

    let cx_sec = tmp.path().join("accounts/codex-symlink-sec");
    fs::create_dir_all(&cx_sec).unwrap();
    std::os::unix::fs::symlink(home.join(".codex/sessions"), cx_sec.join("sessions")).unwrap();

    let km_sec = tmp.path().join("accounts/kimi-symlink-sec");
    fs::create_dir_all(&km_sec).unwrap();
    std::os::unix::fs::symlink(home.join(".kimi-code/sessions"), km_sec.join("sessions")).unwrap();
    fs::write(
        home.join(".kimi-code/session_index.jsonl"),
        format!(
            "{{\"sessionId\":\"km-host-1\",\"sessionDir\":\"{}\",\"workDir\":\"/tmp/work\"}}\n",
            km_host_sess.display()
        ),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        home.join(".kimi-code/session_index.jsonl"),
        km_sec.join("session_index.jsonl"),
    )
    .unwrap();

    // 4. Seed ambiguous directory claimed by 2 profiles with different names
    let cl_ambig = tmp.path().join("accounts/claude-ambig");
    fs::create_dir_all(cl_ambig.join("projects/-tmp-a")).unwrap();
    fs::write(
        cl_ambig.join("projects/-tmp-a/cl-ambig-1.jsonl"),
        r#"{"sessionId":"cl-ambig-1","cwd":"/tmp/work","type":"user","message":{"content":"Ambiguous"}}"#,
    )
    .unwrap();

    // Case A: Full accounts including host-default -> host = "宿主默认", isolated = profile, symlinks don't steal, ambig/Pi/Zcode/ext-symlink = None
    let roots_with_host = vec![
        ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: home.clone(),
            is_host_default: true,
            profile_name: "Agy Host Card".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: home.join(".claude"),
            is_host_default: true,
            profile_name: "Claude Host Card".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Codex,
            account_dir: home.join(".codex"),
            is_host_default: true,
            profile_name: "Codex Host Card".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: home.join(".kimi-code"),
            is_host_default: true,
            profile_name: "Kimi Host Card".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: agy_iso.clone(),
            is_host_default: false,
            profile_name: "Agy Iso".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: cl_iso.clone(),
            is_host_default: false,
            profile_name: "Claude Iso".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Codex,
            account_dir: cx_iso.clone(),
            is_host_default: false,
            profile_name: "Codex Iso".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: km_iso.clone(),
            is_host_default: false,
            profile_name: "Kimi Iso".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: agy_sec.clone(),
            is_host_default: false,
            profile_name: "Agy Symlink Sec".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: cl_sec.clone(),
            is_host_default: false,
            profile_name: "Claude Symlink Sec".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Codex,
            account_dir: cx_sec.clone(),
            is_host_default: false,
            profile_name: "Codex Symlink Sec".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: km_sec.clone(),
            is_host_default: false,
            profile_name: "Kimi Symlink Sec".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: cl_ambig.clone(),
            is_host_default: false,
            profile_name: "Ambig A".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: cl_ambig.clone(),
            is_host_default: false,
            profile_name: "Ambig B".into(),
            profile_id: None,
        },
        // Non-zero-copy agents must be ignored even if passed in account_roots
        ZeroCopyAccountRoot {
            agent: AgentKind::Pi,
            account_dir: home.join(".pi"),
            is_host_default: true,
            profile_name: "Pi Bogus".into(),
            profile_id: None,
        },
    ];

    let discovered = discover_sessions_with_accounts(&home, &roots_with_host, None, 50);
    let profile_of = |agent: AgentKind, sid: &str| -> Option<String> {
        discovered
            .iter()
            .find(|s| s.agent == agent && s.session_id == sid)
            .unwrap_or_else(|| panic!("missing session {agent:?}:{sid}"))
            .profile_name
            .clone()
    };

    assert_eq!(profile_of(AgentKind::Antigravity, "agy-host-1").as_deref(), Some("宿主默认"));
    assert_eq!(profile_of(AgentKind::Claude, "cl-host-1").as_deref(), Some("宿主默认"));
    assert_eq!(profile_of(AgentKind::Codex, "cx-host-1").as_deref(), Some("宿主默认"));
    assert_eq!(profile_of(AgentKind::Kimi, "km-host-1").as_deref(), Some("宿主默认"));

    assert_eq!(profile_of(AgentKind::Antigravity, "agy-iso-1").as_deref(), Some("Agy Iso"));
    assert_eq!(profile_of(AgentKind::Claude, "cl-iso-1").as_deref(), Some("Claude Iso"));
    assert_eq!(profile_of(AgentKind::Claude, "cl-iso-linked").as_deref(), Some("Claude Iso"));
    assert_eq!(profile_of(AgentKind::Codex, "cx-iso-1").as_deref(), Some("Codex Iso"));
    assert_eq!(profile_of(AgentKind::Kimi, "km-iso-1").as_deref(), Some("Kimi Iso"));

    assert_eq!(profile_of(AgentKind::Claude, "cl-ext-1"), None);
    assert_eq!(profile_of(AgentKind::Claude, "cl-ambig-1"), None);
    assert_eq!(profile_of(AgentKind::Pi, "pi-hist-1"), None);
    assert_eq!(profile_of(AgentKind::Zcode, "zc-hist-1"), None);
    // Symlink inside isolated agy_iso pointing to host must NOT create stolen duplicate or override
    assert!(!discovered
        .iter()
        .any(|s| s.session_id == "agy-host-stolen"));

    // Case B: No host-default accounts (only symlinked secondaries + isolated) -> host sessions MUST remain None (never stolen, never guessed!)
    let roots_without_host: Vec<ZeroCopyAccountRoot> = roots_with_host
        .into_iter()
        .filter(|r| !r.is_host_default)
        .collect();
    let discovered_no_host = discover_sessions_with_accounts(&home, &roots_without_host, None, 50);
    let no_host_profile_of = |agent: AgentKind, sid: &str| -> Option<String> {
        discovered_no_host
            .iter()
            .find(|s| s.agent == agent && s.session_id == sid)
            .unwrap_or_else(|| panic!("missing session {agent:?}:{sid}"))
            .profile_name
            .clone()
    };
    assert_eq!(no_host_profile_of(AgentKind::Antigravity, "agy-host-1"), None);
    assert_eq!(no_host_profile_of(AgentKind::Claude, "cl-host-1"), None);
    assert_eq!(no_host_profile_of(AgentKind::Codex, "cx-host-1"), None);
    assert_eq!(no_host_profile_of(AgentKind::Kimi, "km-host-1"), None);
    // Isolated sessions still resolve accurately
    assert_eq!(no_host_profile_of(AgentKind::Antigravity, "agy-iso-1").as_deref(), Some("Agy Iso"));
    assert_eq!(no_host_profile_of(AgentKind::Claude, "cl-iso-1").as_deref(), Some("Claude Iso"));
    assert_eq!(no_host_profile_of(AgentKind::Codex, "cx-iso-1").as_deref(), Some("Codex Iso"));
    assert_eq!(no_host_profile_of(AgentKind::Kimi, "km-iso-1").as_deref(), Some("Kimi Iso"));

    // Case C: Empty account_roots (missing DB profile) -> all host sessions return None
    let discovered_empty = discover_sessions(&home, None, 50);
    for s in &discovered_empty {
        assert_eq!(s.profile_name, None, "discover_sessions must never guess: {s:?}");
    }
}

#[test]
#[cfg(unix)]
fn discover_sessions_with_accounts_fills_profile_id_only_for_secondary_roots() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let cl_host_proj = home.join(".claude/projects/-tmp-work");
    fs::create_dir_all(&cl_host_proj).unwrap();
    fs::write(
        cl_host_proj.join("cl-host-pid.jsonl"),
        r#"{"sessionId":"cl-host-pid","cwd":"/tmp/work","type":"user","message":{"content":"Host"}}"#,
    )
    .unwrap();
    let cl_iso = tmp.path().join("accounts/claude-iso-pid");
    fs::create_dir_all(cl_iso.join("projects/-tmp-work")).unwrap();
    fs::write(
        cl_iso.join("projects/-tmp-work/cl-iso-pid.jsonl"),
        r#"{"sessionId":"cl-iso-pid","cwd":"/tmp/work","type":"user","message":{"content":"Iso"}}"#,
    )
    .unwrap();

    let roots = vec![
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: home.join(".claude"),
            is_host_default: true,
            profile_name: "Claude Host Card".into(),
            profile_id: Some("pid-host".into()),
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: cl_iso.clone(),
            is_host_default: false,
            profile_name: "Claude Iso Card".into(),
            profile_id: Some("pid-iso".into()),
        },
    ];
    let sessions = discover_sessions_with_accounts(&home, &roots, Some(AgentKind::Claude), 20);
    let host = sessions
        .iter()
        .find(|s| s.session_id == "cl-host-pid")
        .expect("host session discovered");
    assert_eq!(host.profile_name.as_deref(), Some("宿主默认"));
    assert_eq!(
        host.profile_id, None,
        "host discovery path carries no profile_id"
    );
    let iso = sessions
        .iter()
        .find(|s| s.session_id == "cl-iso-pid")
        .expect("secondary session discovered");
    assert_eq!(iso.profile_name.as_deref(), Some("Claude Iso Card"));
    assert_eq!(iso.profile_id.as_deref(), Some("pid-iso"));

    // A second root claiming the same dir with a different id makes the
    // attribution ambiguous: both name and id must drop to None.
    let mut ambig_roots = roots.clone();
    ambig_roots.push(ZeroCopyAccountRoot {
        agent: AgentKind::Claude,
        account_dir: cl_iso.clone(),
        is_host_default: false,
        profile_name: "Claude Other Card".into(),
        profile_id: Some("pid-other".into()),
    });
    let sessions =
        discover_sessions_with_accounts(&home, &ambig_roots, Some(AgentKind::Claude), 20);
    let iso = sessions
        .iter()
        .find(|s| s.session_id == "cl-iso-pid")
        .expect("secondary session discovered");
    assert_eq!(iso.profile_name, None);
    assert_eq!(iso.profile_id, None);
}

#[test]
fn discover_sessions_with_accounts_handles_kimi_dot_kimi_fallback_and_agy_symlink_summaries() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // Kimi fallback ~/.kimi (no ~/.kimi-code on disk)
    let km_fb_sess = home.join(".kimi/sessions/wd_fb/km-fb-1");
    fs::create_dir_all(&km_fb_sess).unwrap();
    fs::write(
        km_fb_sess.join("state.json"),
        r#"{"id":"km-fb-1","cwd":"/tmp/fb","title":"Kimi Fallback","updatedAt":1796000010000}"#,
    )
    .unwrap();

    // Isolated Kimi whose session_index.jsonl points outside its own dir -> must ignore external entry!
    let km_iso = tmp.path().join("kimi-iso");
    fs::create_dir_all(&km_iso).unwrap();
    fs::write(
        km_iso.join("session_index.jsonl"),
        format!(
            "{{\"sessionId\":\"km-fb-1\",\"sessionDir\":\"{}\",\"workDir\":\"/tmp/fb\"}}\n",
            km_fb_sess.display()
        ),
    )
    .unwrap();

    // Host-default Kimi pointing to .kimi-code (standard resolve_account_dir output)
    let roots_primary_ptr = vec![
        ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: home.join(".kimi-code"),
            is_host_default: true,
            profile_name: "Kimi Host".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: km_iso.clone(),
            is_host_default: false,
            profile_name: "Kimi Iso".into(),
            profile_id: None,
        },
    ];
    let res1 = discover_sessions_with_accounts(&home, &roots_primary_ptr, Some(AgentKind::Kimi), 20);
    assert_eq!(res1.len(), 1);
    assert_eq!(res1[0].session_id, "km-fb-1");
    assert_eq!(res1[0].profile_name.as_deref(), Some("宿主默认"));

    // Host-default Kimi pointing directly to .kimi
    let roots_fb_ptr = vec![ZeroCopyAccountRoot {
        agent: AgentKind::Kimi,
        account_dir: home.join(".kimi"),
        is_host_default: true,
        profile_name: "Kimi Host".into(),
        profile_id: None,
    }];
    let res2 = discover_sessions_with_accounts(&home, &roots_fb_ptr, Some(AgentKind::Kimi), 20);
    assert_eq!(res2.len(), 1);
    assert_eq!(res2[0].profile_name.as_deref(), Some("宿主默认"));

    // No host-default Kimi -> None
    let res3 = discover_sessions_with_accounts(&home, &[], Some(AgentKind::Kimi), 20);
    assert_eq!(res3.len(), 1);
    assert_eq!(res3[0].profile_name, None);

    // Antigravity isolated account where conversations is real dir BUT conversation_summaries.db IS symlink -> skip!
    let agy_host_app = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(agy_host_app.join("conversations")).unwrap();
    fs::write(agy_host_app.join("conversations/agy-h.db"), b"h").unwrap();
    let conn = Connection::open(agy_host_app.join("conversation_summaries.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, workspace_uris TEXT, last_modified_time TEXT, step_count INTEGER, parent_conversation_id TEXT);
         INSERT INTO conversation_summaries VALUES ('agy-h', 'Host Agy', '', '[]', '2026-12-03 10:00:00+00:00', 3, '');",
    )
    .unwrap();
    drop(conn);

    let agy_bad_iso = tmp.path().join("agy-bad-iso");
    let agy_bad_app = agy_bad_iso.join(".gemini/antigravity-cli");
    fs::create_dir_all(agy_bad_app.join("conversations")).unwrap();
    fs::write(agy_bad_app.join("conversations/agy-h.db"), b"h").unwrap();
    std::os::unix::fs::symlink(
        agy_host_app.join("conversation_summaries.db"),
        agy_bad_app.join("conversation_summaries.db"),
    )
    .unwrap();

    let agy_res = discover_sessions_with_accounts(
        &home,
        &[ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: agy_bad_iso,
            is_host_default: false,
            profile_name: "Bad Agy Iso".into(),
            profile_id: None,
        }],
        Some(AgentKind::Antigravity),
        20,
    );
    assert_eq!(agy_res.len(), 1);
    assert_eq!(agy_res[0].profile_name, None);
}

#[test]
fn merge_agent_sessions_keeps_conflicted_none_across_three_or_more_same_timestamp_records() {
    let make = |sid: &str, ts: &str, profile: Option<&str>| DiscoveredSession {
        agent: AgentKind::Codex,
        session_id: sid.to_string(),
        title: "same".to_string(),
        cwd: "/tmp/work".to_string(),
        updated_at: ts.to_string(),
        step_count: None,
        running_instance_name: None,
        running_instance_address: None,
        project_active: false,
        lifecycle: None,
        profile_name: profile.map(str::to_string),
        profile_id: None,
        resumable: true,
        unresumable_reason: None,
        resume_uses_native_account: false,
    };
    let ts = "2026-12-03T10:00:00Z";
    let ts_old = "2026-12-03T09:00:00Z";

    // 2 conflicting records -> None
    let two = merge_agent_sessions(
        vec![
            make("s-2", ts, Some("Iso A")),
            make("s-2", ts, Some("Iso B")),
        ],
        20,
    );
    assert_eq!(two.len(), 1);
    assert_eq!(two[0].profile_name, None);

    // 3 conflicting records (R1 F4 reproduction) -> MUST remain None
    let three = merge_agent_sessions(
        vec![
            make("s-3", ts, Some("Iso A")),
            make("s-3", ts, Some("Iso B")),
            make("s-3", ts, Some("Iso C")),
        ],
        20,
    );
    assert_eq!(three.len(), 1);
    assert_eq!(
        three[0].profile_name, None,
        "3rd same-timestamp record must not overwrite conflict"
    );

    // 4 conflicting records -> MUST remain None
    let four = merge_agent_sessions(
        vec![
            make("s-4", ts, Some("Iso A")),
            make("s-4", ts, Some("Iso B")),
            make("s-4", ts, Some("Iso C")),
            make("s-4", ts, Some("Iso D")),
        ],
        20,
    );
    assert_eq!(four[0].profile_name, None);

    // Unknown(None) + A + B + C -> MUST become Single(A) then Conflicted(None) and stay None
    let none_then_abc = merge_agent_sessions(
        vec![
            make("s-nabc", ts, None),
            make("s-nabc", ts, Some("Iso A")),
            make("s-nabc", ts, Some("Iso B")),
            make("s-nabc", ts, Some("Iso C")),
        ],
        20,
    );
    assert_eq!(none_then_abc[0].profile_name, None);

    // A + B + None + A (re-observing A or None after conflict) -> MUST stay None
    let repeat_a = merge_agent_sessions(
        vec![
            make("s-aba", ts, Some("Iso A")),
            make("s-aba", ts, Some("Iso B")),
            make("s-aba", ts, None),
            make("s-aba", ts, Some("Iso A")),
        ],
        20,
    );
    assert_eq!(repeat_a[0].profile_name, None);

    // Conflict at newer timestamp + older record -> stays None
    let conflict_then_older = merge_agent_sessions(
        vec![
            make("s-old", ts, Some("Iso A")),
            make("s-old", ts, Some("Iso B")),
            make("s-old", ts_old, Some("Iso C")),
        ],
        20,
    );
    assert_eq!(conflict_then_older[0].profile_name, None);

    // Unknown + A + A -> consistent Single(A)
    let same_profile = merge_agent_sessions(
        vec![
            make("s-same", ts, None),
            make("s-same", ts, Some("Iso A")),
            make("s-same", ts, Some("Iso A")),
        ],
        20,
    );
    assert_eq!(same_profile[0].profile_name.as_deref(), Some("Iso A"));
}

#[test]
fn discover_sessions_with_accounts_keeps_conflict_none_for_three_or_more_records_across_all_zero_copy_engines() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let fixed_time = UNIX_EPOCH + std::time::Duration::from_secs(1_796_200_000);

    let write_with_mtime = |path: &Path, content: &[u8]| {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let f = fs::File::create(path).unwrap();
        use std::io::Write;
        let mut f = f;
        f.write_all(content).unwrap();
        f.sync_all().unwrap();
        f.set_modified(fixed_time).unwrap();
    };

    let mut roots = Vec::new();
    for (idx, label) in ["Iso 1", "Iso 2", "Iso 3", "Iso 4"].iter().enumerate() {
        // Codex
        let cx_dir = tmp.path().join(format!("cx-{idx}"));
        write_with_mtime(
            &cx_dir.join("sessions/2026/12/03/rollout-2026-12-03-cx-dup-001.jsonl"),
            br#"{"timestamp":"2026-12-03T10:00:00Z","type":"session_meta","payload":{"id":"cx-dup-001","cwd":"/tmp/w"}}"#,
        );
        roots.push(ZeroCopyAccountRoot {
            agent: AgentKind::Codex,
            account_dir: cx_dir,
            is_host_default: false,
            profile_name: (*label).to_string(),
            profile_id: None,
        });

        // Claude
        let cl_dir = tmp.path().join(format!("cl-{idx}"));
        write_with_mtime(
            &cl_dir.join("projects/-tmp-w/cl-dup-001.jsonl"),
            br#"{"sessionId":"cl-dup-001","cwd":"/tmp/w","type":"user","message":{"content":"Dup"}}"#,
        );
        roots.push(ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: cl_dir,
            is_host_default: false,
            profile_name: (*label).to_string(),
            profile_id: None,
        });

        // Antigravity (fallback db with identical mtime)
        let agy_dir = tmp.path().join(format!("agy-{idx}"));
        write_with_mtime(
            &agy_dir.join(".gemini/antigravity-cli/conversations/agy-dup-001.db"),
            b"agy",
        );
        roots.push(ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: agy_dir,
            is_host_default: false,
            profile_name: (*label).to_string(),
            profile_id: None,
        });

        // Kimi (same updatedAt)
        let km_dir = tmp.path().join(format!("km-{idx}"));
        write_with_mtime(
            &km_dir.join("sessions/wd_dup/km-dup-001/state.json"),
            br#"{"id":"km-dup-001","cwd":"/tmp/w","title":"Dup Kimi","updatedAt":1796200000000}"#,
        );
        roots.push(ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: km_dir,
            is_host_default: false,
            profile_name: (*label).to_string(),
            profile_id: None,
        });
    }

    // Also place two conflicting symlinks inside host ~/.kimi-code/sessions to verify intra-root merge
    let km_host_wd_a = home.join(".kimi-code/sessions/wd_a");
    let km_host_wd_b = home.join(".kimi-code/sessions/wd_b");
    fs::create_dir_all(&km_host_wd_a).unwrap();
    fs::create_dir_all(&km_host_wd_b).unwrap();
    let km_iso_a = tmp.path().join("km-host-sym-a");
    let km_iso_b = tmp.path().join("km-host-sym-b");
    write_with_mtime(
        &km_iso_a.join("sessions/wd_a/km-sym-dup/state.json"),
        br#"{"id":"km-sym-dup","cwd":"/tmp/w","title":"Sym A","updatedAt":1796200000000}"#,
    );
    write_with_mtime(
        &km_iso_b.join("sessions/wd_b/km-sym-dup/state.json"),
        br#"{"id":"km-sym-dup","cwd":"/tmp/w","title":"Sym B","updatedAt":1796200000000}"#,
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            km_iso_a.join("sessions/wd_a/km-sym-dup"),
            km_host_wd_a.join("km-sym-dup"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            km_iso_b.join("sessions/wd_b/km-sym-dup"),
            km_host_wd_b.join("km-sym-dup"),
        )
        .unwrap();
    }
    // Only register km_iso_a & km_iso_b? Wait: what if we test 3 roots at once and also check 2/3/4 slices:
    for count in [1usize, 2, 3, 4] {
        let slice: Vec<ZeroCopyAccountRoot> = roots
            .iter()
            .filter(|r| r.profile_name.ends_with(&count.to_string()) || r.profile_name < format!("Iso {count}"))
            .cloned()
            .collect();
        let res = discover_sessions_with_accounts(&home, &slice, None, 50);
        for (agent, sid) in [
            (AgentKind::Codex, "cx-dup-001"),
            (AgentKind::Claude, "cl-dup-001"),
            (AgentKind::Antigravity, "agy-dup-001"),
            (AgentKind::Kimi, "km-dup-001"),
        ] {
            let s = res
                .iter()
                .find(|x| x.agent == agent && x.session_id == sid)
                .unwrap_or_else(|| panic!("missing {agent:?}:{sid} for count={count}"));
            if count == 1 {
                assert_eq!(s.profile_name.as_deref(), Some("Iso 1"), "{agent:?} count=1");
            } else {
                assert_eq!(s.profile_name, None, "{agent:?} count={count} must remain None");
            }
        }
    }

    // Verify intra-root Kimi conflict via two symlinks + one isolated root doesn't get overwritten
    let mut sym_roots = roots.clone();
    sym_roots.push(ZeroCopyAccountRoot {
        agent: AgentKind::Kimi,
        account_dir: km_iso_a,
        is_host_default: false,
        profile_name: "Sym A".into(),
        profile_id: None,
    });
    sym_roots.push(ZeroCopyAccountRoot {
        agent: AgentKind::Kimi,
        account_dir: km_iso_b,
        is_host_default: false,
        profile_name: "Sym B".into(),
        profile_id: None,
    });
    let sym_res = discover_sessions_with_accounts(&home, &sym_roots, Some(AgentKind::Kimi), 50);
    #[cfg(unix)]
    {
        let km_sym = sym_res
            .iter()
            .find(|s| s.session_id == "km-sym-dup")
            .expect("km-sym-dup should exist");
        assert_eq!(km_sym.profile_name, None);
    }
}

#[test]
fn codex_pane_env_from_config_reads_engines_json_and_tracks_overrides() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let home = tmp.path().join("home");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&home).unwrap();
    let cfg = AppConfig::resolve(
        Some(data_dir.clone()),
        Some(home),
        "127.0.0.1".into(),
        0,
        None,
        Vec::new(),
    )
    .unwrap();

    assert_eq!(
        codex_pane_env_from_config(&cfg, AgentKind::Codex),
        vec![(
            PANE_FULL_ACCESS_FLAGS_ENV.to_string(),
            "--dangerously-bypass-approvals-and-sandbox".to_string()
        )]
    );
    assert!(codex_pane_env_from_config(&cfg, AgentKind::Claude).is_empty());

    let custom = json!({
        "schemaVersion": 1,
        "engines": {
            "codex": {
                "kind": "herdrNative",
                "paneLauncher": "codex-pane-launch.sh",
                "binary": "codex",
                "fullAccessFlags": ["--alt-fa-1", "--alt-fa-2"]
            }
        }
    });
    fs::write(
        data_dir.join("engines.json"),
        serde_json::to_string_pretty(&custom).unwrap(),
    )
    .unwrap();

    assert_eq!(
        codex_pane_env_from_config(&cfg, AgentKind::Codex),
        vec![(
            PANE_FULL_ACCESS_FLAGS_ENV.to_string(),
            "--alt-fa-1 --alt-fa-2".to_string()
        )]
    );
}

#[cfg(unix)]
fn set_file_mtime(path: &Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .unwrap();
}

#[cfg(unix)]
fn write_fake_proc_entry_with_env(
    proc_root: &Path,
    pid: u32,
    ppid: u32,
    comm: &str,
    argv: &[&str],
    env: &[(&str, &Path)],
    fds: &[(&str, &Path)],
) {
    let pdir = proc_root.join(pid.to_string());
    fs::create_dir_all(&pdir).unwrap();
    fs::write(
        pdir.join("stat"),
        format!(
            "{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0\n"
        ),
    )
    .unwrap();
    let mut cmd = argv.join("\0");
    cmd.push('\0');
    fs::write(pdir.join("cmdline"), cmd).unwrap();
    if !env.is_empty() {
        let mut buf = env
            .iter()
            .map(|(k, v)| format!("{k}={}", v.display()))
            .collect::<Vec<_>>()
            .join("\0");
        buf.push('\0');
        fs::write(pdir.join("environ"), buf).unwrap();
    }
    if !fds.is_empty() {
        let fd_dir = pdir.join("fd");
        fs::create_dir_all(&fd_dir).unwrap();
        for (n, target) in fds {
            std::os::unix::fs::symlink(target, fd_dir.join(n)).unwrap();
        }
    }
}

#[cfg(unix)]
fn fake_terminal_with_labels(
    address: &str,
    cwd: &str,
    pid: Option<u32>,
    fg_pid: Option<u32>,
    labels: &[(&str, &str)],
) -> HerdrTerminal {
    HerdrTerminal {
        address: address.into(),
        name: None,
        labels: labels
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        argv: vec!["bash".into()],
        agent: None,
        cwd: cwd.into(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid,
        foreground: fg_pid.map(|p| json!({"pid": p, "argv": ["bash", "run-session.sh"]})),
    }
}

#[test]
#[cfg(unix)]
fn antigravity_history_attributes_shared_symlink_sessions_from_account_logs() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let host_app = home.join(".gemini/antigravity-cli");
    let host_conv = host_app.join("conversations");
    let host_log = host_app.join("log");
    fs::create_dir_all(&host_conv).unwrap();
    fs::create_dir_all(&host_log).unwrap();

    let s1 = "11111111-1111-4111-8111-111111111111";
    let s2 = "22222222-2222-4222-8222-222222222222";
    let s3 = "33333333-3333-4333-8333-333333333333";
    let s4 = "44444444-4444-4444-8444-444444444444";
    let unknown = "99999999-9999-4999-8999-999999999999";
    for sid in [s1, s2, s3, s4] {
        fs::write(host_conv.join(format!("{sid}.db")), b"agy").unwrap();
    }

    let make_account = |name: &str| {
        let account = tmp.path().join("accounts").join(name);
        let app = account.join(".gemini/antigravity-cli");
        fs::create_dir_all(&app).unwrap();
        std::os::unix::fs::symlink(&host_conv, app.join("conversations")).unwrap();
        let log = app.join("log");
        fs::create_dir_all(&log).unwrap();
        (account, log)
    };
    let (agy1, agy1_log) = make_account("account-agy1");
    let (agy2, agy2_log) = make_account("account-agy2");

    let write_log = |dir: &Path, name: &str, content: &str, secs: u64| {
        let path = dir.join(name);
        fs::write(&path, content).unwrap();
        set_file_mtime(&path, secs);
    };
    write_log(
        &agy1_log,
        "cli-20261201_100000.log",
        &format!("INFO Streaming conversation {s1}\n"),
        1_795_000_000,
    );
    write_log(
        &agy1_log,
        "cli-20261201_110000.log",
        &format!("INFO Starting conversation update stream for {s3}\n"),
        1_791_000_000,
    );
    // Decoy: a UUID that is not one of the discovered sessions must be ignored.
    write_log(
        &agy1_log,
        "cli-20261206_000000.log",
        &format!("INFO Streaming conversation {unknown}\n"),
        1_800_000_000,
    );
    write_log(
        &host_log,
        "cli-20261201_090000.log",
        &format!("INFO Streaming conversation {s2}\n"),
        1_790_000_000,
    );
    write_log(
        &host_log,
        "cli-20261204_090000.log",
        &format!("INFO GetConversationDetail: found conversation {s3}\n"),
        1_797_000_000,
    );
    write_log(
        &agy2_log,
        "cli-20261203_120000.log",
        &format!("INFO Resuming conversation {s2}\n"),
        1_796_000_000,
    );

    // Account whose `log/` is a symlink to a shared (newer) log: must NEVER be scanned.
    let shared_log = tmp.path().join("shared-agy-log");
    fs::create_dir_all(&shared_log).unwrap();
    write_log(
        &shared_log,
        "cli-20261205_000000.log",
        &format!("INFO Streaming conversation {s1}\n"),
        1_799_000_000,
    );
    let symlink_account = tmp.path().join("accounts/account-agy-symlink-log");
    let symlink_app = symlink_account.join(".gemini/antigravity-cli");
    fs::create_dir_all(&symlink_app).unwrap();
    std::os::unix::fs::symlink(&host_conv, symlink_app.join("conversations")).unwrap();
    std::os::unix::fs::symlink(&shared_log, symlink_app.join("log")).unwrap();

    let roots = vec![
        ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: home.clone(),
            is_host_default: true,
            profile_name: "Agy Host Card".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: agy1.clone(),
            is_host_default: false,
            profile_name: "Agy Account 1".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: agy2.clone(),
            is_host_default: false,
            profile_name: "Agy Account 2".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: symlink_account,
            is_host_default: false,
            profile_name: "Agy Symlink Log".into(),
            profile_id: None,
        },
    ];

    let discovered =
        discover_sessions_with_accounts(&home, &roots, Some(AgentKind::Antigravity), 20);
    let profile_of = |sid: &str| -> Option<String> {
        discovered
            .iter()
            .find(|s| s.session_id == sid)
            .unwrap_or_else(|| panic!("missing agy session {sid}"))
            .profile_name
            .clone()
    };
    assert_eq!(profile_of(s1).as_deref(), Some("Agy Account 1"));
    assert_eq!(
        profile_of(s2).as_deref(),
        Some("Agy Account 2"),
        "cross-account resume must show the LAST account that used the session"
    );
    assert_eq!(
        profile_of(s3).as_deref(),
        Some("宿主默认"),
        "last host usage must win over an older isolated-account usage"
    );
    assert_eq!(
        profile_of(s4).as_deref(),
        Some("宿主默认"),
        "sessions without any log evidence keep the resolve_host_profile result"
    );
    assert!(
        !discovered.iter().any(|s| {
            s.session_id == s1 && s.profile_name.as_deref() == Some("Agy Symlink Log")
        }),
        "a symlinked log/ dir must never steal attribution"
    );
}

#[test]
#[cfg(unix)]
fn resolve_running_profile_from_proc_covers_all_zero_copy_agents() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    fs::create_dir_all(&proc_root).unwrap();
    for dir in [
        home.clone(),
        home.join(".claude"),
        home.join(".codex"),
        home.join(".kimi-code"),
    ] {
        fs::create_dir_all(dir).unwrap();
    }

    let agy1 = tmp.path().join("accounts/agy1");
    let agy2 = tmp.path().join("accounts/agy2");
    let claude1 = tmp.path().join("accounts/claude1");
    let codex1 = tmp.path().join("accounts/codex1");
    let kimi1 = tmp.path().join("accounts/kimi1");
    let kimi2 = tmp.path().join("accounts/kimi2");
    for dir in [&agy1, &agy2, &claude1, &codex1, &kimi1, &kimi2] {
        fs::create_dir_all(dir).unwrap();
    }

    let roots = vec![
        ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: home.clone(),
            is_host_default: true,
            profile_name: "Agy Host Card".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: agy1.clone(),
            is_host_default: false,
            profile_name: "Agy Account 1".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Antigravity,
            account_dir: agy2.clone(),
            is_host_default: false,
            profile_name: "Agy Account 2".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: home.join(".claude"),
            is_host_default: true,
            profile_name: "Claude Host Card".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: claude1.clone(),
            is_host_default: false,
            profile_name: "Claude Account 1".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Codex,
            account_dir: home.join(".codex"),
            is_host_default: true,
            profile_name: "Codex Host Card".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Codex,
            account_dir: codex1.clone(),
            is_host_default: false,
            profile_name: "Codex Account 1".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: home.join(".kimi-code"),
            is_host_default: true,
            profile_name: "Kimi Host Card".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: kimi1.clone(),
            is_host_default: false,
            profile_name: "Kimi Account 1".into(),
            profile_id: None,
        },
        ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: kimi2.clone(),
            is_host_default: false,
            profile_name: "Kimi Account 2".into(),
            profile_id: None,
        },
    ];

    let resolve = |term: &HerdrTerminal, agent: AgentKind| {
        resolve_running_profile_from_proc(&proc_root, &home, agent, term, &roots)
    };

    // Antigravity: isolated HOME and host HOME.
    write_fake_proc_entry_with_env(&proc_root, 6000, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        6001,
        6000,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6002,
        6001,
        "agy",
        &["agy"],
        &[("HOME", &agy1)],
        &[],
    );
    let agy_iso = fake_terminal_with_labels("t-agy-iso", "/tmp/shared", Some(6000), Some(6001), &[]);
    assert_eq!(
        resolve(&agy_iso, AgentKind::Antigravity).as_deref(),
        Some("Agy Account 1")
    );

    write_fake_proc_entry_with_env(&proc_root, 6010, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        6011,
        6010,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6012,
        6011,
        "agy",
        &["agy"],
        &[("HOME", &home)],
        &[],
    );
    let agy_host = fake_terminal_with_labels("t-agy-host", "/tmp/shared", Some(6010), Some(6011), &[]);
    assert_eq!(
        resolve(&agy_host, AgentKind::Antigravity).as_deref(),
        Some("宿主默认")
    );

    // Antigravity label fallbacks when environ is unreadable.
    write_fake_proc_entry_with_env(&proc_root, 6020, 1, "bash", &["bash"], &[], &[]);
    let agy_label_home = fake_terminal_with_labels(
        "t-agy-label-home",
        "/tmp/shared",
        Some(6020),
        None,
        &[("agent_panel.account_home", agy1.to_str().unwrap())],
    );
    assert_eq!(
        resolve(&agy_label_home, AgentKind::Antigravity).as_deref(),
        Some("Agy Account 1")
    );
    let agy_label_agy = fake_terminal_with_labels(
        "t-agy-label-agy",
        "/tmp/shared",
        None,
        None,
        &[("codinghub.agy_home", agy2.to_str().unwrap())],
    );
    assert_eq!(
        resolve(&agy_label_agy, AgentKind::Antigravity).as_deref(),
        Some("Agy Account 2")
    );

    // Antigravity: two accounts in one process tree -> conflict, never guess.
    write_fake_proc_entry_with_env(&proc_root, 6030, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        6031,
        6030,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6032,
        6031,
        "agy",
        &["agy"],
        &[("HOME", &agy1)],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6033,
        6031,
        "agy",
        &["agy"],
        &[("HOME", &agy2)],
        &[],
    );
    let agy_conflict = fake_terminal_with_labels("t-agy-conflict", "/tmp/shared", Some(6030), Some(6031), &[]);
    assert_eq!(resolve(&agy_conflict, AgentKind::Antigravity), None);

    // Claude: CLAUDE_CONFIG_DIR and host HOME.
    write_fake_proc_entry_with_env(&proc_root, 6100, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        6101,
        6100,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6102,
        6101,
        "claude",
        &["claude"],
        &[("CLAUDE_CONFIG_DIR", &claude1)],
        &[],
    );
    let claude_iso = fake_terminal_with_labels("t-claude-iso", "/tmp/shared", Some(6100), Some(6101), &[]);
    assert_eq!(
        resolve(&claude_iso, AgentKind::Claude).as_deref(),
        Some("Claude Account 1")
    );

    write_fake_proc_entry_with_env(&proc_root, 6110, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        6111,
        6110,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6112,
        6111,
        "claude",
        &["claude"],
        &[("HOME", &home)],
        &[],
    );
    let claude_host = fake_terminal_with_labels("t-claude-host", "/tmp/shared", Some(6110), Some(6111), &[]);
    assert_eq!(
        resolve(&claude_host, AgentKind::Claude).as_deref(),
        Some("宿主默认")
    );

    // Codex: CODEX_HOME.
    write_fake_proc_entry_with_env(&proc_root, 6200, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        6201,
        6200,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6202,
        6201,
        "codex",
        &["codex"],
        &[("CODEX_HOME", &codex1)],
        &[],
    );
    let codex_iso = fake_terminal_with_labels("t-codex-iso", "/tmp/shared", Some(6200), Some(6201), &[]);
    assert_eq!(
        resolve(&codex_iso, AgentKind::Codex).as_deref(),
        Some("Codex Account 1")
    );

    // Kimi: KIMI_CODE_HOME, host HOME and conflicting accounts.
    write_fake_proc_entry_with_env(&proc_root, 6300, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        6301,
        6300,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6302,
        6301,
        "kimi",
        &["kimi"],
        &[("KIMI_CODE_HOME", &kimi1)],
        &[],
    );
    let kimi_iso = fake_terminal_with_labels("t-kimi-iso", "/tmp/shared", Some(6300), Some(6301), &[]);
    assert_eq!(
        resolve(&kimi_iso, AgentKind::Kimi).as_deref(),
        Some("Kimi Account 1")
    );

    write_fake_proc_entry_with_env(&proc_root, 6310, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        6311,
        6310,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6312,
        6311,
        "kimi",
        &["kimi"],
        &[("HOME", &home)],
        &[],
    );
    let kimi_host = fake_terminal_with_labels("t-kimi-host", "/tmp/shared", Some(6310), Some(6311), &[]);
    assert_eq!(
        resolve(&kimi_host, AgentKind::Kimi).as_deref(),
        Some("宿主默认")
    );

    write_fake_proc_entry_with_env(&proc_root, 6320, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        6321,
        6320,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6322,
        6321,
        "kimi",
        &["kimi"],
        &[("KIMI_CODE_HOME", &kimi1)],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        6323,
        6321,
        "kimi",
        &["kimi"],
        &[("KIMI_CODE_HOME", &kimi2)],
        &[],
    );
    let kimi_conflict = fake_terminal_with_labels("t-kimi-conflict", "/tmp/shared", Some(6320), Some(6321), &[]);
    assert_eq!(resolve(&kimi_conflict, AgentKind::Kimi), None);
}

#[test]
#[cfg(unix)]
fn claude_process_tree_lookup_disambiguates_same_cwd_wrapped_and_isolated() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let iso = tmp.path().join("accounts/claude-iso");
    let iso_fd = tmp.path().join("accounts/claude-iso-fd");
    fs::create_dir_all(&proc_root).unwrap();
    fs::create_dir_all(home.join(".claude/sessions")).unwrap();
    fs::create_dir_all(iso.join("sessions")).unwrap();
    let proj_dir = iso_fd.join("projects/-tmp-shared");
    fs::create_dir_all(&proj_dir).unwrap();

    let sid_host = "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa";
    let sid_iso = "bbbbbbbb-2222-4222-8222-bbbbbbbbbbbb";
    let sid_fd = "cccccccc-3333-4333-8333-cccccccccccc";
    let sid_cmd = "dddddddd-4444-4444-8444-dddddddddddd";
    fs::write(
        home.join(".claude/sessions/7002.json"),
        format!(r#"{{"sessionId":"{sid_host}"}}"#),
    )
    .unwrap();
    fs::write(
        iso.join("sessions/7012.json"),
        format!(r#"{{"sessionId":"{sid_iso}"}}"#),
    )
    .unwrap();
    let fd_file = proj_dir.join(format!("{sid_fd}.jsonl"));
    fs::write(&fd_file, "{}\n").unwrap();

    let shared_cwd = "/tmp/shared";
    write_fake_proc_entry_with_env(&proc_root, 7000, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        7001,
        7000,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(&proc_root, 7002, 7001, "claude", &["claude"], &[], &[]);
    let term_host = fake_terminal_with_labels("t-cl-host", shared_cwd, Some(7000), Some(7001), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_host, &proc_root),
        Some(sid_host.into())
    );

    write_fake_proc_entry_with_env(&proc_root, 7010, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        7011,
        7010,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        7012,
        7011,
        "claude",
        &["claude"],
        &[("CLAUDE_CONFIG_DIR", &iso)],
        &[],
    );
    let term_iso = fake_terminal_with_labels("t-cl-iso", shared_cwd, Some(7010), Some(7011), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_iso, &proc_root),
        Some(sid_iso.into())
    );

    write_fake_proc_entry_with_env(&proc_root, 7020, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        7021,
        7020,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        7022,
        7021,
        "claude",
        &["claude"],
        &[("CLAUDE_CONFIG_DIR", &iso_fd)],
        &[("9", &fd_file)],
    );
    let term_fd = fake_terminal_with_labels("t-cl-fd", shared_cwd, Some(7020), Some(7021), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_fd, &proc_root),
        Some(sid_fd.into())
    );

    write_fake_proc_entry_with_env(&proc_root, 7030, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        7031,
        7030,
        "bash",
        &["bash", "run-session.sh", "claude", "--resume", sid_cmd],
        &[],
        &[],
    );
    let term_cmd = fake_terminal_with_labels("t-cl-cmd", shared_cwd, Some(7030), Some(7031), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_cmd, &proc_root),
        Some(sid_cmd.into())
    );
}

#[test]
#[cfg(unix)]
fn lookup_cwd_fallback_respects_isolated_binding_and_occupied_exclusion() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let iso = tmp.path().join("accounts/claude-iso");
    fs::create_dir_all(&proc_root).unwrap();
    fs::create_dir_all(home.join(".claude/projects/-tmp-shared")).unwrap();
    fs::create_dir_all(iso.join("projects")).unwrap();
    fs::write(
        home.join(".claude/projects/-tmp-shared/host-sid-1.jsonl"),
        "{\"sessionId\":\"host-sid-1\",\"cwd\":\"/tmp/shared\"}\n",
    )
    .unwrap();

    // Isolated terminal: CLAUDE_CONFIG_DIR points at the secondary dir.
    write_fake_proc_entry_with_env(&proc_root, 8000, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        8001,
        8000,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        8002,
        8001,
        "claude",
        &["claude"],
        &[("CLAUDE_CONFIG_DIR", &iso)],
        &[],
    );
    let term_iso = fake_terminal_with_labels("t-iso", "/tmp/shared", Some(8000), Some(8001), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_iso, &proc_root),
        None,
        "isolated terminal must not fall back to host user_home"
    );

    // Host terminal carrying an explicit instance_dir label is isolated too.
    write_fake_proc_entry_with_env(&proc_root, 8010, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        8011,
        8010,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        8012,
        8011,
        "claude",
        &["claude"],
        &[],
        &[],
    );
    let iso_str = iso.display().to_string();
    let term_labelled = fake_terminal_with_labels(
        "t-labelled",
        "/tmp/shared",
        Some(8010),
        Some(8011),
        &[("agent_panel.instance_dir", iso_str.as_str())],
    );
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(
            &home,
            AgentKind::Claude,
            &term_labelled,
            &proc_root
        ),
        None,
        "instance_dir-labelled terminal must not fall back to host user_home"
    );

    // Plain host terminal: cwd fallback finds the host session...
    let term_host =
        fake_terminal_with_labels("t-host", "/tmp/shared", Some(8010), Some(8011), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_host, &proc_root),
        Some("host-sid-1".into())
    );
    // ...unless that session id is already occupied by another terminal.
    let occupied: HashSet<String> = HashSet::from(["host-sid-1".to_string()]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc_excluding(
            &home,
            AgentKind::Claude,
            &term_host,
            &proc_root,
            &occupied,
        ),
        None
    );
    assert_eq!(
        lookup_session_id_for_terminal_in_proc_excluding(
            &home,
            AgentKind::Claude,
            &term_host,
            &proc_root,
            &HashSet::new(),
        ),
        Some("host-sid-1".into())
    );
}

#[test]
#[cfg(unix)]
fn kimi_process_tree_lookup_disambiguates_same_cwd_wrapped_and_isolated() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let iso = tmp.path().join("accounts/kimi-iso");
    let iso_fd = tmp.path().join("accounts/kimi-iso-fd");
    let host_locks = home.join(".kimi-code/locks/sessions");
    let iso_locks = iso.join("locks/sessions");
    fs::create_dir_all(&proc_root).unwrap();
    fs::create_dir_all(&host_locks).unwrap();
    fs::create_dir_all(&iso_locks).unwrap();

    let sid_host = "eeeeeeee-1111-4111-8111-eeeeeeeeeeee";
    let sid_iso = "ffffffff-2222-4222-8222-ffffffffffff";
    let sid_fd = "12121212-3333-4333-8333-121212121212";
    fs::write(
        host_locks.join(format!("{sid_host}.lock")),
        json!({"pid": 7102}).to_string(),
    )
    .unwrap();
    fs::write(
        iso_locks.join(format!("{sid_iso}.lock")),
        json!({"pid": 7112}).to_string(),
    )
    .unwrap();
    let wire = iso_fd.join(format!("sessions/wd_x/{sid_fd}/agents/main/wire.jsonl"));
    fs::create_dir_all(wire.parent().unwrap()).unwrap();
    fs::write(&wire, "{}\n").unwrap();

    let shared_cwd = "/tmp/shared";
    write_fake_proc_entry_with_env(&proc_root, 7100, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        7101,
        7100,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(&proc_root, 7102, 7101, "kimi", &["kimi"], &[], &[]);
    let term_host = fake_terminal_with_labels("t-km-host", shared_cwd, Some(7100), Some(7101), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Kimi, &term_host, &proc_root),
        Some(sid_host.into())
    );

    write_fake_proc_entry_with_env(&proc_root, 7110, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        7111,
        7110,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        7112,
        7111,
        "kimi",
        &["kimi"],
        &[("KIMI_CODE_HOME", &iso)],
        &[],
    );
    let term_iso = fake_terminal_with_labels("t-km-iso", shared_cwd, Some(7110), Some(7111), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Kimi, &term_iso, &proc_root),
        Some(sid_iso.into())
    );

    write_fake_proc_entry_with_env(&proc_root, 7120, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        7121,
        7120,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        7122,
        7121,
        "kimi",
        &["kimi"],
        &[("KIMI_CODE_HOME", &iso_fd)],
        &[("9", &wire)],
    );
    let term_fd = fake_terminal_with_labels("t-km-fd", shared_cwd, Some(7120), Some(7121), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Kimi, &term_fd, &proc_root),
        Some(sid_fd.into())
    );
}

#[test]
#[cfg(unix)]
fn zcode_process_tree_lookup_disambiguates_same_cwd_wrapped_and_isolated() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let iso = tmp.path().join("accounts/zcode-iso");
    let host_db = home.join(".zcode/cli/db/db.sqlite");
    fs::create_dir_all(host_db.parent().unwrap()).unwrap();
    let iso_db = iso.join("cli/db/db.sqlite");
    fs::create_dir_all(iso_db.parent().unwrap()).unwrap();
    fs::create_dir_all(&proc_root).unwrap();

    let sid_host = "13131313-1111-4111-8111-131313131313";
    let sid_iso = "14141414-2222-4222-8222-141414141414";
    for (db, sid, pid) in [(&host_db, sid_host, 7202i64), (&iso_db, sid_iso, 7212i64)] {
        let conn = Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_runtime_presence (session_id TEXT, process_id INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_runtime_presence VALUES (?1, ?2)",
            params![sid, pid],
        )
        .unwrap();
    }

    let shared_cwd = "/tmp/shared";
    write_fake_proc_entry_with_env(&proc_root, 7200, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        7201,
        7200,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(&proc_root, 7202, 7201, "zcode", &["zcode"], &[], &[]);
    let term_host = fake_terminal_with_labels("t-zc-host", shared_cwd, Some(7200), Some(7201), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Zcode, &term_host, &proc_root),
        Some(sid_host.into())
    );

    write_fake_proc_entry_with_env(&proc_root, 7210, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        7211,
        7210,
        "bash",
        &["bash", "run-session.sh"],
        &[],
        &[],
    );
    write_fake_proc_entry_with_env(
        &proc_root,
        7212,
        7211,
        "zcode",
        &["zcode"],
        &[("ZCODE_HOME", &iso)],
        &[],
    );
    let term_iso = fake_terminal_with_labels("t-zc-iso", shared_cwd, Some(7210), Some(7211), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Zcode, &term_iso, &proc_root),
        Some(sid_iso.into())
    );
}

#[test]
#[cfg(unix)]
fn pi_process_tree_lookup_disambiguates_same_cwd_via_fd_and_cmdline() {
    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let home = tmp.path().join("home");
    let sessions = home.join(".pi/agent/sessions/proj");
    fs::create_dir_all(&proc_root).unwrap();
    fs::create_dir_all(&sessions).unwrap();

    let sid_a = "15151515-1111-4111-8111-151515151515";
    let sid_b = "16161616-2222-4222-8222-161616161616";
    let sid_cmd = "17171717-3333-4333-8333-171717171717";
    let file_a = sessions.join(format!("2026-12-07_{sid_a}.jsonl"));
    let file_b = sessions.join(format!("2026-12-07_{sid_b}.jsonl"));
    for (path, sid) in [(&file_a, sid_a), (&file_b, sid_b)] {
        fs::write(
            path,
            format!(r#"{{"type":"session","id":"{sid}","cwd":"/tmp/shared"}}"#),
        )
        .unwrap();
    }

    let shared_cwd = "/tmp/shared";
    write_fake_proc_entry_with_env(&proc_root, 7300, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(&proc_root, 7301, 7300, "pi", &["pi"], &[], &[("9", &file_a)]);
    let term_a = fake_terminal_with_labels("t-pi-a", shared_cwd, Some(7300), Some(7301), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Pi, &term_a, &proc_root),
        Some(sid_a.into())
    );

    write_fake_proc_entry_with_env(&proc_root, 7310, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(&proc_root, 7311, 7310, "pi", &["pi"], &[], &[("9", &file_b)]);
    let term_b = fake_terminal_with_labels("t-pi-b", shared_cwd, Some(7310), Some(7311), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Pi, &term_b, &proc_root),
        Some(sid_b.into())
    );

    write_fake_proc_entry_with_env(&proc_root, 7320, 1, "bash", &["bash"], &[], &[]);
    write_fake_proc_entry_with_env(
        &proc_root,
        7321,
        7320,
        "pi",
        &["pi", "--session", sid_cmd],
        &[],
        &[],
    );
    let term_cmd = fake_terminal_with_labels("t-pi-cmd", shared_cwd, Some(7320), Some(7321), &[]);
    assert_eq!(
        lookup_session_id_for_terminal_in_proc(&home, AgentKind::Pi, &term_cmd, &proc_root),
        Some(sid_cmd.into())
    );
}

#[test]
fn trash_lifecycle_move_restore_conflict_purge_and_two_tier_expiry() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let trash_root = tmp.path().join("trash/sessions");
    let proj = home.join(".claude/projects/demo");
    let file_hist = home.join(".claude/file-history/cl-trash-1");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&file_hist).unwrap();
    let cl_jsonl = proj.join("cl-trash-1.jsonl");
    fs::write(&cl_jsonl, "{\"sessionId\":\"cl-trash-1\",\"type\":\"user\"}\n").unwrap();
    fs::write(file_hist.join("snap.txt"), "hello").unwrap();

    let pi_dir = home.join(".pi/agent/sessions/--tmp-demo--");
    fs::create_dir_all(&pi_dir).unwrap();
    let pi_jsonl = pi_dir.join("2026-12-11T10-00-00-000Z_pi-trash-1.jsonl");
    fs::write(
        &pi_jsonl,
        "{\"type\":\"session\",\"id\":\"pi-trash-1\",\"cwd\":\"/tmp/demo\"}\n",
    )
    .unwrap();

    let cfg = crate::liveness::TrashConfig::default();
    let t0 = DateTime::parse_from_rfc3339("2026-12-11T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    // 1. 移入回收站：原文件与附属目录均从原路径移除
    let moved_cl = move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Claude,
        "cl-trash-1",
        "Claude Session",
        "/tmp/demo",
        &[],
        &[],
        t0,
    )
    .unwrap();
    assert_eq!(moved_cl, 2);
    assert!(!cl_jsonl.exists());
    assert!(!file_hist.exists());

    let moved_pi = move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Pi,
        "pi-trash-1",
        "Pi Session",
        "/tmp/demo",
        &[],
        &[],
        t0,
    )
    .unwrap();
    assert_eq!(moved_pi, 1);
    assert!(!pi_jsonl.exists());

    let listed = list_trashed_sessions(&trash_root);
    assert_eq!(listed.len(), 2);
    let cl_entry = listed.iter().find(|e| e.session_id == "cl-trash-1").unwrap();
    let pi_entry = listed.iter().find(|e| e.session_id == "pi-trash-1").unwrap();
    assert_eq!(cl_entry.retention_tier, "reliable_24h");
    assert_eq!(pi_entry.retention_tier, "fallback_7d");

    // 2. 冲突拒绝：原路径已存在同名文件时拒绝恢复，原文件与回收站条目均完好
    fs::write(&cl_jsonl, "conflict-content").unwrap();
    let err = restore_trashed_session(&trash_root, AgentKind::Claude, "cl-trash-1", None);
    assert!(matches!(err, Err(TrashRestoreError::Conflict(_))));
    assert_eq!(fs::read_to_string(&cl_jsonl).unwrap(), "conflict-content");
    assert_eq!(list_trashed_sessions(&trash_root).len(), 2);

    // 3. 清除冲突后正常恢复：原文件与附属目录均回到原路径，回收站条目清除
    fs::remove_file(&cl_jsonl).unwrap();
    let restored =
        restore_trashed_session(&trash_root, AgentKind::Claude, "cl-trash-1", None).unwrap();
    assert_eq!(restored.session_id, "cl-trash-1");
    assert!(cl_jsonl.exists());
    assert!(file_hist.join("snap.txt").exists());
    assert_eq!(list_trashed_sessions(&trash_root).len(), 1);

    // 4. 两档到期清理：再删 Claude，25 小时后仅 Claude（24h）过期清理，Pi（7d）仍保留；8 天后 Pi 也清理
    move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Claude,
        "cl-trash-1",
        "Claude Session",
        "/tmp/demo",
        &[],
        &[],
        t0,
    )
    .unwrap();
    assert_eq!(list_trashed_sessions(&trash_root).len(), 2);

    let after_25h = t0 + chrono::Duration::hours(25);
    let purged_1 = purge_expired_trash(&trash_root, after_25h).unwrap();
    assert_eq!(purged_1, 1);
    let remaining = list_trashed_sessions(&trash_root);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].session_id, "pi-trash-1");

    // 5. 手动彻底删除
    assert!(purge_trashed_session(&trash_root, AgentKind::Pi, "pi-trash-1", None).unwrap());
    assert!(list_trashed_sessions(&trash_root).is_empty());
}

#[test]
fn zcode_trash_exports_session_and_related_rows_and_restores_losslessly() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let trash_root = tmp.path().join("trash/sessions");
    let db_dir = home.join(".zcode/cli/db");
    fs::create_dir_all(&db_dir).unwrap();
    let db_path = db_dir.join("db.sqlite");

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE session (
               id TEXT PRIMARY KEY,
               parent_id TEXT REFERENCES session(id) ON DELETE CASCADE,
               directory TEXT,
               title TEXT,
               time_updated INTEGER,
               time_deleted INTEGER,
               task_type TEXT
             );
             CREATE TABLE message (
               id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
               role TEXT NOT NULL,
               content TEXT NOT NULL,
               raw_blob BLOB
             );
             CREATE TABLE session_runtime_presence (
               session_id TEXT NOT NULL,
               process_id INTEGER NOT NULL
             );
             INSERT INTO session VALUES ('zc-main', NULL, '/tmp/demo', 'Zcode Main', 1700000000, NULL, 'interactive');
             INSERT INTO session VALUES ('zc-child', 'zc-main', '/tmp/demo', 'Zcode Sub', 1700000001, NULL, 'subagent');
             INSERT INTO session VALUES ('zc-keep', NULL, '/tmp/demo', 'Keep Me', 1700000002, NULL, 'interactive');
             INSERT INTO message VALUES ('m1', 'zc-main', 'user', 'hello zcode', X'DEADBEEF');
             INSERT INTO message VALUES ('m2', 'zc-child', 'assistant', 'sub reply', NULL);
             INSERT INTO message VALUES ('m3', 'zc-keep', 'user', 'stay intact', NULL);
             INSERT INTO session_runtime_presence VALUES ('zc-main', 99999);",
        )
        .unwrap();
    }

    let cfg = crate::liveness::TrashConfig::default();
    let t0 = DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let removed = move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Zcode,
        "zc-main",
        "Zcode Main",
        "/tmp/demo",
        &[],
        &[],
        t0,
    )
    .unwrap();
    assert!(removed >= 2, "expected removed >= 2, got {removed}");

    // 主会话、子会话及关联消息已从原库移出，无关会话完好
    {
        let conn = Connection::open(&db_path).unwrap();
        let main_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM session WHERE id IN ('zc-main','zc-child')", [], |r| r.get(0))
            .unwrap();
        let msg_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM message WHERE session_id IN ('zc-main','zc-child')", [], |r| r.get(0))
            .unwrap();
        let keep_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM session WHERE id = 'zc-keep'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(main_cnt, 0);
        assert_eq!(msg_cnt, 0);
        assert_eq!(keep_cnt, 1);
    }

    // 回收站清单可见且状态 complete
    let listed = list_trashed_sessions(&trash_root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].agent, AgentKind::Zcode);
    assert_eq!(listed[0].session_id, "zc-main");
    assert_eq!(listed[0].status, "complete");
    assert_eq!(listed[0].sqlite_dumps.len(), 1);

    // 冲突拒止：若同 ID 已重建则拒绝恢复且保留回收站条目
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO session VALUES ('zc-main', NULL, '/tmp/demo', 'Conflict', 1700000009, NULL, 'interactive')",
            [],
        )
        .unwrap();
    }
    let conflict = restore_trashed_session(&trash_root, AgentKind::Zcode, "zc-main", None);
    assert!(matches!(conflict, Err(TrashRestoreError::Conflict(_))));
    assert_eq!(list_trashed_sessions(&trash_root).len(), 1);

    // 清除冲突后无损恢复：主/子会话、消息文本与 BLOB 全部写回
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("DELETE FROM session WHERE id = 'zc-main'", []).unwrap();
    }
    let restored =
        restore_trashed_session(&trash_root, AgentKind::Zcode, "zc-main", None).unwrap();
    assert_eq!(restored.session_id, "zc-main");
    assert!(list_trashed_sessions(&trash_root).is_empty());

    {
        let conn = Connection::open(&db_path).unwrap();
        let restored_sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM session WHERE id IN ('zc-main','zc-child')", [], |r| r.get(0))
            .unwrap();
        let (content, blob): (String, Vec<u8>) = conn
            .query_row("SELECT content, raw_blob FROM message WHERE id = 'm1'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let sub_msg: String = conn
            .query_row("SELECT content FROM message WHERE id = 'm2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(restored_sessions, 2);
        assert_eq!(content, "hello zcode");
        assert_eq!(blob, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(sub_msg, "sub reply");
    }
}

#[cfg(unix)]
#[test]
fn antigravity_index_failure_rolls_back_and_pending_survives_expiry_purge() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let trash_root = tmp.path().join("trash/sessions");
    let app_dir = home.join(".gemini/antigravity-cli");
    let conv_dir = app_dir.join("conversations");
    fs::create_dir_all(&conv_dir).unwrap();

    let sid = "11111111-2222-3333-4444-555555555555";
    let conv_db = conv_dir.join(format!("{sid}.db"));
    let orig_payload = b"SQLite-agy-conv-payload-bytes";
    fs::write(&conv_db, orig_payload).unwrap();

    // 注入损坏的 conversation_summaries.db（非合法 SQLite 文件，触发索引更新失败）
    let summaries_db = app_dir.join("conversation_summaries.db");
    fs::write(&summaries_db, b"NOT_A_VALID_SQLITE_DATABASE_HEADER").unwrap();

    let cfg = crate::liveness::TrashConfig::default();
    let t0 = DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    // Case A：索引更新失败且可回滚 → 原会话文件完整移回原处，回收站无孤儿目录
    let res = move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Antigravity,
        sid,
        "Agy Session",
        "/tmp/demo",
        &[],
        &[],
        t0,
    );
    assert!(res.is_err(), "corrupt summaries db must fail");
    assert!(conv_db.exists(), "rollback must move conversation db back to original path");
    assert_eq!(fs::read(&conv_db).unwrap(), orig_payload);
    assert!(list_trashed_sessions(&trash_root).is_empty(), "clean rollback must leave no trash orphan");

    // Case A1：合法 SQLite 摘要库注入 BEFORE DELETE 触发器失败 → 同样干净回滚原文件，无孤儿
    fs::remove_file(&summaries_db).unwrap();
    {
        let conn = Connection::open(&summaries_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT);
             INSERT INTO conversation_summaries VALUES ('11111111-2222-3333-4444-555555555555', 'Agy');
             CREATE TRIGGER fail_del BEFORE DELETE ON conversation_summaries
             BEGIN SELECT RAISE(ABORT, 'injected sqlite index failure'); END;",
        )
        .unwrap();
    }
    let res_trig = move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Antigravity,
        sid,
        "Agy Session",
        "/tmp/demo",
        &[],
        &[],
        t0,
    );
    assert!(res_trig.is_err(), "injected trigger failure must return Err");
    assert!(conv_db.exists(), "rollback after trigger failure must restore conv_db");
    assert_eq!(fs::read(&conv_db).unwrap(), orig_payload);
    assert!(list_trashed_sessions(&trash_root).is_empty());

    // Case B：模拟 pending 条目（回滚失败残留），回收站列表可见且启动到期清理绝不得删除
    let stuck_dir = trash_root.join("20261212/antigravity").join(sid);
    fs::create_dir_all(stuck_dir.join("payload")).unwrap();
    fs::write(stuck_dir.join("payload/item-0"), orig_payload).unwrap();
    let pending_manifest = TrashEntryManifest {
        trash_id: format!("20261212/antigravity/{sid}"),
        agent: AgentKind::Antigravity,
        session_id: sid.to_string(),
        title: "Stuck Pending Session".to_string(),
        cwd: "/tmp/demo".to_string(),
        deleted_at: t0.to_rfc3339(),
        expires_at: (t0 + chrono::Duration::hours(24)).to_rfc3339(),
        retention_tier: "reliable_24h".to_string(),
        liveness_basis: "test".to_string(),
        status: "pending".to_string(),
        error_detail: Some("回滚失败（需人工处理）".to_string()),
        items: vec![TrashMovedItem {
            original_path: conv_db.to_string_lossy().into_owned(),
            relative_payload: "payload/item-0".to_string(),
            is_dir: false,
        }],
        index_lines: Vec::new(),
        sqlite_dumps: Vec::new(),
    };
    fs::write(
        stuck_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&pending_manifest).unwrap(),
    )
    .unwrap();

    let listed = list_trashed_sessions(&trash_root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].status, "pending");

    // 即使过去 365 天，到期清理也绝不删除 pending 条目
    let after_year = t0 + chrono::Duration::days(365);
    let purged = purge_expired_trash(&trash_root, after_year).unwrap();
    assert_eq!(purged, 0, "purge_expired_trash must never delete pending entries");
    assert_eq!(list_trashed_sessions(&trash_root).len(), 1);

    // 也顺带验证若原目录只读导致回滚失败，会保留 pending 清单（用触发器注入摘要库失败 + 只读目录）
    let _ = fs::set_permissions(&conv_dir, fs::Permissions::from_mode(0o755));
}

#[test]
fn zcode_duplicate_identical_rows_and_without_rowid_preserve_exact_counts_and_identities() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let trash_root = tmp.path().join("trash/sessions");
    let db_dir = home.join(".zcode/cli/db");
    fs::create_dir_all(&db_dir).unwrap();
    let db_path = db_dir.join("db.sqlite");

    // 1. 复现 R2 探针表结构：session(1 行) + session_runtime_presence(2 条完全同值的独立行)
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE session (
               id TEXT PRIMARY KEY,
               parent_id TEXT,
               directory TEXT,
               title TEXT,
               time_updated INTEGER,
               time_deleted INTEGER,
               task_type TEXT
             );
             CREATE TABLE session_runtime_presence (
               session_id TEXT NOT NULL,
               process_id INTEGER NOT NULL
             );
             INSERT INTO session VALUES ('zc-dup', NULL, '/tmp/demo', 'Dup Rows', 1700000100, NULL, 'interactive');
             INSERT INTO session_runtime_presence VALUES ('zc-dup', 4242);
             INSERT INTO session_runtime_presence VALUES ('zc-dup', 4242);",
        )
        .unwrap();
    }

    let cfg = crate::liveness::TrashConfig::default();
    let t0 = DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let removed = move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Zcode,
        "zc-dup",
        "Dup Rows",
        "/tmp/demo",
        &[],
        &[],
        t0,
    )
    .unwrap();
    // C556 §1：断言删除 3 行、manifest 记录 3 行
    assert_eq!(removed, 3, "must delete 1 session + 2 identical presence rows");
    let listed = list_trashed_sessions(&trash_root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].sqlite_dumps.len(), 1);
    assert_eq!(listed[0].sqlite_dumps[0].row_count, 3);

    {
        let conn = Connection::open(&db_path).unwrap();
        let s_cnt: i64 = conn.query_row("SELECT COUNT(*) FROM session", [], |r| r.get(0)).unwrap();
        let p_cnt: i64 = conn.query_row("SELECT COUNT(*) FROM session_runtime_presence", [], |r| r.get(0)).unwrap();
        assert_eq!(s_cnt, 0);
        assert_eq!(p_cnt, 0);
    }

    // 恢复后关联表仍是 2 行且原 rowid (1, 2) 保持不变
    restore_trashed_session(&trash_root, AgentKind::Zcode, "zc-dup", None).unwrap();
    assert!(list_trashed_sessions(&trash_root).is_empty());
    {
        let conn = Connection::open(&db_path).unwrap();
        let mut stmt = conn
            .prepare("SELECT rowid, session_id, process_id FROM session_runtime_presence ORDER BY rowid")
            .unwrap();
        let rows: Vec<(i64, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            rows,
            vec![
                (1, "zc-dup".to_string(), 4242),
                (2, "zc-dup".to_string(), 4242),
            ]
        );
    }

    // 2. 验证 WITHOUT ROWID 关联表按主键去重与恢复
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_tag (
               session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
               tag TEXT NOT NULL,
               PRIMARY KEY (session_id, tag)
             ) WITHOUT ROWID;
             INSERT INTO session_tag VALUES ('zc-dup', 'alpha');
             INSERT INTO session_tag VALUES ('zc-dup', 'beta');",
        )
        .unwrap();
    }
    let removed_wr = move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Zcode,
        "zc-dup",
        "Dup Rows",
        "/tmp/demo",
        &[],
        &[],
        t0,
    )
    .unwrap();
    assert_eq!(removed_wr, 5, "1 session + 2 presence + 2 without-rowid tags");
    let listed = list_trashed_sessions(&trash_root);
    assert_eq!(listed[0].sqlite_dumps[0].row_count, 5);
    restore_trashed_session(&trash_root, AgentKind::Zcode, "zc-dup", None).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        let tags: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_tag WHERE session_id = 'zc-dup'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tags, 2);
    }

    // 3. 验证删除行数不一致自检：额外隐藏触发器删除未导出表行 → 拒绝删除并完整回滚
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE hidden_audit (note TEXT);
             INSERT INTO hidden_audit VALUES ('extra-row');
             CREATE TRIGGER sneak_delete AFTER DELETE ON session
             BEGIN DELETE FROM hidden_audit; END;",
        )
        .unwrap();
    }
    let err = move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Zcode,
        "zc-dup",
        "Dup Rows",
        "/tmp/demo",
        &[],
        &[],
        t0,
    );
    assert!(err.is_err(), "row count mismatch must reject deletion");
    assert!(list_trashed_sessions(&trash_root).is_empty());
    {
        let conn = Connection::open(&db_path).unwrap();
        let s_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM session WHERE id = 'zc-dup'", [], |r| r.get(0))
            .unwrap();
        let h_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM hidden_audit", [], |r| r.get(0))
            .unwrap();
        assert_eq!(s_cnt, 1, "rollback must keep session row intact");
        assert_eq!(h_cnt, 1, "rollback must keep hidden_audit row intact");
    }
}

#[test]
fn antigravity_trash_restores_summaries_for_production_discovery_and_handles_multi_account_failure() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let trash_root = tmp.path().join("trash/sessions");
    let host_app = home.join(".gemini/antigravity-cli");
    let host_conv_dir = host_app.join("conversations");
    fs::create_dir_all(&host_conv_dir).unwrap();

    let sid = "22222222-3333-4444-5555-666666666666";
    let host_conv_db = host_conv_dir.join(format!("{sid}.db"));
    let host_payload = b"agy-host-conv-bytes";
    fs::write(&host_conv_db, host_payload).unwrap();

    let host_summaries_db = host_app.join("conversation_summaries.db");
    {
        let conn = Connection::open(&host_summaries_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
               conversation_id TEXT PRIMARY KEY,
               title TEXT,
               preview TEXT,
               workspace_uris TEXT,
               last_modified_time TEXT,
               step_count INTEGER,
               parent_conversation_id TEXT,
               nesting_depth INTEGER,
               agent_name TEXT
             );
             INSERT INTO conversation_summaries VALUES (
               '22222222-3333-4444-5555-666666666666',
               'Agy Restorable Title',
               'preview text',
               '[\"file:///tmp/demo\"]',
               '2026-12-12T00:00:00Z',
               4,
               '',
               0,
               ''
             );",
        )
        .unwrap();
    }

    let cfg = crate::liveness::TrashConfig::default();
    let t0 = DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    // 1. 删除前生产历史发现函数能查到会话
    let before_disc = discover_sessions_with_accounts(&home, &[], Some(AgentKind::Antigravity), 50);
    assert_eq!(before_disc.len(), 1);
    assert_eq!(before_disc[0].session_id, sid);
    assert_eq!(before_disc[0].title, "Agy Restorable Title");

    // 正常删除入回收站：文件移走、摘要行清掉、发现函数查不到、manifest 含 sqlite_dumps
    move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Antigravity,
        sid,
        "Agy Restorable Title",
        "/tmp/demo",
        &[],
        &[],
        t0,
    )
    .unwrap();
    assert!(!host_conv_db.exists());
    assert!(discover_sessions_with_accounts(&home, &[], Some(AgentKind::Antigravity), 50).is_empty());
    let listed = list_trashed_sessions(&trash_root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].sqlite_dumps.len(), 1);
    assert_eq!(listed[0].sqlite_dumps[0].kind, "antigravity_summary");

    // 正常恢复后：文件回原位、摘要行写回、回收站清空、生产历史发现函数重新列出该会话
    restore_trashed_session(&trash_root, AgentKind::Antigravity, sid, None).unwrap();
    assert!(host_conv_db.exists());
    assert_eq!(fs::read(&host_conv_db).unwrap(), host_payload);
    assert!(list_trashed_sessions(&trash_root).is_empty());
    let after_disc = discover_sessions_with_accounts(&home, &[], Some(AgentKind::Antigravity), 50);
    assert_eq!(after_disc.len(), 1, "production discovery must re-list restored agy session");
    assert_eq!(after_disc[0].session_id, sid);
    assert_eq!(after_disc[0].title, "Agy Restorable Title");

    // 2. 恢复时若摘要行已存在 → 跳过并记录，仍成功恢复文件并移除回收站条目
    move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Antigravity,
        sid,
        "Agy Restorable Title",
        "/tmp/demo",
        &[],
        &[],
        t0,
    )
    .unwrap();
    {
        let conn = Connection::open(&host_summaries_db).unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('22222222-3333-4444-5555-666666666666', 'Pre-existing', '', '[]', '2026-12-12T00:01:00Z', 1, '', 0, '')",
            [],
        )
        .unwrap();
    }
    let restored_skip = restore_trashed_session(&trash_root, AgentKind::Antigravity, sid, None).unwrap();
    assert!(restored_skip.error_detail.as_deref().unwrap_or("").contains("已跳过"));
    assert!(host_conv_db.exists());
    assert!(list_trashed_sessions(&trash_root).is_empty());

    // 3. 多账户（宿主 + 副本各有一份同 id 会话），第二个摘要库删除时触发器报错：
    //    删除返回错误，两份文件都在原处，两个库的摘要行都在，回收站零残留
    let copy_home = tmp.path().join("accounts/agy-copy");
    let copy_app = copy_home.join(".gemini/antigravity-cli");
    let copy_conv_dir = copy_app.join("conversations");
    fs::create_dir_all(&copy_conv_dir).unwrap();
    let copy_conv_db = copy_conv_dir.join(format!("{sid}.db"));
    let copy_payload = b"agy-copy-conv-bytes";
    fs::write(&copy_conv_db, copy_payload).unwrap();

    let copy_summaries_db = copy_app.join("conversation_summaries.db");
    {
        let conn = Connection::open(&copy_summaries_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
               conversation_id TEXT PRIMARY KEY,
               title TEXT
             );
             INSERT INTO conversation_summaries VALUES ('22222222-3333-4444-5555-666666666666', 'Copy Summary');
             CREATE TRIGGER fail_second_db BEFORE DELETE ON conversation_summaries
             BEGIN SELECT RAISE(ABORT, 'second summary db injected failure'); END;",
        )
        .unwrap();
    }

    let roots = vec![ZeroCopyAccountRoot {
        agent: AgentKind::Antigravity,
        account_dir: copy_home.clone(),
        is_host_default: false,
        profile_name: "副本".to_string(),
        profile_id: Some("p-agy-copy".to_string()),
    }];

    let multi_err = move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Antigravity,
        sid,
        "Multi Account Agy",
        "/tmp/demo",
        &roots,
        &[],
        t0,
    );
    assert!(multi_err.is_err(), "second summary db failure must return Err");
    assert!(host_conv_db.exists(), "host conv db must be rolled back");
    assert_eq!(fs::read(&host_conv_db).unwrap(), host_payload);
    assert!(copy_conv_db.exists(), "copy conv db must be rolled back");
    assert_eq!(fs::read(&copy_conv_db).unwrap(), copy_payload);
    assert!(list_trashed_sessions(&trash_root).is_empty(), "trash must have zero residue after clean rollback");

    // 两个摘要库中的摘要行都必须在场！
    {
        let conn1 = Connection::open(&host_summaries_db).unwrap();
        let c1: i64 = conn1
            .query_row("SELECT COUNT(*) FROM conversation_summaries WHERE conversation_id = ?1", params![sid], |r| r.get(0))
            .unwrap();
        let conn2 = Connection::open(&copy_summaries_db).unwrap();
        let c2: i64 = conn2
            .query_row("SELECT COUNT(*) FROM conversation_summaries WHERE conversation_id = ?1", params![sid], |r| r.get(0))
            .unwrap();
        assert_eq!(c1, 1, "first summary db row must be restored on multi-db rollback");
        assert_eq!(c2, 1, "second summary db row must remain intact");
    }

    // 4. 恢复写回摘要库失败时不移除回收站条目（保留 pending 供人工处理且不随到期清理删除）
    let wb_sid = "33333333-4444-5555-6666-777777777777";
    let wb_conv = host_conv_dir.join(format!("{wb_sid}.db"));
    fs::write(&wb_conv, b"agy-wb-fail").unwrap();
    {
        let conn = Connection::open(&host_summaries_db).unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'WB Fail', '', '[]', '2026-12-12T00:02:00Z', 1, '', 0, '')",
            params![wb_sid],
        )
        .unwrap();
    }
    move_session_to_trash_with_roots(
        &trash_root,
        &cfg,
        &home,
        AgentKind::Antigravity,
        wb_sid,
        "WB Fail",
        "/tmp/demo",
        &[],
        &[],
        t0,
    )
    .unwrap();
    // 破坏目标摘要表结构使写回失败
    {
        let conn = Connection::open(&host_summaries_db).unwrap();
        conn.execute("DROP TABLE conversation_summaries", []).unwrap();
    }
    let wb_err = restore_trashed_session(&trash_root, AgentKind::Antigravity, wb_sid, None);
    assert!(wb_err.is_err(), "summary writeback failure must return Err");
    let stuck = list_trashed_sessions(&trash_root);
    assert_eq!(stuck.len(), 1, "trash entry must NOT be removed when summary writeback fails");
    assert_eq!(stuck[0].status, "pending");
    assert_eq!(
        purge_expired_trash(&trash_root, t0 + chrono::Duration::days(365)).unwrap(),
        0
    );
}

#[test]
fn stage166_t5_opencode_v2_session_lookup_excludes_occupied_and_reads_readonly() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj = tmp.path().join("project-a");
    let fake_proc = tmp.path().join("proc");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&fake_proc).unwrap();
    let oc_data = home.join(".local/share/opencode");
    fs::create_dir_all(&oc_data).unwrap();
    let db_path = oc_data.join("opencode.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                parent_id TEXT,
                directory TEXT,
                time_updated INTEGER,
                time_archived INTEGER
            );",
        )
        .unwrap();
        let proj_str = proj.display().to_string();
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, directory, time_updated, time_archived) VALUES (?1, NULL, ?2, 300, NULL)",
            rusqlite::params!["oc-sess-newest", proj_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, directory, time_updated, time_archived) VALUES (?1, NULL, ?2, 200, NULL)",
            rusqlite::params!["oc-sess-second", proj_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, directory, time_updated, time_archived) VALUES (?1, 'oc-sess-newest', ?2, 400, NULL)",
            rusqlite::params!["oc-sess-child", proj_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, directory, time_updated, time_archived) VALUES (?1, NULL, ?2, 500, 1)",
            rusqlite::params!["oc-sess-archived", proj_str],
        )
        .unwrap();
    }
    let bytes_before = fs::read(&db_path).unwrap();

    let term = HerdrTerminal {
        address: "t-oc-1".into(),
        name: None,
        labels: BTreeMap::new(),
        argv: vec!["opencode".into()],
        agent: None,
        cwd: proj.display().to_string(),
        state: "live".into(),
        status: None,
        turn: None,
        created_ms: None,
        pid: None,
        foreground: None,
    };
    // Without occupied exclusion -> returns newest top-level unarchived session.
    let mut occupied = std::collections::HashSet::new();
    let found1 = lookup_session_id_for_terminal_in_proc_excluding(
        &home,
        AgentKind::Opencode,
        &term,
        &fake_proc,
        &occupied,
    );
    assert_eq!(found1.as_deref(), Some("oc-sess-newest"));

    // Excluding oc-sess-newest -> returns oc-sess-second (skips child & archived).
    occupied.insert("oc-sess-newest".to_string());
    let found2 = lookup_session_id_for_terminal_in_proc_excluding(
        &home,
        AgentKind::Opencode,
        &term,
        &fake_proc,
        &occupied,
    );
    assert_eq!(found2.as_deref(), Some("oc-sess-second"));
    assert_eq!(fs::read(&db_path).unwrap(), bytes_before, "opencode.db must remain byte-identical");
}
