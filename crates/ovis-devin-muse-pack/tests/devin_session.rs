//! Unit tests for `devin_session` (`server/devin-session.ts`).

use std::collections::HashMap;
use std::io;

use ovis_devin_muse_pack::{
    DevinLockError, DevinProc, ProcStat, devin_lock_proof, devin_session_for_pane,
    is_devin_process_for_platform,
};
use ovis_herdr_layout::types::{AgentSessionInfo, HerdrPane};

#[derive(Default)]
struct MockProc {
    uid: u32,
    files: HashMap<String, String>,
    dirs: HashMap<String, Vec<String>>,
    links: HashMap<String, String>,
    reals: HashMap<String, String>,
    stats: HashMap<String, ProcStat>,
    lstats: HashMap<String, ProcStat>,
}

impl DevinProc for MockProc {
    fn read(&self, path: &str) -> io::Result<String> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path))
    }

    fn list(&self, path: &str) -> io::Result<Vec<String>> {
        self.dirs
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path))
    }

    fn link(&self, path: &str) -> io::Result<String> {
        self.links
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path))
    }

    fn real(&self, path: &str) -> io::Result<String> {
        self.reals
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path))
    }

    fn stat(&self, path: &str, follow: bool) -> io::Result<ProcStat> {
        let table = if follow { &self.stats } else { &self.lstats };
        table
            .get(path)
            .or_else(|| self.stats.get(path))
            .copied()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path))
    }

    fn uid(&self) -> u32 {
        self.uid
    }
}

fn proc_stat_line(comm: &str, ppid: i64, starttime: &str) -> String {
    // Fields after ") ": state(0) ppid(1) pgrp(2) ... starttime(19)
    let mut fields = vec!["S".to_string(), ppid.to_string()];
    for _ in 2..19 {
        fields.push("0".to_string());
    }
    fields.push(starttime.to_string());
    format!("100 ({comm}) {}", fields.join(" "))
}

fn valid_mock_proc() -> MockProc {
    let mut p = MockProc {
        uid: 1000,
        ..Default::default()
    };
    let dir_stat = ProcStat {
        dev: 1,
        ino: 10,
        uid: 1000,
        is_file: false,
        is_dir: true,
    };
    let db_stat = ProcStat {
        dev: 1,
        ino: 20,
        uid: 1000,
        is_file: true,
        is_dir: false,
    };
    let exe_stat = ProcStat {
        dev: 2,
        ino: 30,
        uid: 1000,
        is_file: true,
        is_dir: false,
    };
    let lock_stat = ProcStat {
        dev: 1,
        ino: 40,
        uid: 1000,
        is_file: true,
        is_dir: false,
    };

    for d in ["/data/devin", "/data/devin/session_locks"] {
        p.lstats.insert(d.to_string(), dir_stat);
        p.reals.insert(d.to_string(), d.to_string());
    }
    p.lstats
        .insert("/data/devin/sessions.db".to_string(), db_stat);
    p.reals.insert(
        "/data/devin/sessions.db".to_string(),
        "/data/devin/sessions.db".to_string(),
    );

    // Outer pid 500
    p.stats.insert("/proc/500".to_string(), dir_stat);
    p.stats.insert("/proc/500/exe".to_string(), exe_stat);
    p.files.insert(
        "/proc/500/stat".to_string(),
        proc_stat_line("devin", 1, "12345"),
    );
    p.files.insert(
        "/proc/500/cmdline".to_string(),
        "/usr/bin/devin\0".to_string(),
    );
    p.dirs
        .insert("/proc/500/task".to_string(), vec!["500".to_string()]);
    p.files.insert(
        "/proc/500/task/500/children".to_string(),
        "501\n".to_string(),
    );

    // Child ACP pid 501
    p.stats.insert("/proc/501".to_string(), dir_stat);
    p.stats.insert("/proc/501/exe".to_string(), exe_stat);
    p.files.insert(
        "/proc/501/stat".to_string(),
        proc_stat_line("devin", 500, "12350"),
    );
    p.files.insert(
        "/proc/501/cmdline".to_string(),
        "/usr/bin/devin\0acp\0".to_string(),
    );
    p.dirs
        .insert("/proc/501/fd".to_string(), vec!["7".to_string()]);
    let lock_path = "/data/devin/session_locks/abc-123.lock";
    p.links
        .insert("/proc/501/fd/7".to_string(), lock_path.to_string());
    p.stats.insert("/proc/501/fd/7".to_string(), lock_stat);
    p.lstats.insert(lock_path.to_string(), lock_stat);
    p.reals.insert(lock_path.to_string(), lock_path.to_string());
    p.files.insert(
        "/proc/501/fdinfo/7".to_string(),
        "pos:\t0\nflags:\t0100002\nlock:\t1: FLOCK  ADVISORY  WRITE 501 00:1a:40 0 EOF\n"
            .to_string(),
    );
    p
}

fn make_pane(pane_id: &str, agent: Option<&str>, session_id: Option<&str>) -> HerdrPane {
    HerdrPane {
        core_status_time: None,
        agent_session: session_id.map(|id| AgentSessionInfo {
            agent: "devin".to_string(),
            kind: "id".to_string(),
            value: id.to_string(),
            source: "herdr".to_string(),
        }),
        acp_child: None,
        acp_hold: None,
        parent_pane_id: None,
        own_tab: None,
        agent_kind: None,
        agent_message: None,
        agent_progress: None,
        plan: None,
        pane_id: pane_id.to_string(),
        terminal_id: "t1".to_string(),
        grid: None,
        workspace_id: "w1".to_string(),
        tab_id: "tab1".to_string(),
        agent: agent.map(ToString::to_string),
        agent_status: "idle".to_string(),
        cwd: Some("/repo".to_string()),
        foreground_cwd: None,
        title: None,
        terminal_title: None,
        label: None,
        labels: None,
        focused: false,
        revision: 0,
    }
}

