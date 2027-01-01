use std::fs;
use std::path::PathBuf;

use ovis_approvals_ext::types::{ApprovalDecision, HookCommand};
use ovis_copilot_ops_and_skills::{
    ApprovalAdapter, COPILOT_APPROVALS, COPILOT_HOOK_EVENTS, COPILOT_HOOK_MIN_VERSION,
    CopilotSessionEvent, CopilotTurnEvent, OpsError, TOLD_TIMEOUT_S,
};
use serde_json::{Value, json};
use tempfile::tempdir;

const HOOKS_FIXTURE: &str = include_str!("fixtures/copilot-1.0.109-hooks.jsonl");

#[test]
fn replays_copilot_1_0_109_hooks_fixture() {
    let lines: Vec<Value> = HOOKS_FIXTURE
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).expect("valid fixture json"))
        .collect();
    assert_eq!(lines.len(), 15);

    let mut sessions = Vec::new();
    let mut turns = Vec::new();
    for event in &lines {
        assert_eq!(COPILOT_APPROVALS.to_card(event), None);
        if let Some(s) = COPILOT_APPROVALS.session(event) {
            sessions.push(s);
        }
        if let Some(t) = COPILOT_APPROVALS.turn(event) {
            turns.push(t);
        }
    }

    // Line 7 is `permissionRequest` (no `hook_event_name`) -> ignored by both session() and turn()
    assert_eq!(sessions.len(), 14);
    assert_eq!(turns.len(), 8); // 4 UserPromptSubmit + 4 Stop

    // First session starts, prompts, stops with transcript, ends
    assert_eq!(
        sessions[0],
        CopilotSessionEvent::Session {
            session: "42eec6eb-dbb8-403b-a959-bad5a446e598".into()
        }
    );
    assert_eq!(
        sessions[3],
        CopilotSessionEvent::Ended {
            ended: "42eec6eb-dbb8-403b-a959-bad5a446e598".into()
        }
    );
    assert_eq!(turns[0], CopilotTurnEvent::Began { prompt: None });
    assert_eq!(
        turns[1],
        CopilotTurnEvent::Ended {
            prompt: None,
            transcript: Some(
                "/home/user/.copilot/session-state/42eec6eb-dbb8-403b-a959-bad5a446e598/events.jsonl"
                    .into()
            ),
        }
    );

    // permissionRequest line specifically returns None for both
    assert_eq!(COPILOT_APPROVALS.session(&lines[6]), None);
    assert_eq!(COPILOT_APPROVALS.turn(&lines[6]), None);
}

