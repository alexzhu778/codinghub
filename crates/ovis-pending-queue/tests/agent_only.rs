mod common;

use common::{
    MockHost, WriteEvent, default_lease, default_owner, make_identity, make_pane, make_proc,
    make_proc_info, run_dispatch,
};
use ovis_core_composer_input::{NO_AGENT_MESSAGE, PASTED_NOT_SENT_MESSAGE};
use ovis_pane_state::AgentStatus as PaneAgentStatus;
use ovis_pending_queue::{
    PendingContextOptions, agent_runs, pending_context, process_name, runs_agent_program,
    runs_other_program, without_escapes,
};

#[test]
fn bare_shell_pane_is_rejected_for_pending_context() {
    let mut host =
        MockHost::default().with_pane(make_pane("pane-1", None, PaneAgentStatus::Idle, None));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(100),
            vec![make_proc(100, "bash", &["-bash"])],
        )),
    );
    host.set_screen("pane-1", "user@host:~$ ");

    let err = pending_context(
        &mut host,
        default_owner(),
        "pane-1",
        &default_lease(),
        None,
        PendingContextOptions {
            agent_only: true,
            ..PendingContextOptions::default()
        },
    )
    .expect_err("bare shell must be rejected");

    assert_eq!(err.code(), Some("agent_not_ready"));
    assert_eq!(err.to_string(), NO_AGENT_MESSAGE);
}

#[test]
fn shell_alone_with_stale_agent_label_is_rejected() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("codex"),
        PaneAgentStatus::Idle,
        Some("codex-sess-1"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(200),
            vec![make_proc(200, "zsh", &["-zsh"])],
        )),
    );
    host.set_screen("pane-1", "user@host % ");

    let err = pending_context(
        &mut host,
        default_owner(),
        "pane-1",
        &default_lease(),
        None,
        PendingContextOptions {
            agent_only: true,
            ..PendingContextOptions::default()
        },
    )
    .expect_err("stale agent label over bare shell must be rejected");

    assert_eq!(err.code(), Some("agent_not_ready"));
}

#[test]
fn non_agent_foreground_program_is_rejected() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("claude"),
        PaneAgentStatus::Idle,
        Some("claude-sess-1"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(200),
            vec![make_proc(201, "vim", &["vim", "notes.txt"])],
        )),
    );
    host.set_birth(201, Some(1000));
    host.set_screen("pane-1", "~");

    let err = pending_context(
        &mut host,
        default_owner(),
        "pane-1",
        &default_lease(),
        None,
        PendingContextOptions {
            agent_only: true,
            ..PendingContextOptions::default()
        },
    )
    .expect_err("vim in front must be rejected");

    assert_eq!(err.code(), Some("agent_not_ready"));
}

#[test]
fn retained_agents_are_recognized_by_runs_agent_program() {
    let cases = [
        ("claude", "claude", vec!["claude"]),
        ("codex", "codex", vec!["codex", "--full-auto"]),
        ("pi", "node", vec!["node", "/usr/local/bin/pi"]),
        ("omp", "omp", vec!["omp"]),
        ("opencode", "opencode", vec!["opencode"]),
        ("grok", "grok", vec!["grok"]),
        ("kimi", "kimi", vec!["kimi"]),
        ("copilot", "copilot", vec!["copilot"]),
        ("devin", "devin", vec!["devin"]),
        ("muse", "muse", vec!["muse"]),
        ("zcode", "zcode", vec!["zcode"]),
        ("agy", "agy", vec!["agy"]),
        ("gemini", "gemini", vec!["gemini"]),
    ];

    for (agent, name, argv) in cases {
        let proc_entry = make_proc(500, name, &argv);
        assert!(
            runs_agent_program(&proc_entry, Some(agent)),
            "expected agent {agent} to be recognized for {name} {argv:?}"
        );
        assert!(
            !runs_other_program(&proc_entry, Some(agent)),
            "expected agent {agent} not to be flagged as other program"
        );
    }
}

