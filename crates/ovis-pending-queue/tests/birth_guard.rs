mod common;

use common::{
    MockHost, default_lease, default_owner, make_identity, make_pane, make_proc, make_proc_info,
};
use ovis_pane_state::AgentStatus as PaneAgentStatus;
use ovis_pending_queue::{
    HerdrBlockState, PendingContextOptions, PendingQueueError, PiTranscriptLookup,
    codex_screen_refusal, current_identity, launch_gone, learn_identity, no_masked_prompt,
    pending_context, pi_session, pin_pi_session, same_start, still_in_front, target_changed,
};
use pending_input::PiSession;

#[test]
fn pid_reuse_with_different_birth_is_rejected_by_pending_context() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("codex"),
        PaneAgentStatus::Idle,
        Some("sess-1"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(100),
            vec![make_proc(200, "codex", &["codex"])],
        )),
    );
    host.set_birth(200, Some(9_000));
    host.set_screen("pane-1", "› ");

    let mut pinned = make_identity(Some("codex"), Some("sess-1"), Some(200), Some(1_000));

    let err = pending_context(
        &mut host,
        default_owner(),
        "pane-1",
        &default_lease(),
        Some(&mut pinned),
        PendingContextOptions::default(),
    )
    .expect_err("PID reuse must fail with pending_target_changed");

    assert_eq!(err.code(), Some("pending_target_changed"));
}

#[test]
fn same_start_checks_process_birth_equality() {
    let mut host = MockHost::default();
    host.set_birth(300, Some(5_000));

    let matching = make_identity(Some("codex"), None, Some(300), Some(5_000));
    assert!(same_start(&mut host, Some(&matching)).is_ok());

    let drifted = make_identity(Some("codex"), None, Some(300), Some(6_500));
    let err = same_start(&mut host, Some(&drifted)).expect_err("drifted birth must fail");
    assert_eq!(err.code(), Some("pending_target_changed"));

    // When expected birth is unknown, same_start passes.
    let unknown_birth = make_identity(Some("codex"), None, Some(300), None);
    assert!(same_start(&mut host, Some(&unknown_birth)).is_ok());

    // When OS reports None for a live check against a known birth, fail closed.
    host.set_birth(301, None);
    let vanished = make_identity(Some("codex"), None, Some(301), Some(5_000));
    assert!(same_start(&mut host, Some(&vanished)).is_err());
}

#[test]
fn still_in_front_detects_process_swap_and_birth_change() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("claude"),
        PaneAgentStatus::Idle,
        Some("c-1"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(10),
            vec![make_proc(11, "claude", &["claude"])],
        )),
    );
    host.set_birth(11, Some(2_000));

    let id = make_identity(Some("claude"), Some("c-1"), Some(11), Some(2_000));
    assert!(still_in_front(&mut host, "pane-1", Some(11), Some(&id), true).is_ok());

    // Birth changes on same PID -> fails.
    host.set_birth(11, Some(9_999));
    assert!(still_in_front(&mut host, "pane-1", Some(11), Some(&id), true).is_err());

    // Process swapped to vim -> fails.
    host.set_birth(11, Some(2_000));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(10),
            vec![make_proc(12, "vim", &["vim"])],
        )),
    );
    assert!(still_in_front(&mut host, "pane-1", Some(11), Some(&id), true).is_err());
}

#[test]
fn no_masked_prompt_rejects_password_and_sudo_prompts() {
    let mut host = MockHost::default();
    host.set_screen("pane-1", "› ");
    assert!(no_masked_prompt(&mut host, "pane-1", Some(120), None).is_ok());

    host.set_screen("pane-1", "[sudo] password for alice: ");
    let err = no_masked_prompt(&mut host, "pane-1", Some(120), None)
        .expect_err("sudo password prompt must be blocked");
    assert_eq!(err.code(), Some("agent_blocked"));

    host.set_screen(
        "pane-1",
        "Enter passphrase for key '/home/alice/.ssh/id_ed25519': ",
    );
    let err = no_masked_prompt(&mut host, "pane-1", Some(120), None)
        .expect_err("ssh passphrase prompt must be blocked");
    assert_eq!(err.code(), Some("agent_blocked"));
}