#[test]
fn launch_args_creates_plugin_dir_with_exact_json_and_permissions() {
    let dir = tempdir().unwrap();
    let hook = HookCommand {
        command: "/usr/local/bin/ovis-server".into(),
        args: vec!["approval-hook".into(), "--key".into(), "k1".into()],
    };
    let existing = vec!["--model".into(), "gpt-5".into()];
    let args = COPILOT_APPROVALS
        .launch_args(Some(&existing), &hook, dir.path())
        .unwrap();

    assert_eq!(args.len(), 4);
    assert_eq!(args[0], "--plugin-dir");
    assert_eq!(args[2], "--model");
    assert_eq!(args[3], "gpt-5");

    let plugin_dir = PathBuf::from(&args[1]);
    assert!(plugin_dir.is_dir());
    assert!(
        plugin_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".plugin")
    );

    let plugin_json: Value =
        serde_json::from_str(&fs::read_to_string(plugin_dir.join("plugin.json")).unwrap()).unwrap();
    assert_eq!(
        plugin_json,
        json!({
            "name": "ovis-hooks",
            "version": "1.0.0",
            "description": "Tells Ovis the session and turns of a Copilot it started."
        })
    );

    let hooks_json: Value =
        serde_json::from_str(&fs::read_to_string(plugin_dir.join("hooks.json")).unwrap()).unwrap();
    assert_eq!(hooks_json["version"], json!(1));
    let hooks_obj = hooks_json["hooks"].as_object().unwrap();
    assert_eq!(hooks_obj.len(), COPILOT_HOOK_EVENTS.len());
    for ev in COPILOT_HOOK_EVENTS {
        assert_eq!(
            hooks_obj[ev],
            json!([{
                "type": "command",
                "exec": "/usr/local/bin/ovis-server",
                "args": ["approval-hook", "--key", "k1"],
                "timeoutSec": TOLD_TIMEOUT_S,
            }])
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&plugin_dir).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(plugin_dir.join("hooks.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }
}

#[test]
fn boundary_supports_version_gating() {
    assert_eq!(COPILOT_HOOK_MIN_VERSION, "1.0.109");
    assert!(!COPILOT_APPROVALS.supports("1.0.108"));
    assert!(COPILOT_APPROVALS.supports("1.0.109"));
    assert!(COPILOT_APPROVALS.supports("1.0.121"));
    assert!(COPILOT_APPROVALS.supports("1.1.0"));
    assert!(!COPILOT_APPROVALS.supports("2.0.0"));
    assert!(!COPILOT_APPROVALS.supports("0.9.999"));
    assert!(!COPILOT_APPROVALS.supports(""));
    assert!(!COPILOT_APPROVALS.supports("v1.0.109"));
}

#[test]
fn boundary_launch_args_none_and_duplicate_dir_error() {
    let dir = tempdir().unwrap();
    let hook = HookCommand {
        command: "ovis".into(),
        args: vec![],
    };
    let args = COPILOT_APPROVALS
        .launch_args_with_id(None, &hook, dir.path(), "fixed-id")
        .unwrap();
    assert_eq!(args.len(), 2);

    // Calling again with the same plugin ID fails with typed OpsError::HookIo (never masked)
    let err = COPILOT_APPROVALS
        .launch_args_with_id(None, &hook, dir.path(), "fixed-id")
        .unwrap_err();
    assert!(matches!(err, OpsError::HookIo { .. }));
}

#[test]
fn boundary_turn_events_edge_cases() {
    // Stop without transcript_path
    assert_eq!(
        COPILOT_APPROVALS.turn(&json!({"hook_event_name": "Stop"})),
        Some(CopilotTurnEvent::Ended {
            prompt: None,
            transcript: None,
        })
    );
    // Stop with JS-blank transcript_path (NBSP + BOM) -> None
    assert_eq!(
        COPILOT_APPROVALS.turn(&json!({
            "hook_event_name": "Stop",
            "transcript_path": "\u{00A0}\u{FEFF} \t"
        })),
        Some(CopilotTurnEvent::Ended {
            prompt: None,
            transcript: None,
        })
    );
    // U+0085 NEXT LINE is NOT JS whitespace (js_blank parity) -> preserved!
    assert_eq!(
        COPILOT_APPROVALS.turn(&json!({
            "hook_event_name": "Stop",
            "transcript_path": "\u{0085}"
        })),
        Some(CopilotTurnEvent::Ended {
            prompt: None,
            transcript: Some("\u{0085}".into()),
        })
    );
    // Non-object JSON values
    assert_eq!(COPILOT_APPROVALS.turn(&json!(null)), None);
    assert_eq!(COPILOT_APPROVALS.turn(&json!([])), None);
    assert_eq!(COPILOT_APPROVALS.turn(&json!("Stop")), None);
}

#[test]
fn boundary_session_events_edge_cases() {
    // Blank or non-string session_id -> None
    assert_eq!(
        COPILOT_APPROVALS.session(&json!({"hook_event_name": "SessionStart", "session_id": "   "})),
        None
    );
    assert_eq!(
        COPILOT_APPROVALS.session(&json!({"hook_event_name": "SessionStart", "session_id": 123})),
        None
    );
    // Unknown event name -> None
    assert_eq!(
        COPILOT_APPROVALS.session(&json!({"hook_event_name": "OtherEvent", "session_id": "s1"})),
        None
    );
    // Untrimmed non-blank session_id is preserved verbatim (matches TS `text()`)
    assert_eq!(
        COPILOT_APPROVALS
            .session(&json!({"hook_event_name": "SessionStart", "session_id": " s1 "})),
        Some(CopilotSessionEvent::Session {
            session: " s1 ".into()
        })
    );
    // SessionEnd returns Ended
    assert_eq!(
        COPILOT_APPROVALS.session(&json!({"hook_event_name": "SessionEnd", "session_id": "s1"})),
        Some(CopilotSessionEvent::Ended { ended: "s1".into() })
    );
}

#[test]
fn boundary_told_only_and_noop_approval_methods() {
    assert_eq!(COPILOT_APPROVALS.kind(), "copilot");
    assert!(COPILOT_APPROVALS.told_only());
    assert_eq!(COPILOT_APPROVALS.decision("Allow once"), None);
    assert_eq!(COPILOT_APPROVALS.decision("Deny"), None);
    assert_eq!(COPILOT_APPROVALS.to_answer(None), "");
    assert_eq!(
        COPILOT_APPROVALS.to_answer(Some(ApprovalDecision::Allow)),
        ""
    );
    assert_eq!(
        COPILOT_APPROVALS.to_answer(Some(ApprovalDecision::Deny)),
        ""
    );
}

#[test]
fn boundary_serialization_matches_ts_wire_shape() {
    assert_eq!(
        serde_json::to_value(CopilotTurnEvent::Began { prompt: None }).unwrap(),
        json!({"turn": "began", "prompt": null})
    );
    assert_eq!(
        serde_json::to_value(CopilotTurnEvent::Ended {
            prompt: None,
            transcript: None
        })
        .unwrap(),
        json!({"turn": "ended", "prompt": null})
    );
    assert_eq!(
        serde_json::to_value(CopilotTurnEvent::Ended {
            prompt: None,
            transcript: Some("/a/b".into())
        })
        .unwrap(),
        json!({"turn": "ended", "prompt": null, "transcript": "/a/b"})
    );
    assert_eq!(
        serde_json::to_value(CopilotSessionEvent::Session {
            session: "x".into()
        })
        .unwrap(),
        json!({"session": "x"})
    );
    assert_eq!(
        serde_json::to_value(CopilotSessionEvent::Ended { ended: "x".into() }).unwrap(),
        json!({"ended": "x"})
    );
}
