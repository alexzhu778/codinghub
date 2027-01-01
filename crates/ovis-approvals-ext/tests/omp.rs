//! 1:1 port of `work/ovis/server/approvals/omp.test.ts` (9 tests).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_approvals_ext::extension::{
    ContextUsageResult, DeltaStreamState, MemoryExtensionFileStore, context_usage, delta_event,
    to_answer, to_card,
};
use ovis_approvals_ext::omp::{
    APPROVE_LABEL, CALLS_MAX, DENY_LABEL, OMP_HOOK_MIN_VERSION, OmpCallTracker, omp_approvals,
    omp_decision, omp_is_main_stream, omp_reports_context, omp_supports, refuses_extensions,
};
use ovis_approvals_ext::types::{
    ApprovalDecision, ApprovalRequest, ConversationDeltaEvent, DeltaKind, HookCommand, PaneContext,
};
use serde_json::json;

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

fn bash_prompt(command: &str, reason: Option<&str>) -> String {
    match reason {
        Some(r) => format!("Allow tool: bash\nReason: {r}\nCommand: {command}"),
        None => format!("Allow tool: bash\nCommand: {command}"),
    }
}

/// Parses an omp boxed approval dialog fixture (`╭─ Allow tool: bash ─...╮`) for test assertions.
struct OmpFixtureDialog {
    title: String,
    command: Option<String>,
    held_only: bool,
    options: Vec<String>,
}

fn parse_omp_fixture(screen: &str) -> Option<OmpFixtureDialog> {
    let lines: Vec<&str> = screen.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.contains("╭─ Allow tool: bash"))?;
    let mut command = None;
    let mut held_only = false;
    let mut options = Vec::new();
    for line in &lines[start + 1..] {
        if line.contains("├─") || line.contains("╰─") {
            break;
        }
        let inner = line
            .trim()
            .strip_prefix('│')
            .and_then(|s| s.strip_suffix('│'))
            .unwrap_or("")
            .trim();
        if let Some(cmd) = inner.strip_prefix("Command: ") {
            if cmd.ends_with('…') {
                command = None;
                held_only = true;
            } else {
                command = Some(cmd.to_owned());
            }
        } else if let Some(opt) = inner.strip_prefix("❯ ") {
            options.push(opt.trim().to_owned());
        } else if !inner.is_empty() {
            options.push(inner.to_owned());
        }
    }
    Some(OmpFixtureDialog {
        title: "Allow tool: bash".to_owned(),
        command,
        held_only,
        options,
    })
}

/// Original test 1: "keeps depth-zero subagents from reporting context for the main pane"
#[test]
fn keeps_depth_zero_subagents_from_reporting_context_for_the_main_pane() {
    let mut contexts: Vec<PaneContext> = Vec::new();
    let mut report = |agent_kind: &str, tokens: u64, window: u64| {
        if !omp_reports_context(agent_kind.into()) {
            return;
        }
        let event = json!({ "contextUsage": { "used": tokens, "window": window } });
        if let ContextUsageResult::Measured(ctx) = context_usage(&event) {
            contexts.push(ctx);
        }
    };

    report("main", 40_000, 200_000);
    report("sub", 3_200, 32_000);
    report("main", 45_000, 200_000);

    assert!(!omp_reports_context(Some("sub")));
    assert!(!omp_reports_context(None));
    assert!(omp_reports_context(Some("main")));
    assert_eq!(
        contexts,
        vec![
            PaneContext {
                used: 40_000.0,
                window: Some(200_000.0),
            },
            PaneContext {
                used: 45_000.0,
                window: Some(200_000.0),
            },
        ]
    );
}

