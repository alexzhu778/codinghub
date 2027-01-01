//! 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/resume-report.test.ts`.
//!
//! `codexResumeArgv` is strictly injected in tests (never reimplemented in this crate).

use std::cell::RefCell;
use std::collections::HashMap;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ovis_claude_store::cli::claude_resume_argv;
use ovis_herdr_adapter_core::{AdapterCoreInfo, AdapterHelloInfo, HcError};
use ovis_herdr_layout::types::{HcForeground, HcTerminal};
use ovis_herdr_runtime_misc::{
    agent_resume, resume_report, AgentResume, ConversationReaders, FrontedTerminal, ResumeHcClient,
    ResumeProcesses, ResumeReport, ResumeReports, ResumeTerminal,
};
use sha2::{Digest, Sha256};

const SESSION: &str = "5f3c1a2e-8b44-4d0e-9a51-2c8e6f0b1d77";
const THREAD: &str = "019a7c2e-1b2c-7d3e-8f40-5a6b7c8d9e0f";
const TOKEN: &str = "c2f56357bb1e8066364893769045aa00";

fn hex_sha256(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    let d = h.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in d {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn parsed(sequence: &str) -> (HashMap<String, String>, bool) {
    let rest = sequence
        .strip_prefix("\x1b]7577;")
        .and_then(|s| s.strip_suffix("\x1b\\"))
        .expect("valid OSC 7577 envelope");
    let (body, mac) = rest.rsplit_once(":mac=").expect("mac suffix");
    assert_eq!(mac.len(), 64);
    let pairs: HashMap<String, String> = body
        .split(':')
        .map(|pair| {
            let (k, v) = pair.split_once('=').expect("key=val");
            (k.to_owned(), v.to_owned())
        })
        .collect();
    let signed = hex_sha256(&format!("{body}:{TOKEN}")) == mac;
    (pairs, signed)
}

fn decoded_list(list: &str) -> Vec<String> {
    list.split(',')
        .map(|item| String::from_utf8(BASE64.decode(item).unwrap()).unwrap())
        .collect()
}

fn make_terminal(
    address: &str,
    pid: i64,
    fg_pid: i64,
    fg_argv: &[&str],
    keep: bool,
) -> ResumeTerminal {
    let mut t = HcTerminal::live(address, "/w");
    t.argv = Some(vec!["/bin/bash".into()]);
    t.cols = 80;
    t.rows = 24;
    t.pid = Some(pid);
    t.foreground = Some(HcForeground {
        pid: fg_pid,
        name: fg_argv[0].to_owned(),
        argv: Some(fg_argv.iter().map(|s| (*s).to_owned()).collect()),
        cwd: Some("/w/project".to_owned()),
    });
    ResumeTerminal::new(t, keep)
}

#[test]
fn resume_report_encodes_command_and_cwd_in_base64_and_signs_with_token() {
    let seq = resume_report(
        &ResumeReport::command(
            4242,
            1_796_217_040,
            vec![
                "claude".into(),
                "--model".into(),
                "opus".into(),
                "--resume".into(),
                SESSION.into(),
            ],
            "/home/me/수정 project",
        ),
        TOKEN,
    )
    .unwrap();
    let (pairs, signed) = parsed(&seq);
    assert!(signed);
    assert!(!seq.contains(TOKEN));
    assert_eq!(pairs.get("pid").map(String::as_str), Some("4242"));
    assert_eq!(pairs.get("time").map(String::as_str), Some("1796217040"));
    assert_eq!(
        decoded_list(&pairs["argv"]),
        vec!["claude", "--model", "opus", "--resume", SESSION]
    );
    assert_eq!(decoded_list(&pairs["cwd"]), vec!["/home/me/수정 project"]);
}

#[test]
fn resume_report_takes_report_back_with_clear() {
    let seq = resume_report(&ResumeReport::clear(4242, 1_796_217_040), TOKEN).unwrap();
    let (pairs, signed) = parsed(&seq);
    assert!(signed);
    assert_eq!(pairs.get("pid").map(String::as_str), Some("4242"));
    assert_eq!(pairs.get("time").map(String::as_str), Some("1796217040"));
    assert_eq!(pairs.get("clear").map(String::as_str), Some("1"));
}

#[test]
fn resume_report_rejects_invalid_inputs() {
    let report = |argv: Vec<&str>, cwd: &str| {
        resume_report(
            &ResumeReport::command(1, 1, argv.into_iter().map(str::to_owned).collect(), cwd),
            TOKEN,
        )
    };
    assert!(report(vec!["./claude"], "/w").is_none());
    assert!(report(vec!["-x"], "/w").is_none());
    assert!(report(vec!["claude", "line\nbreak"], "/w").is_none());
    assert!(report(vec!["claude"], "relative").is_none());
    assert!(report(vec!["claude", &"x".repeat(2000)], "/w").is_none());
    assert!(resume_report(
        &ResumeReport::command(1, 1, vec!["claude".into()], "/w"),
        "short"
    )
    .is_none());
}

#[test]
fn claude_resume_argv_reused_from_baseline_preserves_safe_options() {
    let argv = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let there = |_: &str| true;
    assert_eq!(
        claude_resume_argv(
            &argv(&[
                "claude",
                "--settings",
                "/state/hooks.json",
                "--model",
                "opus",
                "--permission-mode",
                "plan",
                "--session-id",
                "0b0b0b0b-0000-4000-8000-000000000000",
                "--",
                "first prompt",
            ]),
            SESSION,
            there,
        ),
        Some(argv(&[
            "claude",
            "--settings",
            "/state/hooks.json",
            "--model",
            "opus",
            "--permission-mode",
            "plan",
            "--resume",
            SESSION,
        ]))
    );
    let gone = |p: &str| !p.starts_with("/gone/");
    assert_eq!(
        claude_resume_argv(
            &argv(&[
                "claude",
                "--settings",
                "/gone/hooks.json",
                "--mcp-config",
                "/a.json",
                "/gone/b.json",
                "--settings={\"x\":1}",
                "--model",
                "opus",
            ]),
            SESSION,
            gone,
        ),
        Some(argv(&[
            "claude",
            "--mcp-config",
            "/a.json",
            "--settings={\"x\":1}",
            "--model",
            "opus",
            "--resume",
            SESSION,
        ]))
    );
    assert_eq!(
        claude_resume_argv(&argv(&["Claude"]), SESSION, there),
        Some(argv(&["claude", "--resume", SESSION]))
    );
    for bad in [
        vec!["claude", "attach", "0123abcd"],
        vec!["claude", "-p", "hi"],
        vec!["claude", "--bg"],
        vec!["claude", "--no-session-persistence"],
    ] {
        assert!(claude_resume_argv(&argv(&bad), SESSION, there).is_none());
    }
}

struct StubReaders {
    claude_session: Option<String>,
    codex_thread: Option<String>,
    seen_codex_home: RefCell<Option<Option<String>>>,
}

impl ConversationReaders for StubReaders {
    fn claude(&self, _front: &HcForeground) -> Option<String> {
        self.claude_session.clone()
    }

    fn codex(&self, _terminal: &FrontedTerminal, home: Option<&str>) -> Option<String> {
        *self.seen_codex_home.borrow_mut() = Some(home.map(str::to_owned));
        self.codex_thread.clone()
    }

    // Strictly test-only stub for the injected `codexResumeArgv` hook.
    fn codex_resume_argv(&self, argv: &[String], thread: &str) -> Option<Vec<String>> {
        let mut out = vec!["codex".to_owned(), "resume".to_owned()];
        for arg in argv.iter().skip(1) {
            out.push(arg.clone());
        }
        out.push(thread.to_owned());
        Some(out)
    }

    fn file_exists(&self, _path: &str) -> bool {
        true
    }
}

#[test]
fn agent_resume_opens_claude_and_codex_conversations_and_carries_store_env() {
    let claude_front = FrontedTerminal::from_terminal(
        make_terminal("t1", 10, 11, &["claude", "--model", "opus"], true).terminal,
    )
    .unwrap();
    let codex_front = FrontedTerminal::from_terminal(
        make_terminal("t2", 20, 21, &["codex", "-m", "gpt-6"], true).terminal,
    )
    .unwrap();
    let readers = StubReaders {
        claude_session: Some(SESSION.into()),
        codex_thread: Some(THREAD.into()),
        seen_codex_home: RefCell::new(None),
    };

    assert_eq!(
        agent_resume(&claude_front, None, &readers),
        Some(AgentResume::Resume {
            key: format!("claude:{SESSION}"),
            argv: vec![
                "claude".into(),
                "--model".into(),
                "opus".into(),
                "--resume".into(),
                SESSION.into()
            ],
        })
    );
    assert_eq!(
        agent_resume(&codex_front, None, &readers),
        Some(AgentResume::Resume {
            key: format!("codex:{THREAD}"),
            argv: vec![
                "codex".into(),
                "resume".into(),
                "-m".into(),
                "gpt-6".into(),
                THREAD.into()
            ],
        })
    );

    // macOS native build: semver name + "Claude" title
    let mut native = claude_front.clone();
    native.foreground.name = "2.1.999".into();
    native.foreground.argv = Some(vec!["Claude".into()]);
    assert_eq!(
        agent_resume(&native, None, &readers),
        Some(AgentResume::Resume {
            key: format!("claude:{SESSION}"),
            argv: vec!["claude".into(), "--resume".into(), SESSION.into()],
        })
    );

    // Own store carried via /usr/bin/env
    let claude_env = vec!["CLAUDE_CONFIG_DIR=/profiles/work".to_owned()];
    assert_eq!(
        agent_resume(&claude_front, Some(&claude_env), &readers),
        Some(AgentResume::Resume {
            key: format!("claude:{SESSION}"),
            argv: vec![
                "/usr/bin/env".into(),
                "CLAUDE_CONFIG_DIR=/profiles/work".into(),
                "claude".into(),
                "--model".into(),
                "opus".into(),
                "--resume".into(),
                SESSION.into(),
            ],
        })
    );
    let codex_env = vec!["CODEX_HOME=/profiles/codex".to_owned()];
    assert_eq!(
        agent_resume(&codex_front, Some(&codex_env), &readers),
        Some(AgentResume::Resume {
            key: format!("codex:{THREAD}"),
            argv: vec![
                "/usr/bin/env".into(),
                "CODEX_HOME=/profiles/codex".into(),
                "codex".into(),
                "resume".into(),
                "-m".into(),
                "gpt-6".into(),
                THREAD.into(),
            ],
        })
    );
    assert_eq!(
        *readers.seen_codex_home.borrow(),
        Some(Some("/profiles/codex".to_owned()))
    );

    // Relative store dir -> Unknown
    let rel = vec!["CLAUDE_CONFIG_DIR=relative".to_owned()];
    assert_eq!(
        agent_resume(&claude_front, Some(&rel), &readers),
        Some(AgentResume::Unknown)
    );

    // Unknown session or non-resumable flag -> Unknown; other program -> None
    let no_session = StubReaders {
        claude_session: None,
        codex_thread: None,
        seen_codex_home: RefCell::new(None),
    };
    assert_eq!(
        agent_resume(&claude_front, None, &no_session),
        Some(AgentResume::Unknown)
    );
    let print_run = FrontedTerminal::from_terminal(
        make_terminal("t4", 40, 41, &["claude", "-p", "hi"], true).terminal,
    )
    .unwrap();
    assert_eq!(
        agent_resume(&print_run, None, &readers),
        Some(AgentResume::Unknown)
    );
    let other_prog =
        FrontedTerminal::from_terminal(make_terminal("t3", 30, 31, &["pi"], true).terminal)
            .unwrap();
    assert_eq!(agent_resume(&other_prog, None, &readers), None);
}

#[derive(Debug, PartialEq, Eq)]
struct RecordedWrite {
    tty: String,
    pid: String,
    argv: Option<Vec<String>>,
    clear: Option<String>,
}

struct FakeResumeHc {
    version: String,
    terminals: Vec<ResumeTerminal>,
}

impl ResumeHcClient for FakeResumeHc {
    fn hello(&self) -> Result<AdapterHelloInfo, HcError> {
        Ok(AdapterHelloInfo {
            version: self.version.clone(),
            core: AdapterCoreInfo {
                id: "c".into(),
                name: "pc".into(),
            },
            methods: vec![],
            logout_warning: None,
        })
    }

    fn terminal_list(&self) -> Result<Vec<ResumeTerminal>, HcError> {
        Ok(self.terminals.clone())
    }

    fn terminal_get(&self, terminal: &str) -> Result<HcTerminal, HcError> {
        self.terminals
            .iter()
            .find(|t| t.terminal.address == terminal)
            .map(|t| t.terminal.clone())
            .ok_or_else(|| HcError::reply("not_found", "missing"))
    }
}

struct FakeProcesses {
    ttys: HashMap<i64, String>,
    writes: Vec<RecordedWrite>,
}

impl FakeProcesses {
    fn new() -> Self {
        let mut ttys = HashMap::new();
        ttys.insert(10, "/dev/pts/1".into());
        ttys.insert(11, "/dev/pts/1".into());
        ttys.insert(12, "/dev/pts/1".into());
        ttys.insert(20, "/dev/pts/2".into());
        ttys.insert(21, "/dev/pts/2".into());
        ttys.insert(30, "/dev/pts/3".into());
        ttys.insert(31, "/dev/pts/9".into());
        Self {
            ttys,
            writes: Vec::new(),
        }
    }
}

impl ResumeProcesses for FakeProcesses {
    fn environ(&self, _pid: i64) -> Option<Vec<String>> {
        Some(vec![format!("OSC7577_TOKEN={TOKEN}")])
    }

    fn tty(&self, pid: i64) -> Option<String> {
        self.ttys.get(&pid).cloned()
    }

    fn write(&mut self, tty: &str, text: &str) -> bool {
        let (pairs, signed) = parsed(text);
        assert!(signed);
        self.writes.push(RecordedWrite {
            tty: tty.to_owned(),
            pid: pairs["pid"].clone(),
            argv: pairs.get("argv").map(|s| decoded_list(s)),
            clear: pairs.get("clear").cloned(),
        });
        true
    }
}

fn lookup_from_map<'a>(
    sessions: &'a HashMap<&'a str, &'a str>,
) -> impl FnMut(&FrontedTerminal, Option<&[String]>) -> Result<Option<AgentResume>, String> + 'a {
    move |found, _| {
        let Some(&val) = sessions.get(found.address()) else {
            return Ok(None);
        };
        if val == "?" {
            Ok(Some(AgentResume::Unknown))
        } else {
            Ok(Some(AgentResume::Resume {
                key: val.to_owned(),
                argv: vec!["claude".into(), "--resume".into(), val.into()],
            }))
        }
    }
}

