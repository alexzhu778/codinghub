//! Boundary unit tests for `grok_store` (>= 8 tests).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, symlink};

use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_kimi_grok_stores::error::StoreError;
use ovis_kimi_grok_stores::grok_store::{
    GrokLsofFile, GrokPaneRef, GrokSystem, HerdrAgentSession, grok_active_session,
    grok_held_sessions_from_lsof, grok_held_sessions_with_proc, grok_held_transcript_with,
    grok_home_from_environment, grok_lsof_evidence, grok_owner_pid_with_proc, grok_pane_processes,
    grok_session_groups, grok_transcript_path, is_grok_executable, reported_session_path,
    resolve_grok_session_with,
};
use serde_json::json;
use tempfile::TempDir;

fn make_proc_info(procs: Vec<(u64, Vec<&str>)>) -> PaneProcessInfo {
    PaneProcessInfo {
        foreground_process_group_id: None,
        foreground_processes: procs
            .into_iter()
            .map(|(pid, argv)| PaneProcessInfoProcess {
                argv: Some(argv.into_iter().map(str::to_owned).collect()),
                argv0: None,
                cmdline: None,
                cwd: None,
                name: "proc".to_owned(),
                pid,
            })
            .collect(),
        pane_id: "p1".to_owned(),
        shell_pid: Some(1),
        tty: None,
    }
}

#[test]
fn grok_01_executable_matching_rules() {
    assert!(is_grok_executable("/usr/local/bin/grok"));
    assert!(is_grok_executable("/opt/grok-1.0.52-linux-x86_64"));
    assert!(is_grok_executable("C:\\Tools\\GROK.EXE"));
    assert!(is_grok_executable("/tmp/grok.mjs (deleted)"));
    assert!(is_grok_executable("/tmp/grok-cli.cjs"));
    assert!(!is_grok_executable("/usr/bin/grokking"));
    assert!(!is_grok_executable("/usr/bin/node"));
    assert!(!is_grok_executable(""));
}

#[test]
fn grok_02_pane_processes_filters_direct_and_launcher() {
    let info = make_proc_info(vec![
        (10, vec!["/bin/bash"]),
        (20, vec!["/usr/bin/grok-1.0.52", "--chat"]),
        (30, vec!["/usr/local/bin/bun", "/app/grok.js"]),
        (40, vec!["node.exe", "other.js"]),
    ]);
    assert_eq!(grok_pane_processes(&info), vec![20, 30]);
}

#[test]
fn grok_03_home_from_environment_precedence_and_absolute_check() {
    assert_eq!(
        grok_home_from_environment("HOME=/home/alice\0GROK_HOME=/custom/grok\0"),
        Some(PathBuf::from("/custom/grok"))
    );
    assert_eq!(
        grok_home_from_environment("HOME=/home/alice\0"),
        Some(PathBuf::from("/home/alice/.grok"))
    );
    assert_eq!(
        grok_home_from_environment("USERPROFILE=/users/bob\0"),
        Some(PathBuf::from("/users/bob/.grok"))
    );
    assert_eq!(
        grok_home_from_environment("GROK_HOME=relative/path\0"),
        None
    );
    assert_eq!(grok_home_from_environment("PATH=/usr/bin\0"), None);
}

#[test]
fn grok_04_transcript_path_unique_duplicate_and_invalid_id() {
    let tmp = TempDir::new().unwrap();
    let home = fs::canonicalize(tmp.path()).unwrap();
    let s1 = home.join("sessions").join("group_a").join("sess_1");
    let s2 = home.join("sessions").join("group_b").join("sess_dup");
    let s3 = home.join("sessions").join("group_a").join("sess_dup");
    fs::create_dir_all(&s1).unwrap();
    fs::create_dir_all(&s2).unwrap();
    fs::create_dir_all(&s3).unwrap();
    fs::write(s1.join("updates.jsonl"), "").unwrap();
    fs::write(s2.join("updates.jsonl"), "").unwrap();
    fs::write(s3.join("updates.jsonl"), "").unwrap();

    let groups = grok_session_groups(&home).unwrap();
    assert_eq!(groups.groups.len(), 2);

    assert_eq!(
        grok_transcript_path(&home, "sess_1").unwrap(),
        Some(s1.join("updates.jsonl"))
    );
    assert_eq!(grok_transcript_path(&home, "missing_id").unwrap(), None);
    assert!(matches!(
        grok_transcript_path(&home, "sess_dup"),
        Err(StoreError::AmbiguousSession(_))
    ));
    assert!(matches!(
        grok_transcript_path(&home, "../escape"),
        Err(StoreError::InvalidArgument(_))
    ));
}