#[test]
fn pruned_engines_are_not_recognized_as_agents() {
    let pruned = [
        ("omo", "omo", vec!["omo"]),
        ("gjc", "gjc", vec!["gjc"]),
        ("hermes", "hermes", vec!["hermes"]),
        ("kiro", "kiro", vec!["kiro"]),
        ("letta", "letta", vec!["letta"]),
        ("dsh-tui", "dsh-tui", vec!["dsh-tui"]),
        ("droid", "droid", vec!["droid"]),
        ("qwen", "qwen", vec!["qwen"]),
        ("prime-agent", "prime-agent", vec!["prime-agent"]),
    ];

    for (agent, name, argv) in pruned {
        let proc_entry = make_proc(600, name, &argv);
        assert!(
            !runs_agent_program(&proc_entry, Some(agent)),
            "pruned engine {agent} must not be recognized"
        );
    }
}

#[test]
fn copilot_devin_and_muse_pass_pending_context_when_in_front() {
    for (agent, pid) in [("copilot", 701u64), ("devin", 702u64), ("muse", 703u64)] {
        let mut host = MockHost::default().with_pane(make_pane(
            "pane-1",
            Some(agent),
            PaneAgentStatus::Idle,
            None,
        ));
        host.set_processes(
            "pane-1",
            Some(make_proc_info(
                Some(700),
                vec![make_proc(pid, agent, &[agent])],
            )),
        );
        host.set_birth(pid as i64, Some(5000));
        host.set_screen("pane-1", "> ");

        let ctx = pending_context(
            &mut host,
            default_owner(),
            "pane-1",
            &default_lease(),
            None,
            PendingContextOptions {
                agent_only: true,
                ..PendingContextOptions::default()
            },
        )
        .unwrap_or_else(|e| panic!("{agent} should pass pending_context, got {e:?}"));

        assert!(ctx.agent_in_front, "{agent} must have agent_in_front");
        assert_eq!(ctx.identity.process_pid, Some(pid as i64));
    }
}

#[test]
fn windows_shell_alone_is_not_treated_as_agent_even_when_agent_label_present() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-win",
        Some("codex"),
        PaneAgentStatus::Idle,
        None,
    ));
    host.platform = "win32".to_owned();
    host.set_processes(
        "pane-win",
        Some(make_proc_info(
            Some(1000),
            vec![make_proc(1000, "pwsh.exe", &["pwsh.exe"])],
        )),
    );
    host.set_birth(1000, Some(9000));
    host.set_screen("pane-win", "PS C:\\proj> ");

    let err = pending_context(
        &mut host,
        default_owner(),
        "pane-win",
        &default_lease(),
        None,
        PendingContextOptions {
            agent_only: true,
            ..PendingContextOptions::default()
        },
    )
    .expect_err("Windows shell alone must be rejected");

    assert_eq!(err.code(), Some("agent_not_ready"));
}

#[test]
fn windows_real_agent_child_passes_pending_context() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-win",
        Some("codex"),
        PaneAgentStatus::Idle,
        None,
    ));
    host.platform = "win32".to_owned();
    host.set_processes(
        "pane-win",
        Some(make_proc_info(
            Some(1000),
            vec![make_proc(1001, "codex.exe", &["codex.exe"])],
        )),
    );
    host.set_birth(1001, Some(9001));
    host.set_screen("pane-win", "› ");

    let ctx = pending_context(
        &mut host,
        default_owner(),
        "pane-win",
        &default_lease(),
        None,
        PendingContextOptions {
            agent_only: true,
            ..PendingContextOptions::default()
        },
    )
    .expect("Windows codex child should pass");

    assert!(ctx.agent_in_front);
    assert_eq!(ctx.identity.process_pid, Some(1001));
}