#[test]
fn resume_reports_writes_once_and_re_reports_on_conversation_or_pid_change() {
    let t1 = make_terminal("t1", 10, 11, &["claude"], true);
    let mut hc = FakeResumeHc {
        version: "0.1.23".into(),
        terminals: vec![t1],
    };
    let mut procs = FakeProcesses::new();
    let mut reports = ResumeReports::new();

    let s1 = HashMap::from([("t1", "a")]);
    reports.sweep(&hc, &mut procs, lookup_from_map(&s1), || 1_796_217_040_000);
    reports.sweep(&hc, &mut procs, lookup_from_map(&s1), || 1_796_217_040_000);
    assert_eq!(procs.writes.len(), 1);
    assert_eq!(
        procs.writes[0],
        RecordedWrite {
            tty: "/dev/pts/1".into(),
            pid: "11".into(),
            argv: Some(vec!["claude".into(), "--resume".into(), "a".into()]),
            clear: None,
        }
    );

    let s2 = HashMap::from([("t1", "b")]);
    reports.sweep(&hc, &mut procs, lookup_from_map(&s2), || 1_796_217_040_000);
    hc.terminals = vec![make_terminal("t1", 10, 12, &["claude"], true)];
    reports.sweep(&hc, &mut procs, lookup_from_map(&s2), || 1_796_217_040_000);
    assert_eq!(procs.writes.len(), 3);
    assert_eq!(procs.writes[1].pid, "11");
    assert_eq!(procs.writes[2].pid, "12");
}