#[test]
fn learn_identity_fills_missing_fields_without_clobbering_established_ones() {
    let mut pinned = make_identity(Some("codex"), None, Some(400), None);
    let observed = make_identity(Some("codex"), Some("thread-42"), Some(400), Some(7_777));
    let procs = make_proc_info(Some(399), vec![make_proc(400, "codex", &["codex"])]);

    let name = learn_identity(
        &mut pinned,
        &observed,
        Some(399),
        Some(&procs),
        Some("linux"),
    );
    assert_eq!(name.as_deref(), Some("codex"));
    assert_eq!(pinned.session.as_deref(), Some("id:test:thread-42"));
    assert_eq!(pinned.process_birth, Some(7_777));

    // Calling with a different session does not overwrite the pinned session.
    let different = make_identity(Some("codex"), Some("thread-99"), Some(400), Some(7_777));
    let res = learn_identity(
        &mut pinned,
        &different,
        Some(399),
        Some(&procs),
        Some("linux"),
    );
    assert!(res.is_none());
    assert_eq!(pinned.session.as_deref(), Some("id:test:thread-42"));
}

#[test]
fn target_changed_detects_agent_session_and_birth_drift() {
    let base = make_identity(Some("claude"), Some("s-1"), Some(500), Some(1_000));
    assert!(!target_changed(&base, &base, Some("linux")));

    let diff_session = make_identity(Some("claude"), Some("s-2"), Some(500), Some(1_000));
    assert!(target_changed(&base, &diff_session, Some("linux")));

    let diff_birth = make_identity(Some("claude"), Some("s-1"), Some(500), Some(2_000));
    assert!(target_changed(&base, &diff_birth, Some("linux")));

    let diff_agent = make_identity(Some("codex"), Some("s-1"), Some(500), Some(1_000));
    assert!(target_changed(&base, &diff_agent, Some("linux")));
}

#[test]
fn launch_gone_guards_first_message_launch_identity() {
    let item = make_identity(Some("codex"), None, Some(801), Some(10_050));
    let same = make_identity(Some("codex"), None, Some(801), Some(10_050));
    let procs = make_proc_info(Some(800), vec![make_proc(801, "codex", &["codex"])]);

    assert!(!launch_gone(
        &item,
        &same,
        Some(800),
        Some(&procs),
        Some("codex"),
        Some("linux"),
    ));

    // Shell returned to foreground -> launch is gone.
    let shell_back_id = make_identity(Some("codex"), None, Some(800), Some(10_000));
    let shell_procs = make_proc_info(Some(800), vec![make_proc(800, "bash", &["-bash"])]);
    assert!(launch_gone(
        &item,
        &shell_back_id,
        Some(800),
        Some(&shell_procs),
        Some("codex"),
        Some("linux"),
    ));

    // Agent disappeared (observed.agent = None) and PID reused with different birth -> launch gone.
    let reused = make_identity(None, None, Some(801), Some(99_999));
    assert!(launch_gone(
        &item,
        &reused,
        Some(800),
        Some(&procs),
        Some("codex"),
        Some("linux"),
    ));
}

#[test]
fn codex_own_screens_refuse_delivery_and_return_agent_blocked() {
    let update_menu = "Rename thread\n\n  my-thread\n\nEnter confirms, Esc cancels.";

    let refusal = codex_screen_refusal(update_menu, None, false, HerdrBlockState::Rest);
    assert!(
        refusal.is_some(),
        "Codex update menu must be refused by codex_screen_refusal"
    );

    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("codex"),
        PaneAgentStatus::Idle,
        Some("sess-codex"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(900),
            vec![make_proc(901, "codex", &["codex"])],
        )),
    );
    host.set_birth(901, Some(4_000));
    host.set_screen("pane-1", update_menu);

    let err = pending_context(
        &mut host,
        default_owner(),
        "pane-1",
        &default_lease(),
        None,
        PendingContextOptions::default(),
    )
    .expect_err("Codex update menu must block pending_context");

    assert!(
        matches!(err, PendingQueueError::CodexOwnScreen(_)),
        "expected CodexOwnScreen, got {err:?}"
    );
    assert_eq!(err.code(), Some("agent_blocked"));
}

