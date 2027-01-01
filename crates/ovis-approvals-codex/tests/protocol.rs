use std::collections::HashMap;

use ovis_approvals_codex::{
    codex_answer, codex_answer_checked, codex_approval_source, codex_card, codex_decision,
    codex_decision_checked, codex_resume_argv, launcher_script, server_args, shell_script,
    supports_codex_server, CodexApprovalsError, FileChange, ServerArgs,
};
use ovis_approvals_hub::{ApprovalDecision, ApprovalDialog, ApprovalHub, HubOptions};
use serde_json::json;

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_owned()).collect()
}

#[test]
fn shell_script_unwraps_codex_shell_wrappers() {
    assert_eq!(shell_script("/bin/bash -lc 'ls -la'"), "ls -la");
    assert_eq!(
        shell_script("/bin/bash -c 'touch am-short.flag'"),
        "touch am-short.flag"
    );
    assert_eq!(
        shell_script(r#"/bin/zsh -lc 'echo '"'"'Ovis'"'"' "x"'"#),
        r#"echo 'Ovis' "x""#
    );
    assert_eq!(
        shell_script(
            "/bin/bash -lc 'cat <<'\\''EOF'\\'' > a.txt\nfirst line\n\tthird\nEOF\nwc -l a.txt'"
        ),
        "cat <<'EOF' > a.txt\nfirst line\n\tthird\nEOF\nwc -l a.txt"
    );
    assert_eq!(
        shell_script("/bin/bash -c \"printf %s A\\\nB\""),
        "printf %s AB"
    );
    assert_eq!(shell_script("/bin/bash -c ab\\\ncd"), "abcd");
    assert_eq!(shell_script("/usr/bin/sh -c 'echo 한글'"), "echo 한글");
}

#[test]
fn shell_script_keeps_non_wrapper_or_unsafe_commands() {
    assert_eq!(shell_script("ls -la"), "ls -la");
    assert_eq!(
        shell_script("/bin/bash -lc 'ls' extra"),
        "/bin/bash -lc 'ls' extra"
    );
    assert_eq!(
        shell_script("/bin/bash -lc \"$(evil)\""),
        "/bin/bash -lc \"$(evil)\""
    );
    assert_eq!(
        shell_script("/bin/bash -lc 'unclosed"),
        "/bin/bash -lc 'unclosed"
    );
    assert_eq!(
        shell_script("python3 -c 'print(1)'"),
        "python3 -c 'print(1)'"
    );
}

#[test]
fn codex_card_formats_command_edit_and_permissions() {
    let recorded = json!({
        "command": "/bin/bash -lc 'ls -la'",
        "cwd": "/home/user/work",
        "reason": "Do you approve running ls -la in the workspace with escalated permissions?",
        "availableDecisions": ["accept", "cancel"]
    });
    let card = codex_card("item/commandExecution/requestApproval", &recorded, None)
        .expect("recorded command card");
    assert_eq!(card.command, "ls -la");
    assert_eq!(
        card.description.as_deref(),
        Some("Do you approve running ls -la in the workspace with escalated permissions?\nin /home/user/work")
    );
    assert_eq!(card.dialog.as_deref(), Some("command"));

    let elsewhere = json!({
        "command": "/bin/bash -lc 'ls -la'",
        "cwd": "/srv/other",
        "environmentId": "remote-1",
        "reason": "Do you approve running ls -la in the workspace with escalated permissions?",
        "additionalPermissions": {
            "network": { "enabled": true },
            "fileSystem": { "read": null, "write": ["/srv"] }
        }
    });
    let card2 = codex_card("item/commandExecution/requestApproval", &elsewhere, None)
        .expect("elsewhere card");
    assert_eq!(
        card2.description.as_deref(),
        Some("Do you approve running ls -la in the workspace with escalated permissions?\nin /srv/other\nenvironment: remote-1\nwith network: on\nwith write: /srv")
    );

    // Unspellable permission entries -> left to TUI
    let with_entries = json!({
        "command": "/bin/bash -lc 'ls -la'",
        "additionalPermissions": {
            "network": null,
            "fileSystem": { "read": null, "write": null, "entries": [{ "path": "/x" }] }
        }
    });
    assert!(codex_card("item/commandExecution/requestApproval", &with_entries, None).is_none());

    // writeStdin, networkApprovalContext, unannounced edit, userInput, MCP elicitation -> None
    assert!(codex_card(
        "item/commandExecution/requestApproval",
        &json!({ "command": "ls", "kind": "writeStdin" }),
        None
    )
    .is_none());
    assert!(codex_card(
        "item/commandExecution/requestApproval",
        &json!({ "command": "ls", "networkApprovalContext": { "host": "example.com" } }),
        None
    )
    .is_none());
    assert!(codex_card(
        "item/fileChange/requestApproval",
        &json!({ "itemId": "i1", "reason": null }),
        None
    )
    .is_none());
    assert!(codex_card("item/tool/requestUserInput", &recorded, None).is_none());
    assert!(codex_card(
        "mcpServer/elicitation/request",
        &json!({ "mode": "form", "serverName": "deploy", "message": "Ship it?" }),
        None
    )
    .is_none());

    // Announced fileChange edits
    let mut changes = HashMap::new();
    changes.insert(
        "i1".to_owned(),
        vec![
            FileChange {
                path: "/w/a.txt".to_owned(),
                kind: "add".to_owned(),
                diff: "+hello".to_owned(),
                move_path: None,
            },
            FileChange {
                path: "/w/b.txt".to_owned(),
                kind: "update".to_owned(),
                diff: "-x\n+y".to_owned(),
                move_path: Some("/elsewhere/b.txt".to_owned()),
            },
        ],
    );
    let edit_card = codex_card(
        "item/fileChange/requestApproval",
        &json!({ "itemId": "i1", "reason": "outside the workspace" }),
        Some(&changes),
    )
    .expect("edit card");
    assert_eq!(
        edit_card.command,
        "add /w/a.txt\n+hello\nupdate /w/b.txt -> /elsewhere/b.txt\n-x\n+y"
    );
    assert_eq!(
        edit_card.description.as_deref(),
        Some("outside the workspace")
    );
    assert_eq!(edit_card.dialog.as_deref(), Some("edit"));

    // Permissions grant
    let grant_card = codex_card(
        "item/permissions/requestApproval",
        &json!({
            "reason": "needs the net",
            "permissions": { "network": { "enabled": true }, "fileSystem": { "read": null, "write": ["/srv"] } }
        }),
        None,
    )
    .expect("grant card");
    assert_eq!(grant_card.command, "network: on\nwrite: /srv");
    assert_eq!(grant_card.description.as_deref(), Some("needs the net"));
    assert_eq!(grant_card.dialog.as_deref(), Some("grant"));

    assert!(codex_card(
        "item/permissions/requestApproval",
        &json!({ "reason": "nothing", "permissions": { "network": null, "fileSystem": null } }),
        None
    )
    .is_none());
}

#[test]
fn codex_decision_whitelist_and_answer_payloads() {
    assert_eq!(
        codex_decision("Yes, proceed (y)"),
        Some(ApprovalDecision::Allow)
    );
    assert_eq!(
        codex_decision("No, and tell Codex what to do differently (esc)"),
        Some(ApprovalDecision::Deny)
    );
    assert_eq!(
        codex_decision("Yes, and don't ask again for commands that start with `ls -la` (p)"),
        None
    );
    assert_eq!(
        codex_decision("Yes, grant these permissions for this turn (y)"),
        Some(ApprovalDecision::Allow)
    );
    assert_eq!(
        codex_decision("Yes, grant these permissions for this session (s)"),
        None
    );
    assert_eq!(
        codex_decision("Yes, grant for this turn with strict auto review (r)"),
        None
    );
    assert_eq!(codex_decision("Yes, provide the requested info"), None);

    assert!(matches!(
        codex_decision_checked("Yes, grant these permissions for this session (s)"),
        Err(CodexApprovalsError::InvalidDecision(_))
    ));

    let cmd_method = "item/commandExecution/requestApproval";
    assert_eq!(
        codex_answer(cmd_method, &json!({}), ApprovalDecision::Allow),
        Some(serde_json::from_value(json!({ "decision": "accept" })).expect("map"))
    );
    assert_eq!(
        codex_answer(cmd_method, &json!({}), ApprovalDecision::Deny),
        Some(serde_json::from_value(json!({ "decision": "cancel" })).expect("map"))
    );
    assert_eq!(
        codex_answer(
            cmd_method,
            &json!({ "availableDecisions": ["accept", "decline"] }),
            ApprovalDecision::Deny
        ),
        Some(serde_json::from_value(json!({ "decision": "decline" })).expect("map"))
    );
    assert_eq!(
        codex_answer(
            "item/permissions/requestApproval",
            &json!({ "permissions": { "network": { "enabled": true }, "fileSystem": null } }),
            ApprovalDecision::Allow
        ),
        Some(
            serde_json::from_value(json!({
                "permissions": { "network": { "enabled": true } },
                "scope": "turn"
            }))
            .expect("map")
        )
    );
    assert_eq!(
        codex_answer(
            "item/permissions/requestApproval",
            &json!({ "permissions": { "network": { "enabled": true }, "fileSystem": null } }),
            ApprovalDecision::Deny
        ),
        Some(serde_json::from_value(json!({ "permissions": {}, "scope": "turn" })).expect("map"))
    );
    assert!(matches!(
        codex_answer_checked("unknown/method", &json!({}), ApprovalDecision::Allow),
        Err(CodexApprovalsError::UnsupportedMethod(_))
    ));
}

#[test]
fn version_gating_server_args_and_resume_argv() {
    for v in [
        "0.169.0",
        "0.171.0",
        "0.172.0",
        "0.173.0",
        "0.174.0",
        "0.174.0-alpha.5",
    ] {
        assert!(supports_codex_server(v), "expected {v} supported");
    }
    for v in [
        "0.168.9",
        "0.175.0",
        "0.175.0+vendor",
        "0.176.0-alpha.6",
        "not-a-version",
    ] {
        assert!(!supports_codex_server(v), "expected {v} unsupported");
    }

    let args = s(&[
        "--sandbox",
        "read-only",
        "--ask-for-approval",
        "on-request",
        "--model",
        "gpt-6",
        "-c",
        "model_reasoning_effort=high",
        "--",
        "hi -c x",
    ]);
    assert_eq!(
        server_args(&args),
        Some(ServerArgs {
            server: s(&["-c", "model_reasoning_effort=high"]),
            tui: args.clone(),
        })
    );
    assert_eq!(
        server_args(&s(&["--config=a=1", "--enable", "x"]))
            .expect("inline flag")
            .server,
        s(&["--config", "a=1", "--enable", "x"])
    );
    assert_eq!(server_args(&s(&["resume", "abc"])), None);
    assert_eq!(server_args(&s(&["--remote", "ws://x"])), None);
    assert_eq!(server_args(&s(&["-c"])), None);

    let tid = "01A210A7-62BD-79A2-9C7B-0C09D625D336";
    let tid_lower = "01a210a7-62bd-79a2-9c7b-0c09d625d336";
    assert_eq!(
        codex_resume_argv(
            &s(&[
                "/usr/bin/codex",
                "--remote",
                "unix:///tmp/c.sock",
                "--model",
                "gpt-6",
                "-c",
                "a=1",
                "--",
                "hello"
            ]),
            tid
        ),
        Some(s(&[
            "codex", "resume", "--model", "gpt-6", "-c", "a=1", tid_lower
        ]))
    );
    assert_eq!(
        codex_resume_argv(
            &s(&[
                "node",
                "--no-warnings",
                "/opt/codex.js",
                "resume",
                "--last",
                "old-id",
                "--remote=unix:///tmp/c.sock",
                "--sandbox=read-only"
            ]),
            tid
        ),
        Some(s(&["codex", "resume", "--sandbox", "read-only", tid_lower]))
    );
    assert_eq!(codex_resume_argv(&s(&["python3", "app.py"]), tid), None);
    assert_eq!(codex_resume_argv(&s(&["codex"]), "not-a-uuid"), None);
    assert_eq!(
        codex_resume_argv(&s(&["codex", "--unknown-flag", "x"]), tid),
        None
    );

    let script = launcher_script(
        "/tmp/ovis-codex-123",
        &s(&["-c", "a=1"]),
        &s(&["--model", "m", "--", "it's ok"]),
        &s(&["--model", "m", "--", "it's ok"]),
    )
    .expect("script");
    assert!(script.starts_with("#!/bin/sh\n"));
    assert!(script.contains("codex 'app-server' '-c' 'a=1' --listen \"unix://$socket\""));
    assert!(script.contains("codex --remote \"unix://$socket\" '--model' 'm' '--' 'it'\\''s ok'"));
}

#[test]
fn approval_hub_binding_and_rebind_for_codex_cards() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut hub = ApprovalHub::new(dir.path().join("h"), vec![], HubOptions::default());
    let source = codex_approval_source();

    let make = codex_card(
        "item/commandExecution/requestApproval",
        &json!({ "command": "/bin/bash -lc 'make check'", "cwd": "/work" }),
        None,
    )
    .expect("make card");
    hub.hold("w1:p1", source.clone(), make, |_| {})
        .expect("held 1");
    assert_eq!(
        hub.shown("w1:p1", Some(&ApprovalDialog::with_kind(None, "command")))
            .0
            .map(|h| h.command),
        Some("make check".to_owned())
    );

    let second = codex_card(
        "item/commandExecution/requestApproval",
        &json!({ "command": "/bin/bash -lc 'printf innocuous'", "cwd": "/work" }),
        None,
    )
    .expect("second card");
    hub.hold("w1:p1", source.clone(), second, |_| {})
        .expect("held 2");
    assert!(hub
        .shown("w1:p1", Some(&ApprovalDialog::with_kind(None, "command")))
        .0
        .is_none());
    assert_eq!(
        hub.shown(
            "w1:p1",
            Some(&ApprovalDialog::with_kind(
                Some("make check".to_owned()),
                "command"
            ))
        )
        .0
        .map(|h| h.command),
        Some("make check".to_owned())
    );

    // Rebind from fap-1 to t9 and settle via answer
    let settled = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let settled_clone = std::sync::Arc::clone(&settled);
    let ls_card = codex_card(
        "item/commandExecution/requestApproval",
        &json!({ "command": "/bin/bash -lc 'ls -la'" }),
        None,
    )
    .expect("ls card");
    let handle = hub
        .hold("fap-1", source, ls_card, move |dec| {
            settled_clone.lock().expect("lock").push(dec);
        })
        .expect("held fap");
    hub.rebind("fap-1", "t9");
    assert!(hub.held("fap-1").is_empty());
    assert_eq!(hub.held("t9").len(), 1);
    let (ok, _) = hub.answer(
        "t9",
        &ApprovalDialog::with_kind(Some("ls -la".to_owned()), "command"),
        &handle.id,
        ApprovalDecision::Deny,
    );
    assert!(ok);
    assert_eq!(
        *settled.lock().expect("lock"),
        vec![Some(ApprovalDecision::Deny)]
    );
    assert!(hub.held("t9").is_empty());
}
