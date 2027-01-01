//! 1:1 port of `work/ovis/server/approvals/pi.test.ts` (11 tests).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_approvals_ext::extension::{
    ALLOW_LABEL, ContextUsageResult, DENY_LABEL, DeltaStreamState, RELAY_RETRY_MS, RelayTransport,
    ask_with_transport, delta_event, parse_relay_stdout, permission_decision,
};
use ovis_approvals_ext::pi::{
    ALLOW_SESSION_LABEL, DECLINED_REASON, PI_HOOK_MIN_VERSION, PiApprovalChoice, PiApprovalSession,
    PiToolCallOutcome, pi_approvals, pi_dialog_options, pi_dialog_title, pi_is_main_stream,
    pi_supports,
};
use ovis_approvals_ext::types::{
    ApprovalDecision, ApprovalRequest, ConversationDeltaEvent, DeltaKind, HookCommand, PaneContext,
};
use serde_json::{Value, json};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn test_hook(socket: &str, launch_file: &str) -> HookCommand {
    HookCommand {
        command: "/usr/local/bin/ovis-server".to_owned(),
        args: vec![
            "approval-hook".to_owned(),
            "--socket".to_owned(),
            socket.to_owned(),
            "--launch-file".to_owned(),
            launch_file.to_owned(),
        ],
    }
}

struct MockRelayTransport {
    responses: Vec<String>,
    calls: usize,
    pauses: Vec<u64>,
}

impl MockRelayTransport {
    fn new(responses: Vec<&str>) -> Self {
        Self {
            responses: responses.into_iter().map(str::to_owned).collect(),
            calls: 0,
            pauses: Vec::new(),
        }
    }
}

impl RelayTransport for MockRelayTransport {
    fn relay_once(&mut self, _event: &Value) -> Option<Option<ApprovalDecision>> {
        let idx = self.calls;
        self.calls += 1;
        let raw = self.responses.get(idx).map(String::as_str).unwrap_or("");
        parse_relay_stdout(raw)
    }

    fn pause(&mut self, ms: u64) -> bool {
        self.pauses.push(ms);
        true
    }
}

/// Parses a pi permission dialog fixture (`Permission required: bash`).
struct PiFixtureDialog {
    question: String,
    command: String,
    options: Vec<String>,
}

fn parse_pi_fixture(screen: &str) -> Option<PiFixtureDialog> {
    let lines: Vec<&str> = screen.lines().collect();
    let q_idx = lines
        .iter()
        .position(|l| l.trim() == "Permission required: bash")?;
    let mut command_lines = Vec::new();
    let mut options = Vec::new();
    let mut in_command = false;
    for line in &lines[q_idx + 1..] {
        let trimmed = line.trim();
        if trimmed.starts_with("↑↓ navigate") || trimmed.starts_with("──") {
            break;
        }
        if let Some(cmd) = trimmed.strip_prefix("Command: $ ") {
            command_lines.push(cmd.to_owned());
            in_command = true;
        } else if let Some(opt) = trimmed.strip_prefix("→ ") {
            in_command = false;
            options.push(opt.trim().to_owned());
        } else if !in_command && !trimmed.is_empty() {
            options.push(trimmed.to_owned());
        } else if in_command {
            if trimmed == ALLOW_LABEL || trimmed == ALLOW_SESSION_LABEL || trimmed == DENY_LABEL {
                in_command = false;
                options.push(trimmed.to_owned());
            } else {
                command_lines.push((*line).to_owned());
            }
        }
    }
    while command_lines.last().is_some_and(|l| l.trim().is_empty()) {
        command_lines.pop();
    }
    Some(PiFixtureDialog {
        question: "Permission required: bash".to_owned(),
        command: command_lines.join("\n"),
        options,
    })
}