#[test]
fn resume_reports_skips_old_core_unkept_mismatched_tty_and_remote_terminals() {
    let t1 = make_terminal("t1", 10, 11, &["claude"], true);
    let cases = [
        ("0.1.22", vec![t1.clone()]),
        (
            "0.1.23",
            vec![make_terminal("t1", 10, 11, &["claude"], false)],
        ),
        (
            "0.1.23",
            vec![make_terminal("t3", 30, 31, &["claude"], true)],
        ),
        (
            "0.1.23",
            vec![make_terminal("lab/t1", 10, 11, &["claude"], true)],
        ),
    ];
    let sessions = HashMap::from([("t1", "a"), ("t3", "a"), ("lab/t1", "a")]);
    for (version, terminals) in cases {
        let hc = FakeResumeHc {
            version: version.into(),
            terminals,
        };
        let mut procs = FakeProcesses::new();
        let mut reports = ResumeReports::new();
        reports.sweep(&hc, &mut procs, lookup_from_map(&sessions), || {
            1_796_217_040_000
        });
        assert!(procs.writes.is_empty(), "version={version}");
    }
}

#[test]
fn resume_reports_clears_duplicate_conversation_across_two_terminals_once() {
    let t1 = make_terminal("t1", 10, 11, &["claude"], true);
    let t2 = make_terminal("t2", 20, 21, &["claude"], true);
    let mut hc = FakeResumeHc {
        version: "0.1.23".into(),
        terminals: vec![t1.clone()],
    };
    let mut procs = FakeProcesses::new();
    let mut reports = ResumeReports::new();
    let sessions = HashMap::from([("t1", "a"), ("t2", "a")]);

    reports.sweep(&hc, &mut procs, lookup_from_map(&sessions), || {
        1_796_217_040_000
    });
    hc.terminals = vec![t1, t2];
    reports.sweep(&hc, &mut procs, lookup_from_map(&sessions), || {
        1_796_217_040_000
    });
    reports.sweep(&hc, &mut procs, lookup_from_map(&sessions), || {
        1_796_217_040_000
    });

    assert_eq!(procs.writes.len(), 3);
    assert_eq!(
        procs.writes[0].argv.as_deref(),
        Some(&["claude".into(), "--resume".into(), "a".into()][..])
    );
    assert_eq!(procs.writes[1].clear.as_deref(), Some("1"));
    assert_eq!(procs.writes[1].tty, "/dev/pts/1");
    assert_eq!(procs.writes[2].clear.as_deref(), Some("1"));
    assert_eq!(procs.writes[2].tty, "/dev/pts/2");
}