#[test]
fn devin_composer_passes_while_running_in_front() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-devin",
        Some("devin"),
        PaneAgentStatus::Idle,
        None,
    ));
    host.set_processes(
        "pane-devin",
        Some(make_proc_info(
            Some(1100),
            vec![make_proc(1101, "devin", &["devin"])],
        )),
    );
    host.set_birth(1101, Some(3_000));
    host.set_screen("pane-devin", "› ");

    let ctx = pending_context(
        &mut host,
        default_owner(),
        "pane-devin",
        &default_lease(),
        None,
        PendingContextOptions::default(),
    )
    .expect("devin composer should pass");
    assert!(ctx.agent_in_front);
    assert!(!ctx.card_blocked);
}

#[test]
fn claude_transient_none_session_is_reread_once_without_false_target_change() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-c",
        Some("claude"),
        PaneAgentStatus::Idle,
        None,
    ));
    host.set_processes(
        "pane-c",
        Some(make_proc_info(
            Some(1200),
            vec![make_proc(1201, "claude", &["claude"])],
        )),
    );
    host.set_birth(1201, Some(8_000));
    host.set_screen("pane-c", "❯ ");
    // First read returns None (mid-rewrite), second read returns the established session.
    host.claude_sessions.push_back(None);
    host.claude_sessions
        .push_back(Some("claude-sess-7".to_owned()));

    let mut pinned = make_identity(Some("claude"), None, Some(1201), Some(8_000));
    pinned.claude_session = Some("claude-sess-7".to_owned());

    let ctx = pending_context(
        &mut host,
        default_owner(),
        "pane-c",
        &default_lease(),
        Some(&mut pinned),
        PendingContextOptions::default(),
    )
    .expect("transient None claude_session must be re-read once");

    assert_eq!(
        ctx.identity.claude_session.as_deref(),
        Some("claude-sess-7")
    );
}

#[test]
fn pi_session_and_pin_pi_session_bind_existing_transcripts() {
    let mut host = MockHost::default();
    host.pi_transcript.insert(
        "pane-pi".to_owned(),
        PiTranscriptLookup::Existing {
            path: "/tmp/pi-session-1.jsonl".to_owned(),
            file_identity: Some("dev:1:ino:42".to_owned()),
        },
    );

    let found = pi_session(&mut host, "pane-pi").expect("should discover pi session");
    assert_eq!(
        found,
        PiSession {
            path: "/tmp/pi-session-1.jsonl".to_owned(),
            file_identity: Some("dev:1:ino:42".to_owned()),
        }
    );

    let mut id = make_identity(Some("pi"), None, Some(1301), Some(6_000));
    let fault = pin_pi_session(&mut host, "pane-pi", &mut id);
    assert!(fault.is_none());
    assert_eq!(id.pi_session, Some(found));

    // If Pi switches to a different transcript path, pin_pi_session returns a target_changed fault.
    host.pi_transcript.insert(
        "pane-pi".to_owned(),
        PiTranscriptLookup::Existing {
            path: "/tmp/pi-session-2.jsonl".to_owned(),
            file_identity: Some("dev:1:ino:99".to_owned()),
        },
    );
    // Already pinned -> pin_pi_session keeps the original binding.
    assert!(pin_pi_session(&mut host, "pane-pi", &mut id).is_none());
    // no_masked_prompt detects that Pi switched to a different transcript file.
    host.set_screen("pane-pi", "› ");
    let err = no_masked_prompt(&mut host, "pane-pi", Some(120), Some(&id))
        .expect_err("switched Pi transcript must fail no_masked_prompt");
    assert_eq!(err.code(), Some("pending_target_changed"));
}

#[test]
fn current_identity_resolves_agent_process_and_birth() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("codex"),
        PaneAgentStatus::Working,
        Some("t-1"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(50),
            vec![make_proc(51, "codex", &["codex"])],
        )),
    );
    host.set_birth(51, Some(12_345));

    let res = current_identity(&mut host, "pane-1", None, None).expect("current_identity");
    assert!(res.recognized);
    assert_eq!(res.shell_pid, Some(50));
    assert_eq!(res.identity.process_pid, Some(51));
    assert_eq!(res.identity.process_birth, Some(12_345));
    assert_eq!(res.identity.agent.as_deref(), Some("codex"));
    assert_eq!(res.identity.session.as_deref(), Some("id:test:t-1"));
}