#[test]
fn grok_05_lsof_evidence_parses_and_rejects_truncated_or_malformed() {
    let valid =
        "ftxt\nn/usr/local/bin/grok\nf12\nD0x1000004\ni98765\nn/tmp/events.jsonl\nfcwd\nn/work\n";
    let ev = grok_lsof_evidence(valid).unwrap();
    assert_eq!(ev.executable.as_deref(), Some("/usr/local/bin/grok"));
    assert_eq!(ev.files.len(), 1);
    assert_eq!(ev.files[0].dev, Some(0x1000004));
    assert_eq!(ev.files[0].ino, Some(98765));
    assert_eq!(ev.files[0].path, "/tmp/events.jsonl");

    // Missing trailing newline -> truncated
    assert!(matches!(
        grok_lsof_evidence("ftxt\nn/usr/bin/grok"),
        Err(StoreError::InvalidFormat(_))
    ));
    // Missing name field
    assert!(matches!(
        grok_lsof_evidence("f5\nD0x1\ni2\n"),
        Err(StoreError::InvalidFormat(_))
    ));
    // Duplicate name field
    assert!(matches!(
        grok_lsof_evidence("f5\nn/a\nn/b\n"),
        Err(StoreError::InvalidFormat(_))
    ));
}

#[test]
fn grok_06_held_sessions_from_lsof_and_reported_session_path() {
    let tmp = TempDir::new().unwrap();
    let home = fs::canonicalize(tmp.path()).unwrap();
    let dir_a = home.join("sessions").join("g1").join("sess_a");
    let dir_b = home.join("sessions").join("g1").join("sess_b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    let ev_a = dir_a.join("events.jsonl");
    let up_a = dir_a.join("updates.jsonl");
    fs::write(&ev_a, "{}\n").unwrap();
    fs::write(&up_a, "{}\n").unwrap();

    #[cfg(unix)]
    {
        let meta = fs::metadata(&ev_a).unwrap();
        let files = vec![GrokLsofFile {
            path: ev_a.to_string_lossy().into_owned(),
            dev: Some(meta.dev()),
            ino: Some(meta.ino()),
        }];
        let held = grok_held_sessions_from_lsof(&files, &home).unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(
            reported_session_path(&home, "sess_a", &held).unwrap(),
            Some(up_a.clone())
        );

        // Equal mtime tie fails closed
        let mut tied = HashMap::new();
        tied.insert(dir_a.clone(), 1000.0);
        tied.insert(dir_b.clone(), 1000.0);
        assert_eq!(reported_session_path(&home, "sess_a", &tied).unwrap(), None);

        // Wrong inode fails closed
        let bad_files = vec![GrokLsofFile {
            path: ev_a.to_string_lossy().into_owned(),
            dev: Some(meta.dev()),
            ino: Some(meta.ino() + 1),
        }];
        assert!(matches!(
            grok_held_sessions_from_lsof(&bad_files, &home),
            Err(StoreError::InvalidFormat(_))
        ));
    }
}

#[test]
fn grok_07_active_session_picks_strictly_latest_and_rejects_ties_or_invalid() {
    let tmp = TempDir::new().unwrap();
    let home = fs::canonicalize(tmp.path()).unwrap();
    let reg = home.join("active_sessions.json");

    fs::write(
        &reg,
        json!([
            {"session_id": "s1", "pid": 42, "pid_start": 100, "opened_at": "2026-04-01T10:00:00.000Z"},
            {"session_id": "s2", "pid": 42, "pid_start": 100, "opened_at": "2026-04-01T10:00:05.000Z", "cwd": "/work"},
            {"session_id": "s3", "pid": 99, "pid_start": 100, "opened_at": "2026-04-01T11:00:00.000Z"}
        ])
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        grok_active_session(&home, 42, 100).unwrap(),
        Some("s2".to_owned())
    );
    assert_eq!(grok_active_session(&home, 42, 101).unwrap(), None);

    // Millisecond tie fails closed
    fs::write(
        &reg,
        json!([
            {"session_id": "s1", "pid": 42, "pid_start": 100, "opened_at": "2026-04-01T10:00:05.000Z"},
            {"session_id": "s2", "pid": 42, "pid_start": 100, "opened_at": "2026-04-01T10:00:05.000Z"}
        ])
        .to_string(),
    )
    .unwrap();
    assert!(matches!(
        grok_active_session(&home, 42, 100),
        Err(StoreError::AmbiguousSession(_))
    ));

    // Malformed entry fails closed
    fs::write(&reg, json!([{"session_id": "../bad", "pid": 42, "pid_start": 100, "opened_at": "2026-04-01T10:00:05.000Z"}]).to_string()).unwrap();
    assert!(matches!(
        grok_active_session(&home, 42, 100),
        Err(StoreError::InvalidFormat(_))
    ));
}

#[test]
fn grok_08_owner_pid_linux_direct_and_launcher_child_via_fake_proc() {
    let tmp = TempDir::new().unwrap();
    let proc_root = tmp.path();

    // Launcher pid 500 -> child pid 501 (grok) in same pgrp 500
    let p500 = proc_root.join("500");
    let p501 = proc_root.join("501");
    fs::create_dir_all(p500.join("task").join("500")).unwrap();
    fs::create_dir_all(&p501).unwrap();
    fs::write(p500.join("task").join("500").join("children"), "501").unwrap();
    // /proc/<pid>/stat: pid (comm) state ppid pgrp ... (22nd field starttime = field index 19 after ') ')
    let stat_line = |pid: u64, pgrp: u64, start: u64| {
        let mut fields = vec!["S".to_owned(), "1".to_owned(), pgrp.to_string()];
        while fields.len() < 19 {
            fields.push("0".to_owned());
        }
        fields.push(start.to_string());
        format!("{pid} (grok) {}", fields.join(" "))
    };
    fs::write(p500.join("stat"), stat_line(500, 500, 1234)).unwrap();
    fs::write(p501.join("stat"), stat_line(501, 500, 1235)).unwrap();

    #[cfg(unix)]
    {
        let fake_bin = tmp.path().join("grok-1.0.52");
        fs::write(&fake_bin, "").unwrap();
        symlink(&fake_bin, p501.join("exe")).unwrap();

        let info = make_proc_info(vec![(500, vec!["bun", "grok.js"])]);
        assert_eq!(
            grok_owner_pid_with_proc(&info, "linux", proc_root),
            Some(501)
        );
        // Darwin returns launcher directly
        assert_eq!(
            grok_owner_pid_with_proc(&info, "darwin", proc_root),
            Some(500)
        );
        // Windows returns None
        assert_eq!(grok_owner_pid_with_proc(&info, "win32", proc_root), None);
    }
}

#[test]
fn grok_09_resolve_grok_session_and_held_transcript_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let home = root.join("grok_home");
    let proc_root = root.join("proc");

    let sess_dir = home.join("sessions").join("g1").join("sess_live");
    fs::create_dir_all(&sess_dir).unwrap();
    let ev = sess_dir.join("events.jsonl");
    let up = sess_dir.join("updates.jsonl");
    fs::write(&ev, "{}\n").unwrap();
    fs::write(&up, "{}\n").unwrap();

    let p777 = proc_root.join("777");
    fs::create_dir_all(p777.join("fd")).unwrap();
    let mut fields = vec!["S".to_owned(), "1".to_owned(), "777".to_owned()];
    while fields.len() < 19 {
        fields.push("0".to_owned());
    }
    fields.push("9999".to_owned());
    fs::write(
        p777.join("stat"),
        format!("777 (grok) {}", fields.join(" ")),
    )
    .unwrap();
    fs::write(
        p777.join("environ"),
        format!("GROK_HOME={}\0", home.display()),
    )
    .unwrap();
    fs::write(
        home.join("active_sessions.json"),
        json!([{"session_id": "sess_live", "pid": 777, "pid_start": 9999, "opened_at": "2026-04-01T12:00:00.000Z"}]).to_string(),
    )
    .unwrap();

    #[cfg(unix)]
    {
        let fake_bin = root.join("grok");
        fs::write(&fake_bin, "").unwrap();
        symlink(&fake_bin, p777.join("exe")).unwrap();
        symlink(&ev, p777.join("fd").join("3")).unwrap();

        let held = grok_held_sessions_with_proc(777, &home, &proc_root).unwrap();
        assert_eq!(held.len(), 1);

        struct MockSys {
            proc_root: PathBuf,
            info: PaneProcessInfo,
        }
        impl GrokSystem for MockSys {
            fn pane_process_info(&self, _pane_id: &str) -> Option<PaneProcessInfo> {
                Some(self.info.clone())
            }
            fn proc_root(&self) -> &Path {
                &self.proc_root
            }
        }
        let sys = MockSys {
            proc_root,
            info: make_proc_info(vec![(777, vec!["/usr/bin/grok"])]),
        };

        let pane_unreported = GrokPaneRef {
            pane_id: "p1".to_owned(),
            agent: Some("grok".to_owned()),
            agent_session: None,
        };
        let resolved = resolve_grok_session_with(&pane_unreported, None, "linux", &sys)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.pid, 777);
        assert_eq!(resolved.path, up);

        let held_path = grok_held_transcript_with(&pane_unreported, None, "linux", &sys).unwrap();
        assert_eq!(held_path, Some(up.clone()));

        let pane_reported = GrokPaneRef {
            pane_id: "p1".to_owned(),
            agent: Some("grok".to_owned()),
            agent_session: Some(HerdrAgentSession {
                agent: "grok".to_owned(),
                kind: "id".to_owned(),
                source: "herdr:grok".to_owned(),
                value: "sess_live".to_owned(),
            }),
        };
        let resolved2 = resolve_grok_session_with(&pane_reported, Some(&home), "linux", &sys)
            .unwrap()
            .unwrap();
        assert_eq!(resolved2.path, up);

        // Unsupported engine fails with UnsupportedEngine
        let bad_pane = GrokPaneRef {
            pane_id: "p1".to_owned(),
            agent: Some("copilot".to_owned()),
            agent_session: None,
        };
        assert!(matches!(
            resolve_grok_session_with(&bad_pane, Some(&home), "linux", &sys),
            Err(StoreError::UnsupportedEngine(_))
        ));
    }
}