#[test]
fn resume_reports_clears_unknown_conversation_including_on_fresh_instance() {
    let t1 = make_terminal("t1", 10, 11, &["claude"], true);
    let hc = FakeResumeHc {
        version: "0.1.23".into(),
        terminals: vec![t1],
    };
    let mut procs = FakeProcesses::new();
    let mut reports = ResumeReports::new();

    let s1 = HashMap::from([("t1", "a")]);
    reports.sweep(&hc, &mut procs, lookup_from_map(&s1), || 1_796_217_040_000);
    let s2 = HashMap::from([("t1", "?")]);
    reports.sweep(&hc, &mut procs, lookup_from_map(&s2), || 1_796_217_040_000);
    reports.sweep(&hc, &mut procs, lookup_from_map(&s2), || 1_796_217_040_000);
    assert_eq!(procs.writes.len(), 2);
    assert_eq!(procs.writes[1].clear.as_deref(), Some("1"));

    // Fresh instance still clears once for an earlier run's report
    let mut procs2 = FakeProcesses::new();
    let mut restarted = ResumeReports::new();
    restarted.sweep(&hc, &mut procs2, lookup_from_map(&s2), || 1_796_217_040_000);
    assert_eq!(procs2.writes.len(), 1);
    assert_eq!(procs2.writes[0].clear.as_deref(), Some("1"));
}