/// Original test 2: "tells the pane its exact context at startup and after a turn"
#[test]
fn tells_the_pane_its_exact_context_at_startup_and_after_a_turn() {
    let adapter = omp_approvals();
    assert_eq!(adapter.kind, "omp");

    let startup = adapter
        .context(&json!({ "contextUsage": { "used": 12_345, "window": 200_000 } }))
        .expect("omp adapter reports context");
    assert_eq!(
        startup,
        ContextUsageResult::Measured(PaneContext {
            used: 12_345.0,
            window: Some(200_000.0),
        })
    );

    let after_turn = adapter
        .context(&json!({ "contextUsage": { "used": 15_123, "window": 200_000 } }))
        .expect("omp adapter reports context");
    assert_eq!(
        after_turn,
        ContextUsageResult::Measured(PaneContext {
            used: 15_123.0,
            window: Some(200_000.0),
        })
    );

    // Unsupported older version (18.13.2) clears/refuses hook attachment.
    assert!(!adapter.supports("18.13.2"));
    assert!(adapter.supports(OMP_HOOK_MIN_VERSION));
}

/// Original test 3: "adds only its extension, for omp 18.x from 18.14.0 and omp 19.x"
#[test]
fn adds_only_its_extension_for_omp_18x_from_18_14_0_and_omp_19x() {
    let adapter = omp_approvals();
    let tmp = TempDir::new("omph");
    let dir = tmp.0.join("h");
    let socket = tmp.0.join("hub.sock");
    let launch_file = tmp.0.join("launch.key");
    let hook = test_hook(&socket.to_string_lossy(), &launch_file.to_string_lossy());

    let extra = vec!["--thinking".to_owned(), "off".to_owned()];
    let args = adapter
        .launch_args(Some(&extra), &hook, &dir)
        .expect("launch_args")
        .expect("should attach extension");
    assert_eq!(args[0], "-e");
    assert_eq!(&args[2..], &["--thinking", "off"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&args[1]).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let content = fs::read_to_string(&args[1]).expect("read ext");
    assert!(content.contains(socket.to_string_lossy().as_ref()));

    assert!(omp_supports("18.14.0"));
    assert!(omp_supports("18.99.0"));
    assert!(omp_supports("19.0.0"));
    assert!(omp_supports("19.2.1"));
    assert!(!omp_supports("18.13.2"));
    assert!(!omp_supports("18.13.99"));
    assert!(!omp_supports("17.99.0"));
    assert!(!omp_supports("20.0.0"));
    assert!(!omp_supports(""));

    // omp 19.2 refuses an extension beside these flags before `--`.
    for refusing in [
        vec!["--no-tools".to_owned()],
        vec!["--no-tools=true".to_owned()],
        vec!["--trusted-extension".to_owned(), "/x/ext.ts".to_owned()],
        vec!["--trusted-extension=/x/ext.ts".to_owned()],
    ] {
        assert!(refuses_extensions(Some(&refusing)), "{refusing:?}");
        assert_eq!(
            adapter
                .launch_args(Some(&refusing), &hook, &dir)
                .expect("launch_args"),
            None
        );
    }

    // After `--`, those flags are positional and do not refuse extensions.
    for after in ["--no-tools", "--no-tools=true", "--trusted-extension"] {
        let passed = vec!["--".to_owned(), after.to_owned()];
        assert!(!refuses_extensions(Some(&passed)), "{after}");
        let res = adapter
            .launch_args(Some(&passed), &hook, &dir)
            .expect("launch_args")
            .expect("should attach");
        assert_eq!(res[0], "-e");
        assert_eq!(&res[2..], &["--", after]);
    }
}

/// Original test 4: "answers omp's own dialog for a shell command from Ovis's card, the dialog closed"
#[test]
fn answers_omps_own_dialog_for_a_shell_command_from_oviss_card_the_dialog_closed() {
    let adapter = omp_approvals();
    let mut tracker = OmpCallTracker::new();
    let command = "cat <<'EOF' > a.txt\nfirst line\n\tsecond\nEOF\necho \"안녕 'Ovis'\" | wc -l";
    tracker.on_tool_call("bash", "call-1", Some(command));

    let prompt = bash_prompt(command, None);
    let req = tracker
        .held_request(Some(&prompt), false)
        .expect("should match tracked bash call");
    assert_eq!(
        req,
        ApprovalRequest {
            command: command.to_owned(),
            description: None,
        }
    );

    // Hub `to_card` accepts the event shape sent by the extension.
    let card = adapter
        .to_card(&json!({ "tool": "bash", "command": command, "description": null }))
        .expect("to_card");
    assert_eq!(card, req);

    // Dialog labels: Approve -> allow, Deny -> deny, session grant -> None (sent as keys).
    assert_eq!(
        adapter.decision(APPROVE_LABEL),
        Some(ApprovalDecision::Allow)
    );
    assert_eq!(adapter.decision(DENY_LABEL), Some(ApprovalDecision::Deny));
    assert_eq!(adapter.decision("Approve bash for this session"), None);
    assert_eq!(omp_decision("Allow once"), None);

    assert_eq!(
        adapter.to_answer(Some(ApprovalDecision::Allow)),
        r#"{"decision":"allow"}"#
    );
    assert_eq!(
        adapter.to_answer(Some(ApprovalDecision::Deny)),
        r#"{"decision":"deny"}"#
    );
    assert_eq!(adapter.to_answer(None), r#"{"decision":null}"#);
}

/// Original test 5: "asks the hub for one approval at a time, the one omp shows, with omp's reason as its words"
#[test]
fn asks_the_hub_for_one_approval_at_a_time_the_one_omp_shows_with_omps_reason_as_its_words() {
    let mut tracker = OmpCallTracker::new();
    tracker.on_tool_call("bash", "call-1", Some("touch a"));
    tracker.on_tool_call("bash", "call-2", Some("touch b"));

    let p1 = bash_prompt("touch a", Some("Prompt required by bash pattern: touch*"));
    let req1 = tracker.held_request(Some(&p1), false).expect("first");
    assert_eq!(
        req1,
        ApprovalRequest {
            command: "touch a".to_owned(),
            description: Some("Prompt required by bash pattern: touch*".to_owned()),
        }
    );
    tracker.on_done("call-1");

    let p2 = bash_prompt("touch b", None);
    let req2 = tracker.held_request(Some(&p2), false).expect("second");
    assert_eq!(
        req2,
        ApprovalRequest {
            command: "touch b".to_owned(),
            description: None,
        }
    );
    tracker.on_done("call-2");

    // Elided prompt is not held; next unelided call still matches cleanly.
    let long_cmd = "x".repeat(3000);
    let elided_prompt = bash_prompt(&format!("{}[…1000ch elided…]", "x".repeat(2000)), None);
    tracker.on_tool_call("bash", "call-3", Some(&long_cmd));
    tracker.on_tool_call("bash", "call-4", Some("touch c"));
    assert_eq!(tracker.held_request(Some(&elided_prompt), false), None);
    tracker.on_done("call-3");

    let p4 = bash_prompt("touch c", None);
    let req4 = tracker.held_request(Some(&p4), false).expect("fourth");
    assert_eq!(req4.command, "touch c");
    assert_eq!(req4.description, None);
}

/// Original test 6: "takes any answer given in the terminal, and releases the held request at once"
#[test]
fn takes_any_answer_given_in_the_terminal_and_releases_the_held_request_at_once() {
    let mut tracker = OmpCallTracker::new();
    tracker.on_tool_call("bash", "call-1", Some("touch a"));
    assert_eq!(tracker.len(), 1);
    let prompt = bash_prompt("touch a", None);
    assert!(tracker.held_request(Some(&prompt), false).is_some());

    // Once resolved in terminal, `tool_approval_resolved` clears the call so it cannot match again.
    tracker.on_done("call-1");
    assert!(tracker.is_empty());
    assert_eq!(tracker.held_request(Some(&prompt), false), None);
    assert_eq!(omp_decision("Approve bash for this session"), None);
}

/// Original test 7: "leaves to omp's dialog alone a prompt it cannot tie to a bash call it saw whole"
#[test]
fn leaves_to_omps_dialog_alone_a_prompt_it_cannot_tie_to_a_bash_call_it_saw_whole() {
    let mut tracker = OmpCallTracker::new();

    // 1. Elided command
    let long_cmd = "x".repeat(3000);
    tracker.on_tool_call("bash", "c1", Some(&long_cmd));
    let elided = bash_prompt(&format!("{}[…1000ch elided…]", "x".repeat(2000)), None);
    assert_eq!(tracker.held_request(Some(&elided), false), None);
    tracker.on_done("c1");

    // 2. Another tool's prompt
    tracker.on_tool_call("bash", "c2", Some("touch a"));
    assert_eq!(
        tracker.held_request(Some("Allow tool: write\nPath: a.txt"), false),
        None
    );

    // 3. Prompt offering grants to remember
    let normal = bash_prompt("touch a", None);
    assert_eq!(tracker.held_request(Some(&normal), true), None);

    // 4. Provider safety check appended under the command
    let with_safety = format!("{normal}\nProvider safety checks:\n1. x");
    assert_eq!(tracker.held_request(Some(&with_safety), false), None);
    tracker.on_done("c2");

    // 5. A call whose literal command ends with `[…1000ch elided…]` must still be rejected.
    let cut = format!("{}[…1000ch elided…]", "x".repeat(2000));
    tracker.on_tool_call("bash", "call-2", Some(&cut));
    assert_eq!(
        tracker.held_request(Some(&bash_prompt(&cut, None)), false),
        None
    );

    // 6. CALLS_MAX eviction (oldest entry evicted once size exceeds 64).
    let mut cap_tracker = OmpCallTracker::new();
    for i in 0..=CALLS_MAX {
        cap_tracker.on_tool_call("bash", &format!("id-{i}"), Some(&format!("cmd-{i}")));
    }
    assert_eq!(cap_tracker.len(), CALLS_MAX);
    assert_eq!(
        cap_tracker.held_request(Some(&bash_prompt("cmd-0", None)), false),
        None
    );
    assert!(
        cap_tracker
            .held_request(Some(&bash_prompt("cmd-1", None)), false)
            .is_some()
    );
    assert!(
        cap_tracker
            .held_request(Some(&bash_prompt(&format!("cmd-{CALLS_MAX}"), None)), false)
            .is_some()
    );

    // 7. RPC mode is excluded from main stream.
    assert!(!omp_is_main_stream(Some("main"), Some("rpc")));
    assert!(omp_is_main_stream(Some("main"), Some("tui")));
    assert!(omp_is_main_stream(Some("main"), None));
    assert!(!omp_is_main_stream(Some("sub"), Some("tui")));
}

/// Original test 8: "reads the command of omp's bash approval, and a command omp cut is a card only for a held request"
#[test]
fn reads_the_command_of_omps_bash_approval_and_a_command_omp_cut_is_a_card_only_for_a_held_request()
{
    let short_18 = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/omp-approval-hook-18.14.0-short.txt"
    ));
    let multi_18 = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/omp-approval-hook-18.14.0-multi.txt"
    ));
    let short_19 = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/omp-approval-hook-19.2.1-short.txt"
    ));

    let d18_short = parse_omp_fixture(short_18).expect("parse 18.14.0 short");
    assert_eq!(d18_short.title, "Allow tool: bash");
    assert_eq!(d18_short.options, vec!["Approve", "Deny"]);
    assert_eq!(d18_short.command.as_deref(), Some("touch qa-short-a1.flag"));
    assert!(!d18_short.held_only);

    let d18_multi = parse_omp_fixture(multi_18).expect("parse 18.14.0 multi");
    assert_eq!(d18_multi.title, "Allow tool: bash");
    assert_eq!(d18_multi.options, vec!["Approve", "Deny"]);
    assert_eq!(d18_multi.command, None);
    assert!(d18_multi.held_only);

    let d19_short = parse_omp_fixture(short_19).expect("parse 19.2.1 short");
    assert_eq!(d19_short.title, "Allow tool: bash");
    assert_eq!(
        d19_short.options,
        vec!["Approve", "Approve bash for this session", "Deny"]
    );
    assert_eq!(d19_short.command.as_deref(), Some("touch qa19.flag"));
    assert!(!d19_short.held_only);
    assert_eq!(omp_decision("Approve"), Some(ApprovalDecision::Allow));
    assert_eq!(omp_decision("Approve bash for this session"), None);
    assert_eq!(omp_decision("Deny"), Some(ApprovalDecision::Deny));
}

