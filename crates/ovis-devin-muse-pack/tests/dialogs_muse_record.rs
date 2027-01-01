//! Unit tests for `dialogs_muse_record` (`server/dialogs/muse-record.ts`).

use std::fs;
use std::path::Path;

use ovis_devin_muse_pack::{MUSE_RECORD, MuseRecord, muse_after_re, muse_dialog_re, muse_lead_re};
use ovis_dialogs_registry_records::core_compat::shared::RecordRequest;
use ovis_dialogs_registry_records::record::AgentRecord;
use serde_json::json;

fn read_fixture(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(rel);
    fs::read_to_string(path).expect("read fixture")
}

#[test]
fn extracts_single_open_shell_command_approval_request() {
    let line = json!({
        "payload_type": "runtime.session",
        "payload": {
            "kind": "approval",
            "event": {
                "kind": "requested",
                "pending_action_id": "act-1",
                "approval_subject": {
                    "kind": "shell_command",
                    "raw_command": "touch am-short.flag"
                }
            }
        }
    })
    .to_string();
    assert_eq!(
        MUSE_RECORD.pending(&line),
        Some(RecordRequest {
            id: "act-1".to_string(),
            command: "touch am-short.flag".to_string(),
        })
    );
}

#[test]
fn closes_approval_on_decision_applied() {
    let req = json!({
        "payload_type": "runtime.session",
        "payload": {
            "kind": "approval",
            "event": {
                "kind": "requested",
                "pending_action_id": "act-2",
                "approval_subject": {"kind": "shell_command", "raw_command": "ls -la"}
            }
        }
    })
    .to_string();
    let dec = json!({
        "payload_type": "runtime.session",
        "payload": {
            "kind": "approval",
            "event": {
                "kind": "decision_applied",
                "pending_action_id": "act-2"
            }
        }
    })
    .to_string();
    assert_eq!(MUSE_RECORD.pending(&format!("{req}\n{dec}\n")), None);
}

#[test]
fn closes_approval_on_approval_wait_effect_terminal() {
    let req = json!({
        "payload_type": "runtime.session",
        "payload": {
            "kind": "approval",
            "event": {
                "kind": "requested",
                "pending_action_id": "act-3",
                "approval_subject": {"kind": "shell_command", "raw_command": "rm foo"}
            }
        }
    })
    .to_string();
    let term = json!({
        "payload_type": "approval_wait.effect.terminal",
        "payload": {
            "record": {"pending_action_id": "act-3"}
        }
    })
    .to_string();
    assert_eq!(MUSE_RECORD.pending(&format!("{req}\n{term}\n")), None);
}

#[test]
fn returns_none_when_multiple_open_or_non_shell_subject() {
    let r1 = json!({
        "payload_type": "runtime.session",
        "payload": {
            "kind": "approval",
            "event": {
                "kind": "requested",
                "pending_action_id": "a1",
                "approval_subject": {"kind": "shell_command", "raw_command": "echo 1"}
            }
        }
    })
    .to_string();
    let r2 = json!({
        "payload_type": "runtime.session",
        "payload": {
            "kind": "approval",
            "event": {
                "kind": "requested",
                "pending_action_id": "a2",
                "approval_subject": {"kind": "shell_command", "raw_command": "echo 2"}
            }
        }
    })
    .to_string();
    assert_eq!(MUSE_RECORD.pending(&format!("{r1}\n{r2}\n")), None);

    let non_shell = json!({
        "payload_type": "runtime.session",
        "payload": {
            "kind": "approval",
            "event": {
                "kind": "requested",
                "pending_action_id": "a3",
                "approval_subject": {"kind": "file_write", "path": "/tmp/x"}
            }
        }
    })
    .to_string();
    assert_eq!(MUSE_RECORD.pending(&non_shell), None);
}

#[test]
fn matches_recorded_muse_card_fixture_cases() {
    let raw = read_fixture("record-cards/muse.json");
    let root: serde_json::Value = serde_json::from_str(&raw).expect("parse muse.json");
    let turns = root["turns"].as_array().expect("turns array");
    assert!(!turns.is_empty());
    let record = MuseRecord;
    let shape = record.shape();
    assert!(shape.dialog.is_some());
    assert!(shape.lead.is_some());
    assert!(shape.after.is_some());
    for turn in turns {
        let before_lines: Vec<&str> = turn["record"]
            .as_array()
            .expect("record array")
            .iter()
            .map(|v| v.as_str().expect("record line"))
            .collect();
        let before_log = before_lines.join("\n");
        let expected_cmd = turn["command"].as_str().expect("command");
        let pending = record.pending(&before_log);
        assert_eq!(
            pending.as_ref().map(|r| r.command.as_str()),
            Some(expected_cmd),
            "turn {:?}",
            turn["turn"]
        );

        let after_lines: Vec<&str> = turn["after"]
            .as_array()
            .expect("after array")
            .iter()
            .map(|v| v.as_str().expect("after line"))
            .collect();
        let after_log = after_lines.join("\n");
        assert_eq!(
            record.pending(&after_log),
            None,
            "after turn {:?}",
            turn["turn"]
        );
    }
}

#[test]
fn dialog_shape_regexes_match_muse_approval_prompt_lines() {
    let dialog_re = muse_dialog_re().expect("dialog re");
    let lead_re = muse_lead_re().expect("lead re");
    let after_re = muse_after_re().expect("after re");

    assert!(dialog_re.is_match("Would you like to run the following command?"));
    assert!(!dialog_re.is_match("Would you like to edit this file?"));
    assert!(lead_re.is_match("$ touch am-short.flag"));
    assert!(!lead_re.is_match("touch am-short.flag"));
    assert!(after_re.is_match("Stage 1/1"));
    assert!(after_re.is_match("Stage 2/10"));
    assert!(!after_re.is_match("Stage a/b"));
}