#[test]
fn resume_reports_orders_conversation_handoff_and_releases_when_process_exits() {
    let t1 = make_terminal("t1", 10, 11, &["claude"], true);
    let t2 = make_terminal("t2", 20, 21, &["claude"], true);
    let mut hc = FakeResumeHc {
        version: "0.1.23".into(),
        terminals: vec![t2.clone(), t1.clone()],
    };
    let mut procs = FakeProcesses::new();
    let mut reports = ResumeReports::new();

    let s1 = HashMap::from([("t1", "a"), ("t2", "b")]);
    reports.sweep(&hc, &mut procs, lookup_from_map(&s1), || 1_796_217_040_000);
    assert_eq!(procs.writes.len(), 2);

    // t2 now shows a, t1 moved to c: t1 must update first, then t2 takes a
    let s2 = HashMap::from([("t1", "c"), ("t2", "a")]);
    reports.sweep(&hc, &mut procs, lookup_from_map(&s2), || 1_796_217_040_000);
    assert_eq!(procs.writes.len(), 4);
    assert_eq!(procs.writes[2].tty, "/dev/pts/1");
    assert_eq!(
        procs.writes[2].argv.as_deref(),
        Some(&["claude".into(), "--resume".into(), "c".into()][..])
    );
    assert_eq!(procs.writes[3].tty, "/dev/pts/2");
    assert_eq!(
        procs.writes[3].argv.as_deref(),
        Some(&["claude".into(), "--resume".into(), "a".into()][..])
    );

    // t1 exited -> t2 may now take c
    hc.terminals = vec![t2];
    let s3 = HashMap::from([("t2", "c")]);
    reports.sweep(&hc, &mut procs, lookup_from_map(&s3), || 1_796_217_040_000);
    assert_eq!(procs.writes.len(), 5);
    assert_eq!(procs.writes[4].tty, "/dev/pts/2");
    assert_eq!(
        procs.writes[4].argv.as_deref(),
        Some(&["claude".into(), "--resume".into(), "c".into()][..])
    );
}

#[test]
fn resume_reports_writes_nothing_once_stopped() {
    let t1 = make_terminal("t1", 10, 11, &["claude"], true);
    let hc = FakeResumeHc {
        version: "0.1.23".into(),
        terminals: vec![t1],
    };
    let mut procs = FakeProcesses::new();
    let mut reports = ResumeReports::new();
    reports.stop();
    let s1 = HashMap::from([("t1", "a")]);
    reports.sweep(&hc, &mut procs, lookup_from_map(&s1), || 1_796_217_040_000);
    assert!(procs.writes.is_empty());
}