/// Original test 9: "streams live deltas from the main TUI agent while isolating depth-zero subagents and resetting on session switches"
#[test]
fn streams_live_deltas_from_main_tui_agent_while_isolating_subagents_and_resetting_on_session_switches()
 {
    let store = MemoryExtensionFileStore::new();
    let hook = test_hook("/tmp/hub.sock", "/tmp/launch.key");
    let args = omp_approvals()
        .launch_args_with_store(None, &hook, std::path::Path::new("/tmp/h"), &store)
        .expect("launch")
        .expect("args");
    assert_eq!(args[0], "-e");
    assert_eq!(store.len(), 1);

    let mut stream = DeltaStreamState::new();

    // Subagent and RPC instances must emit zero deltas or resets.
    for (kind, mode) in [(Some("sub"), Some("tui")), (Some("main"), Some("rpc"))] {
        let is_main = omp_is_main_stream(kind, mode);
        assert!(!is_main);
        stream.handle_event("agent_start", &json!({}), is_main);
        stream.handle_event(
            "message_start",
            &json!({ "message": { "role": "assistant" } }),
            is_main,
        );
        stream.handle_event(
            "message_update",
            &json!({
                "message": { "role": "assistant" },
                "assistantMessageEvent": { "type": "thinking_delta", "contentIndex": 0, "delta": "secret thought" }
            }),
            is_main,
        );
        stream.handle_event(
            "message_update",
            &json!({
                "message": { "role": "assistant" },
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 1, "delta": "secret text" }
            }),
            is_main,
        );
        stream.handle_event(
            "message_end",
            &json!({ "message": { "role": "assistant", "stopReason": "stop" } }),
            is_main,
        );
        stream.handle_event("session_shutdown", &json!({}), is_main);
    }
    assert!(stream.emitted().is_empty());

    // Main TUI agent streams thinking + text while ignoring a subagent shutdown mid-stream.
    let main_ok = omp_is_main_stream(Some("main"), Some("tui"));
    assert!(main_ok);
    stream.handle_event("agent_start", &json!({}), main_ok);
    stream.handle_event(
        "message_start",
        &json!({ "message": { "role": "assistant" } }),
        main_ok,
    );
    stream.handle_event(
        "message_update",
        &json!({
            "message": { "role": "assistant" },
            "assistantMessageEvent": { "type": "thinking_delta", "contentIndex": 0, "delta": "Planning..." }
        }),
        main_ok,
    );
    stream.handle_event(
        "session_shutdown",
        &json!({}),
        omp_is_main_stream(Some("sub"), Some("tui")),
    );
    assert!(!stream.is_socket_closed());
    stream.handle_event(
        "message_update",
        &json!({
            "message": { "role": "assistant" },
            "assistantMessageEvent": { "type": "text_delta", "contentIndex": 1, "delta": "Hello from omp!" }
        }),
        main_ok,
    );
    stream.handle_event(
        "message_end",
        &json!({ "message": { "role": "assistant", "stopReason": "stop" } }),
        main_ok,
    );

    let events = stream.take_emitted();
    assert_eq!(events.len(), 3);
    // Validate each emitted event also round-trips through `delta_event`.
    for ev in &events {
        let wire = json!({ "conversationDelta": ev });
        assert_eq!(delta_event(&wire), Some(ev.clone()));
    }
    assert!(matches!(
        &events[0],
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Thinking,
            delta,
            ..
        } if delta == "Planning..."
    ));
    assert!(matches!(
        &events[1],
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta,
            ..
        } if delta == "Hello from omp!"
    ));
    assert_eq!(
        events[2],
        ConversationDeltaEvent::Reset {
            reset: true,
            kind: None,
            is_final: Some(true),
        }
    );

    // Switching sessions while settling emits a non-final reset.
    stream.handle_event("session_switch", &json!({}), main_ok);
    let after_switch = stream.take_emitted();
    assert_eq!(
        after_switch,
        vec![ConversationDeltaEvent::Reset {
            reset: true,
            kind: None,
            is_final: None,
        }]
    );

    // Shutdown closes socket cleanly.
    stream.handle_event("session_shutdown", &json!({}), main_ok);
    assert!(stream.is_socket_closed());
    assert!(to_card(&json!({ "tool": "bash", "command": "echo ok" })).is_some());
    assert_eq!(to_answer(None), r#"{"decision":null}"#);
}