#[test]
fn exec_replacement_before_paste_aborts_without_writing() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("codex"),
        PaneAgentStatus::Idle,
        Some("sess-1"),
    ));
    host.set_birth(301, Some(1000));
    host.set_birth(302, Some(2000));
    // First calls see codex (pid 301); when dispatch re-checks before paste, vim (pid 302) took over.
    host.push_processes(
        "pane-1",
        vec![
            Some(make_proc_info(
                Some(300),
                vec![make_proc(301, "codex", &["codex"])],
            )),
            Some(make_proc_info(
                Some(300),
                vec![make_proc(301, "codex", &["codex"])],
            )),
            Some(make_proc_info(
                Some(300),
                vec![make_proc(302, "vim", &["vim"])],
            )),
            Some(make_proc_info(
                Some(300),
                vec![make_proc(302, "vim", &["vim"])],
            )),
        ],
    );
    host.set_screen("pane-1", "› ");

    let id = make_identity(Some("codex"), Some("sess-1"), Some(301), Some(1000));
    let reply = run_dispatch(&mut host, "pane-1", "hello world", id, true, true);

    assert!(!reply.ok);
    assert!(
        matches!(
            reply.code.as_deref(),
            Some("pending_target_changed" | "agent_not_ready")
        ),
        "unexpected code: {:?}",
        reply.code
    );
    assert!(host.writes.is_empty(), "must not write any text or keys");
}

#[test]
fn exec_replacement_after_paste_before_enter_returns_pasted_not_sent() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("claude"),
        PaneAgentStatus::Idle,
        Some("claude-1"),
    ));
    host.set_birth(401, Some(1000));
    host.set_birth(402, Some(2000));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(400),
            vec![make_proc(401, "claude", &["claude"])],
        )),
    );
    host.set_screen("pane-1", "❯ ");
    // As soon as text is pasted, replace foreground process with bash before Enter is sent.
    host.write_hook = Some(Box::new(|h, ev| {
        if matches!(ev, WriteEvent::Text { .. }) {
            h.set_processes(
                "pane-1",
                Some(make_proc_info(
                    Some(400),
                    vec![make_proc(402, "bash", &["bash"])],
                )),
            );
        }
    }));

    let id = make_identity(Some("claude"), Some("claude-1"), Some(401), Some(1000));
    let reply = run_dispatch(&mut host, "pane-1", "run tests", id, true, true);

    assert!(!reply.ok);
    assert_eq!(reply.code.as_deref(), Some("pasted_not_sent"));
    assert_eq!(reply.message.as_deref(), Some(PASTED_NOT_SENT_MESSAGE));
    // Text was pasted, but Enter was never sent.
    assert_eq!(host.writes.len(), 1);
    assert!(matches!(host.writes[0], WriteEvent::Text { .. }));
}

#[test]
fn process_name_agent_runs_and_escape_stripping_helpers_match_ts() {
    let info = make_proc_info(
        Some(10),
        vec![make_proc(11, "/usr/local/bin/codex", &["codex"])],
    );
    assert_eq!(
        process_name(Some(&info), Some(11)).as_deref(),
        Some("/usr/local/bin/codex")
    );
    assert_eq!(process_name(Some(&info), Some(999)), None);

    let win_info = make_proc_info(
        Some(10),
        vec![make_proc(
            12,
            "C:\\Program Files\\Codex\\codex.exe",
            &["codex.exe"],
        )],
    );
    assert_eq!(
        process_name(Some(&win_info), Some(12)).as_deref(),
        Some("C:\\Program Files\\Codex\\codex.exe")
    );

    assert_eq!(without_escapes("\x1b[32mhello\x1b[0m world"), "hello world");
    assert_eq!(without_escapes("\x1b[?25hprompt> "), "prompt> ");

    let id = make_identity(Some("codex"), None, Some(11), Some(1000));
    assert!(agent_runs(&id, true));
    assert!(!agent_runs(&id, false));
}