#[test]
fn recognizes_devin_executables_on_unix_and_windows() {
    assert!(is_devin_process_for_platform(&["devin".to_string()], false));
    assert!(is_devin_process_for_platform(
        &["/usr/local/bin/devin".to_string()],
        false
    ));
    assert!(!is_devin_process_for_platform(
        &["/usr/local/bin/DEVIN".to_string()],
        false
    ));
    assert!(is_devin_process_for_platform(
        &[r"C:\bin\DEVIN.EXE".to_string()],
        true
    ));
    assert!(!is_devin_process_for_platform(
        &["devin-helper".to_string()],
        false
    ));
}

#[test]
fn devin_lock_proof_succeeds_for_valid_acp_child_flock() {
    let p = valid_mock_proc();
    let proof = devin_lock_proof(500, "/data/devin/sessions.db", &p).expect("proof");
    assert_eq!(proof.session, "abc-123");
    assert_eq!(
        proof.binding,
        r#"[500,"12345","2:30",501,"12350",1,40,"7",1,20]"#
    );
}

#[test]
fn devin_lock_proof_returns_missing_when_locks_dir_or_children_file_absent() {
    let mut p = valid_mock_proc();
    p.lstats.remove("/data/devin/session_locks");
    let err = devin_lock_proof(500, "/data/devin/sessions.db", &p).expect_err("missing");
    assert!(err.is_missing());

    let mut p2 = valid_mock_proc();
    p2.files.remove("/proc/500/task/500/children");
    let err2 = devin_lock_proof(500, "/data/devin/sessions.db", &p2).expect_err("missing");
    assert!(err2.is_missing());
}

#[test]
fn devin_lock_proof_returns_unavailable_on_foreign_owner_or_two_locks() {
    let mut p = valid_mock_proc();
    p.lstats.get_mut("/data/devin/sessions.db").expect("db").uid = 9999;
    let err = devin_lock_proof(500, "/data/devin/sessions.db", &p).expect_err("foreign");
    assert!(matches!(err, DevinLockError::Unavailable(_)));

    let mut p2 = valid_mock_proc();
    p2.dirs.insert(
        "/proc/501/fd".to_string(),
        vec!["7".to_string(), "8".to_string()],
    );
    let lock2 = "/data/devin/session_locks/def-456.lock";
    let lock2_stat = ProcStat {
        dev: 1,
        ino: 41,
        uid: 1000,
        is_file: true,
        is_dir: false,
    };
    p2.links
        .insert("/proc/501/fd/8".to_string(), lock2.to_string());
    p2.stats.insert("/proc/501/fd/8".to_string(), lock2_stat);
    p2.lstats.insert(lock2.to_string(), lock2_stat);
    p2.reals.insert(lock2.to_string(), lock2.to_string());
    p2.files.insert(
        "/proc/501/fdinfo/8".to_string(),
        "lock:\t1: FLOCK  ADVISORY  WRITE 501 00:1a:41 0 EOF\n".to_string(),
    );
    let err2 = devin_lock_proof(500, "/data/devin/sessions.db", &p2).expect_err("two locks");
    assert!(matches!(err2, DevinLockError::Unavailable(_)));
}

#[test]
fn devin_session_for_pane_resolves_reported_resumed_and_live() {
    let pane = make_pane("p1", Some("devin"), Some("s1"));
    assert_eq!(
        devin_session_for_pane(
            &pane,
            std::slice::from_ref(&pane),
            &["devin".to_string()],
            None
        )
        .expect("reported"),
        "s1"
    );

    let pane_no_report = make_pane("p1", Some("devin"), None);
    assert_eq!(
        devin_session_for_pane(
            &pane_no_report,
            std::slice::from_ref(&pane_no_report),
            &["devin".to_string(), "--resume=s2".to_string()],
            None
        )
        .expect("resumed"),
        "s2"
    );
    assert_eq!(
        devin_session_for_pane(
            &pane_no_report,
            std::slice::from_ref(&pane_no_report),
            &["devin".to_string(), "-r".to_string(), "s3".to_string()],
            Some("s3")
        )
        .expect("live+resumed"),
        "s3"
    );
}

#[test]
fn devin_session_for_pane_rejects_conflicts_duplicates_and_unverified() {
    let pane = make_pane("p1", Some("devin"), None);
    let err = devin_session_for_pane(
        &pane,
        std::slice::from_ref(&pane),
        &["devin".to_string()],
        None,
    )
    .expect_err("unverified");
    assert_eq!(
        err.diagnostic.as_deref(),
        Some("devin_current_session_unverified")
    );

    // Reported vs live mismatch
    let pane_rep = make_pane("p1", Some("devin"), Some("s1"));
    assert!(
        devin_session_for_pane(
            &pane_rep,
            std::slice::from_ref(&pane_rep),
            &["devin".to_string()],
            Some("s2")
        )
        .is_err()
    );

    // Duplicate session in another devin pane
    let other = make_pane("p2", Some("devin"), Some("s1"));
    assert!(
        devin_session_for_pane(
            &pane_rep,
            &[pane_rep.clone(), other],
            &["devin".to_string()],
            None
        )
        .is_err()
    );

    // Non-devin pane rejected
    let non_devin = make_pane("p1", Some("claude"), Some("s1"));
    assert!(
        devin_session_for_pane(
            &non_devin,
            std::slice::from_ref(&non_devin),
            &["devin".to_string()],
            None
        )
        .is_err()
    );
}