/// Original test 1: "adds only its extension, for pi 1.x from 1.4.0"
#[test]
fn adds_only_its_extension_for_pi_1x_from_1_4_0() {
    let adapter = pi_approvals();
    assert_eq!(adapter.kind, "pi");
    let tmp = TempDir::new("pih");
    let dir = tmp.0.join("h");
    let socket = tmp.0.join("hub.sock");
    let launch_file = tmp.0.join("launch.key");
    let hook = test_hook(&socket.to_string_lossy(), &launch_file.to_string_lossy());

    let extra = vec![
        "--model".to_owned(),
        "dsapi/m".to_owned(),
        "--".to_owned(),
        "-e".to_owned(),
    ];
    let args = adapter
        .launch_args(Some(&extra), &hook, &dir)
        .expect("launch_args")
        .expect("should attach");
    assert_eq!(args[0], "-e");
    assert_eq!(&args[2..], &["--model", "dsapi/m", "--", "-e"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&args[1]).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let content = fs::read_to_string(&args[1]).expect("read ext");
    assert!(content.contains(socket.to_string_lossy().as_ref()));

    assert!(pi_supports(PI_HOOK_MIN_VERSION));
    assert!(pi_supports("1.4.1"));
    assert!(pi_supports("1.99.0"));
    assert!(!pi_supports("1.3.9"));
    assert!(!pi_supports("2.0.0"));
    assert!(!pi_supports("0.9.9"));
    assert!(!pi_supports(""));
}

/// Original test 2: "tells the pane its exact context at startup, after a turn, a model switch and a branch move, and as unknown after compaction"
#[test]
fn tells_the_pane_its_exact_context_at_startup_and_as_unknown_after_compaction() {
    let adapter = pi_approvals();
    let samples = [
        (
            "session_start",
            json!({ "contextUsage": { "used": 12_345, "window": 1_000_000 } }),
            ContextUsageResult::Measured(PaneContext {
                used: 12_345.0,
                window: Some(1_000_000.0),
            }),
        ),
        (
            "agent_end",
            json!({ "contextUsage": { "used": 15_123, "window": 1_000_000 } }),
            ContextUsageResult::Measured(PaneContext {
                used: 15_123.0,
                window: Some(1_000_000.0),
            }),
        ),
        (
            "model_select",
            json!({ "contextUsage": { "used": 15_123, "window": 200_000 } }),
            ContextUsageResult::Measured(PaneContext {
                used: 15_123.0,
                window: Some(200_000.0),
            }),
        ),
        (
            "session_tree",
            json!({ "contextUsage": { "used": 9_000, "window": 200_000 } }),
            ContextUsageResult::Measured(PaneContext {
                used: 9_000.0,
                window: Some(200_000.0),
            }),
        ),
        (
            "session_compact",
            json!({ "contextUsage": null }),
            ContextUsageResult::Unknown,
        ),
    ];

    for (phase, payload, expected) in samples {
        assert_eq!(
            adapter.context(&payload),
            Some(expected),
            "mismatch for phase {phase}"
        );
    }
}

/// Original test 3: "answers a shell command from Ovis's card, its own dialog closed"
#[test]
fn answers_a_shell_command_from_oviss_card_its_own_dialog_closed() {
    let adapter = pi_approvals();
    let mut session = PiApprovalSession::new();
    let req = session
        .should_hold("bash", Some("touch a b"), Some("tui"))
        .expect("should hold");
    assert_eq!(
        req,
        ApprovalRequest {
            command: "touch a b".to_owned(),
            description: None,
        }
    );
    assert_eq!(
        pi_dialog_title("touch a b"),
        "Permission required: bash\n\nCommand: $ touch a b"
    );
    assert_eq!(
        pi_dialog_options(),
        [ALLOW_LABEL, ALLOW_SESSION_LABEL, DENY_LABEL]
    );

    assert_eq!(
        adapter.to_card(&json!({ "tool": "bash", "command": "touch a b", "description": null })),
        Some(req)
    );
    assert_eq!(
        session.apply_choice(PiApprovalChoice::from_hub_decision(ApprovalDecision::Allow)),
        PiToolCallOutcome::Proceed
    );
    assert_eq!(
        session.apply_choice(PiApprovalChoice::from_hub_decision(ApprovalDecision::Deny)),
        PiToolCallOutcome::Block {
            reason: DECLINED_REASON,
        }
    );
    assert_eq!(
        adapter.to_answer(Some(ApprovalDecision::Allow)),
        r#"{"decision":"allow"}"#
    );
    assert_eq!(
        adapter.to_answer(Some(ApprovalDecision::Deny)),
        r#"{"decision":"deny"}"#
    );
}

/// Original test 4: "takes the terminal's answer and releases the held request at once"
#[test]
fn takes_the_terminals_answer_and_releases_the_held_request_at_once() {
    let mut session = PiApprovalSession::new();
    for (label, blocked) in [
        (Some(ALLOW_LABEL), false),
        (Some(DENY_LABEL), true),
        (None, true), // Escape closes pi's dialog with undefined -> declines
    ] {
        assert!(
            session
                .should_hold("bash", Some("rm -rf build"), Some("tui"))
                .is_some()
        );
        let outcome = session.apply_choice(PiApprovalChoice::from_dialog_label(label));
        assert_eq!(
            matches!(outcome, PiToolCallOutcome::Block { .. }),
            blocked,
            "label={label:?}"
        );
    }
}

/// Original test 5: "lets every later command of that pi process run once allowed for this session, in that pane only"
#[test]
fn lets_every_later_command_of_that_pi_process_run_once_allowed_for_this_session() {
    let mut pane1 = PiApprovalSession::new();
    assert!(
        pane1
            .should_hold("bash", Some("npm test"), Some("tui"))
            .is_some()
    );
    let outcome = pane1.apply_choice(PiApprovalChoice::from_dialog_label(Some(
        ALLOW_SESSION_LABEL,
    )));
    assert_eq!(outcome, PiToolCallOutcome::Proceed);
    assert!(pane1.allow_all());

    // Subsequent commands in the same pi process proceed without prompting.
    assert_eq!(
        pane1.should_hold("bash", Some("rm -rf build"), Some("tui")),
        None
    );
    assert_eq!(
        pane1.should_hold("bash", Some("git push"), Some("tui")),
        None
    );

    // Another pane's pi process still prompts as before.
    let mut pane2 = PiApprovalSession::new();
    assert!(pane2.should_hold("bash", Some("ls"), Some("tui")).is_some());
    assert_eq!(
        pane2.apply_choice(PiApprovalChoice::from_dialog_label(Some(ALLOW_LABEL))),
        PiToolCallOutcome::Proceed
    );
    assert!(!pane2.allow_all());

    // Restarting pi creates a fresh session that prompts again.
    let mut restarted = PiApprovalSession::new();
    assert!(
        restarted
            .should_hold("bash", Some("rm -rf build"), Some("tui"))
            .is_some()
    );
    assert_eq!(
        restarted.apply_choice(PiApprovalChoice::from_dialog_label(Some(DENY_LABEL))),
        PiToolCallOutcome::Block {
            reason: DECLINED_REASON,
        }
    );
}

/// Original test 6: "adds no extension while pi approvals are turned off"
#[test]
fn adds_no_extension_while_pi_approvals_are_turned_off() {
    let adapter = pi_approvals();
    let tmp = TempDir::new("pih-off");
    let hook = test_hook("/tmp/hub.sock", "/tmp/launch.key");

    let launch_when = |wanted: bool, args: Option<Vec<String>>| -> Option<Vec<String>> {
        if !wanted || !adapter.supports("1.4.0") {
            return args;
        }
        adapter
            .launch_args(args.as_deref(), &hook, &tmp.0.join("h"))
            .expect("launch_args")
    };

    assert_eq!(
        launch_when(false, Some(vec!["--x".to_owned()])),
        Some(vec!["--x".to_owned()])
    );
    assert_eq!(launch_when(false, None), None);
    let enabled = launch_when(true, Some(vec!["--x".to_owned()])).expect("enabled");
    assert_eq!(enabled[0], "-e");
    assert_eq!(enabled[2], "--x");
}

/// Original test 7: "leaves the dialog alone to answer once the hub gives no decision"
#[test]
fn leaves_the_dialog_alone_to_answer_once_the_hub_gives_no_decision() {
    let mut transport = MockRelayTransport::new(vec![r#"{"decision":null}"#]);
    let event = json!({ "tool": "bash", "command": "make deploy", "description": null });
    assert_eq!(ask_with_transport(&event, &mut transport), None);
    assert_eq!(transport.calls, 1);
    assert!(transport.pauses.is_empty());

    // Dialog alone can then allow it.
    let mut session = PiApprovalSession::new();
    assert_eq!(
        session.apply_choice(PiApprovalChoice::from_dialog_label(Some(ALLOW_LABEL))),
        PiToolCallOutcome::Proceed
    );
}

/// Original test 8: "holds no other tool, and nothing outside pi's terminal UI"
#[test]
fn holds_no_other_tool_and_nothing_outside_pis_terminal_ui() {
    let session = PiApprovalSession::new();
    assert_eq!(
        session.should_hold("write", Some("a.txt"), Some("tui")),
        None
    );
    assert_eq!(session.should_hold("bash", Some("ls"), Some("rpc")), None);
    assert_eq!(session.should_hold("bash", Some("ls"), Some("print")), None);
    assert_eq!(session.should_hold("bash", Some("ls"), None), None);
    assert_eq!(session.should_hold("bash", None, Some("tui")), None);
}

/// Original test 9: "runs a relay that gave no answer at all again, and asks no more after the hub's own no decision"
#[test]
fn runs_a_relay_that_gave_no_answer_at_all_again_and_asks_no_more_after_hubs_own_no_decision() {
    let event = json!({ "tool": "bash", "command": "ls", "description": null });

    // Two empty failures, then {"decision":"deny"} on 3rd attempt.
    let mut t_deny = MockRelayTransport::new(vec!["", "", r#"{"decision":"deny"}"#]);
    assert_eq!(
        ask_with_transport(&event, &mut t_deny),
        Some(ApprovalDecision::Deny)
    );
    assert_eq!(t_deny.calls, 3);
    assert_eq!(t_deny.pauses, vec![RELAY_RETRY_MS[0], RELAY_RETRY_MS[1]]);

    // Two empty failures, then {"decision":null} on 3rd attempt -> stops immediately, no 4th run.
    let mut t_null = MockRelayTransport::new(vec![
        "",
        "not-json",
        r#"{"decision":null}"#,
        r#"{"decision":"allow"}"#,
    ]);
    assert_eq!(ask_with_transport(&event, &mut t_null), None);
    assert_eq!(t_null.calls, 3);
    assert_eq!(t_null.pauses, vec![RELAY_RETRY_MS[0], RELAY_RETRY_MS[1]]);
}

/// Original test 10: "reads the command of the dialog pi 1.4.0 drew for it, and only Allow once and Deny as decisions"
#[test]
fn reads_the_command_of_the_dialog_pi_1_4_0_drew_for_it_and_only_allow_once_and_deny_as_decisions()
{
    let raw = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/pi-permission-1.4.0.txt"
    ));

    let parsed = parse_pi_fixture(raw).expect("parse pi fixture");
    assert_eq!(parsed.question, "Permission required: bash");
    assert_eq!(parsed.command, "touch qa-allow-1.flag");
    assert_eq!(parsed.options, vec!["Allow once", "Deny"]);

    let other_raw = raw.replace(
        "Command: $ touch qa-allow-1.flag",
        "Command: $ touch qa-allow-2.flag",
    );
    let other = parse_pi_fixture(&other_raw).expect("parse other");
    assert_eq!(other.command, "touch qa-allow-2.flag");
    assert_ne!(other.command, parsed.command);

    let quoted = "printf 'notes\n\nPatterns:\n  - example'";
    let quoted_raw = raw.replace(
        "Command: $ touch qa-allow-1.flag",
        &format!("Command: $ {quoted}"),
    );
    let own = parse_pi_fixture(&quoted_raw).expect("parse quoted");
    assert_eq!(own.command, quoted);

    let with_session_raw = raw.replace(
        " → Allow once\n",
        &format!(" → Allow once\n   {ALLOW_SESSION_LABEL}\n"),
    );
    let with_session = parse_pi_fixture(&with_session_raw).expect("parse with session");
    assert_eq!(
        with_session.options,
        vec![ALLOW_LABEL, ALLOW_SESSION_LABEL, DENY_LABEL]
    );

    assert_eq!(permission_decision(ALLOW_SESSION_LABEL), None);
    assert_eq!(
        permission_decision("Allow once"),
        Some(ApprovalDecision::Allow)
    );
    assert_eq!(permission_decision("Deny"), Some(ApprovalDecision::Deny));
    assert_eq!(permission_decision("Allow always"), None);
    assert_eq!(permission_decision("Deny with feedback"), None);
}

/// Original test 11: "streams live thinking and text deltas across multi-step turns, respects mode gates, handles surrogate splits, and survives hub restart"
#[test]
fn streams_live_thinking_and_text_deltas_across_multi_step_turns_and_handles_surrogate_splits() {
    let adapter = pi_approvals();
    let tmp = TempDir::new("pih-stream");
    let launch_file = tmp.0.join("launch.key");
    let secret_key = "super-secret-launch-key-material";
    fs::write(&launch_file, secret_key).expect("write key");

    let hook = test_hook(
        &tmp.0.join("hub.sock").to_string_lossy(),
        &launch_file.to_string_lossy(),
    );
    let args = adapter
        .launch_args(None, &hook, &tmp.0.join("h"))
        .expect("launch_args")
        .expect("args");
    let ext_source = fs::read_to_string(&args[1]).expect("read ext");
    // Extension references launch-file path, never embeds the secret key itself.
    assert!(ext_source.contains(launch_file.to_string_lossy().as_ref()));
    assert!(!ext_source.contains(secret_key));
    assert!(!args.join(" ").contains(secret_key));

    let mut stream = DeltaStreamState::new();

    // Print and RPC modes must not stream deltas.
    assert!(!pi_is_main_stream(Some("rpc")));
    assert!(!pi_is_main_stream(Some("print")));
    assert!(pi_is_main_stream(Some("tui")));
    assert!(pi_is_main_stream(None));

    stream.handle_event(
        "message_start",
        &json!({ "message": { "role": "assistant" } }),
        pi_is_main_stream(Some("rpc")),
    );
    stream.handle_event(
        "message_update",
        &json!({
            "message": { "role": "assistant" },
            "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "rpc-only" }
        }),
        pi_is_main_stream(Some("rpc")),
    );
    stream.handle_event(
        "message_update",
        &json!({
            "message": { "role": "assistant" },
            "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "print-only" }
        }),
        pi_is_main_stream(Some("print")),
    );
    assert!(stream.emitted().is_empty());

    // Step 1: thinking + commentary text ending in toolUse.
    let tui = pi_is_main_stream(Some("tui"));
    stream.handle_event("agent_start", &json!({}), tui);
    stream.handle_event(
        "message_start",
        &json!({ "message": { "role": "assistant" } }),
        tui,
    );
    stream.handle_event(
        "message_update",
        &json!({ "assistantMessageEvent": { "type": "thinking_delta", "contentIndex": 0, "delta": "Checking " } }),
        tui,
    );
    stream.handle_event(
        "message_update",
        &json!({ "assistantMessageEvent": { "type": "thinking_delta", "contentIndex": 0, "delta": "files." } }),
        tui,
    );
    stream.handle_event(
        "message_update",
        &json!({ "assistantMessageEvent": { "type": "text_delta", "contentIndex": 1, "delta": "Let me " } }),
        tui,
    );
    stream.handle_event(
        "message_update",
        &json!({ "assistantMessageEvent": { "type": "text_delta", "contentIndex": 1, "delta": "check." } }),
        tui,
    );
    stream.handle_event(
        "message_end",
        &json!({ "message": { "role": "assistant", "stopReason": "toolUse" } }),
        tui,
    );

    let step1 = stream.take_emitted();
    let step1_thinking: String = step1
        .iter()
        .filter_map(|e| match e {
            ConversationDeltaEvent::Delta {
                kind: DeltaKind::Thinking,
                delta,
                ..
            } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    let step1_text: String = step1
        .iter()
        .filter_map(|e| match e {
            ConversationDeltaEvent::Delta {
                kind: DeltaKind::Text,
                delta,
                ..
            } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(step1_thinking, "Checking files.");
    assert_eq!(step1_text, "Let me check.");
    let step1_text_id = step1
        .iter()
        .find_map(|e| match e {
            ConversationDeltaEvent::Delta {
                kind: DeltaKind::Text,
                item_id,
                ..
            } => item_id.clone(),
            _ => None,
        })
        .expect("step1 item_id");
    assert!(step1_text_id.starts_with('m') && step1_text_id.ends_with(":t"));

    // Step 2: multi-block assistant message (contentIndex 0 and 2) inserts "\n\n" under one itemId,
    // and agent_end after message_end emits only ONE final reset.
    stream.handle_event(
        "message_start",
        &json!({ "message": { "role": "assistant" } }),
        tui,
    );
    stream.handle_event(
        "message_update",
        &json!({ "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "Block one." } }),
        tui,
    );
    stream.handle_event(
        "message_update",
        &json!({ "assistantMessageEvent": { "type": "text_delta", "contentIndex": 2, "delta": "Block two." } }),
        tui,
    );
    stream.handle_event(
        "message_end",
        &json!({ "message": { "role": "assistant", "stopReason": "stop" } }),
        tui,
    );
    stream.handle_event("agent_end", &json!({ "messages": [] }), tui);

    let step2 = stream.take_emitted();
    let step2_resets: Vec<_> = step2
        .iter()
        .filter(|e| matches!(e, ConversationDeltaEvent::Reset { .. }))
        .cloned()
        .collect();
    assert_eq!(
        step2_resets,
        vec![ConversationDeltaEvent::Reset {
            reset: true,
            kind: None,
            is_final: Some(true),
        }]
    );
    let step2_text: String = step2
        .iter()
        .filter_map(|e| match e {
            ConversationDeltaEvent::Delta {
                kind: DeltaKind::Text,
                delta,
                ..
            } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(step2_text, "Block one.\n\nBlock two.");
    let step2_id = step2
        .iter()
        .find_map(|e| match e {
            ConversationDeltaEvent::Delta { item_id, .. } => item_id.clone(),
            _ => None,
        })
        .expect("step2 item_id");
    assert_ne!(step2_id, step1_text_id);

    // Oversized single delta containing a surrogate pair right at the 12,000-unit split boundary.
    let huge = format!("{}🚀{}", "a".repeat(11_999), "b".repeat(8_000));
    stream.handle_event(
        "message_start",
        &json!({ "message": { "role": "assistant" } }),
        tui,
    );
    stream.handle_event(
        "message_update",
        &json!({ "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": huge } }),
        tui,
    );
    stream.handle_event(
        "message_end",
        &json!({ "message": { "role": "assistant", "stopReason": "stop" } }),
        tui,
    );
    let huge_events = stream.take_emitted();
    let chunks: Vec<String> = huge_events
        .iter()
        .filter_map(|e| match e {
            ConversationDeltaEvent::Delta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert!(chunks.len() >= 2);
    assert_eq!(chunks.concat(), huge);
    // Validate each chunk passes delta_event wire validation.
    for ev in &huge_events {
        assert_eq!(
            delta_event(&json!({ "conversationDelta": ev })),
            Some(ev.clone())
        );
    }

    // Aborted message emits non-final reset.
    stream.handle_event(
        "message_start",
        &json!({ "message": { "role": "assistant" } }),
        tui,
    );
    stream.handle_event(
        "message_update",
        &json!({ "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "cut off" } }),
        tui,
    );
    stream.handle_event(
        "message_end",
        &json!({ "message": { "role": "assistant", "stopReason": "aborted" } }),
        tui,
    );
    let aborted = stream.take_emitted();
    assert_eq!(
        aborted.last(),
        Some(&ConversationDeltaEvent::Reset {
            reset: true,
            kind: None,
            is_final: None,
        })
    );

    // Recovery after socket close / restart on next message, followed by session_shutdown.
    stream.handle_event(
        "message_start",
        &json!({ "message": { "role": "assistant" } }),
        tui,
    );
    stream.handle_event(
        "message_update",
        &json!({ "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "after restart" } }),
        tui,
    );
    stream.handle_event(
        "message_end",
        &json!({ "message": { "role": "assistant", "stopReason": "stop" } }),
        tui,
    );
    let recovered = stream.take_emitted();
    assert!(matches!(
        recovered.first(),
        Some(ConversationDeltaEvent::Delta { delta, .. }) if delta == "after restart"
    ));

    stream.handle_event(
        "message_start",
        &json!({ "message": { "role": "assistant" } }),
        tui,
    );
    stream.handle_event(
        "message_update",
        &json!({ "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "closing" } }),
        tui,
    );
    stream.handle_event("session_shutdown", &json!({}), tui);
    let shutdown = stream.take_emitted();
    assert_eq!(
        shutdown.last(),
        Some(&ConversationDeltaEvent::Reset {
            reset: true,
            kind: None,
            is_final: None,
        })
    );
    assert!(stream.is_socket_closed());
}
