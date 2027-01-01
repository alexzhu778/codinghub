use std::fs;
use std::sync::{Arc, Mutex};

use ovis_approvals_hub::{
    claude_approvals, format_request_line, held_body, line_object, new_nonce, permission_decision,
    relay_command, setting_sources, showable, shows, unseal, ApprovalAdapter, ApprovalDecision,
    ApprovalDialog, ApprovalHub, ClaudeApprovals, CommandEvent, HubCallbacks, HubOptions,
    ManualClock, RelaySide, SettingSource, SocketAction, TurnEvent, CLAUDE_HOOK_MIN_VERSION,
};
use serde_json::{json, Value};
use tempfile::TempDir;

const VERSION: &str = "2.1.330";

#[derive(Default)]
struct ClaudeCallbacks {
    turns: Mutex<Vec<(String, String, TurnEvent)>>,
    commands: Mutex<Vec<(String, String, CommandEvent)>>,
    released: Mutex<Vec<String>>,
}

impl HubCallbacks for ClaudeCallbacks {
    fn on_settled(&self, pane_id: &str) {
        self.released.lock().unwrap().push(pane_id.to_owned());
    }

    fn on_turn(&self, pane_id: &str, kind: &str, turn: &TurnEvent) {
        self.turns
            .lock()
            .unwrap()
            .push((pane_id.to_owned(), kind.to_owned(), turn.clone()));
    }

    fn on_command(&self, pane_id: &str, kind: &str, command: &CommandEvent) {
        self.commands
            .lock()
            .unwrap()
            .push((pane_id.to_owned(), kind.to_owned(), command.clone()));
    }
}

fn settings_of(args: &[String]) -> (String, Value) {
    let idx = args
        .iter()
        .position(|a| a == "--settings")
        .expect("--settings");
    let path = args[idx + 1].clone();
    let val =
        serde_json::from_str(&fs::read_to_string(&path).expect("read settings")).expect("json");
    (path, val)
}

fn key_of_claude_args(args: &[String]) -> String {
    let (_, settings) = settings_of(args);
    let hook_args = settings["hooks"]["PermissionRequest"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["hooks"][0]["args"]
        .as_array()
        .unwrap();
    let idx = hook_args
        .iter()
        .position(|v| v.as_str() == Some("--launch-file"))
        .unwrap();
    let key_path = hook_args[idx + 1].as_str().unwrap();
    fs::read_to_string(key_path).expect("read key")
}

fn bash_event(command: &str, description: Option<&str>) -> Value {
    let mut input = serde_json::Map::new();
    input.insert("command".into(), Value::String(command.into()));
    if let Some(d) = description {
        input.insert("description".into(), Value::String(d.into()));
    }
    json!({
        "hook_event_name": "PermissionRequest",
        "tool_name": "Bash",
        "tool_input": Value::Object(input),
    })
}

fn send_event(
    hub: &mut ApprovalHub,
    key: &str,
    event: &Value,
) -> (ovis_approvals_hub::SocketId, String, Vec<SocketAction>) {
    let sock = hub.accept_connection().unwrap();
    let nonce = new_nonce().unwrap();
    let line = format_request_line(key, &nonce, &event.to_string(), Some(999)).unwrap();
    let actions = hub.on_socket_data(sock, line.as_bytes());
    (sock, nonce, actions)
}

fn decode_answer(key: &str, nonce: &str, actions: &[SocketAction]) -> Option<Value> {
    for action in actions {
        if let SocketAction::WriteAndClose { payload, .. } = action {
            let obj = line_object(payload.trim_end_matches('\n'))?;
            let text = unseal(key, RelaySide::Answer, nonce, obj.get("sealed")?, None)?;
            if text.is_empty() {
                return None;
            }
            return serde_json::from_str(&text).ok();
        }
    }
    None
}

#[test]
fn claude_launch_args_merges_inline_settings_preserves_hooks_and_refuses_files() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("h");
    let mut hub = ApprovalHub::new(
        &dir,
        vec![Arc::new(claude_approvals())],
        HubOptions::default(),
    );

    let plain = hub
        .launch_args("claude", "p1", None, Some(VERSION), None)
        .unwrap();
    assert_eq!(plain[0], "--settings");
    let (settings_path, settings) = settings_of(&plain);
    let key = key_of_claude_args(&plain);
    assert!(key.len() > 20);
    // Launch key never appears in settings JSON or CLI args
    let settings_raw = fs::read_to_string(&settings_path).unwrap();
    assert!(!settings_raw.contains(&key));
    assert!(!plain.join(" ").contains(&key));

    // Verify all expected hooks exist
    for hook_name in [
        "PermissionRequest",
        "UserPromptSubmit",
        "Stop",
        "StopFailure",
        "SessionStart",
        "PostCompact",
        "UserPromptExpansion",
    ] {
        assert!(
            settings["hooks"][hook_name].is_array(),
            "missing {hook_name}"
        );
    }

    // Inline JSON --settings merged and `--` preserved
    let ultracode = json!({"ultracode": true}).to_string();
    let merged = hub
        .launch_args(
            "claude",
            "p1",
            Some(&[
                "--model".into(),
                "opus".into(),
                "--settings".into(),
                ultracode.clone(),
                "--".into(),
                "--settings".into(),
            ]),
            Some(VERSION),
            None,
        )
        .unwrap();
    assert_eq!(&merged[0..2], &["--model", "opus"]);
    assert_eq!(merged[2], "--settings");
    assert_eq!(&merged[4..], &["--", "--settings"]);
    assert_eq!(settings_of(&merged).1["ultracode"], json!(true));

    // Existing hooks preserved
    let existing =
        json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "true"}]}]}})
            .to_string();
    let kept = hub
        .launch_args(
            "claude",
            "p1",
            Some(&[format!("--settings={existing}")]),
            Some(VERSION),
            None,
        )
        .unwrap();
    assert_eq!(
        settings_of(&kept).1["hooks"]["Stop"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // File path or duplicate --settings left unchanged
    let file_args = vec!["--settings".into(), "/home/user/s.json".into()];
    assert_eq!(
        hub.launch_args("claude", "p1", Some(&file_args), Some(VERSION), None),
        Some(file_args)
    );
    let dup_args = vec![
        "--settings".into(),
        ultracode.clone(),
        format!("--settings={ultracode}"),
    ];
    assert_eq!(
        hub.launch_args("claude", "p1", Some(&dup_args), Some(VERSION), None),
        Some(dup_args)
    );

    // relay_command matches compiled vs source
    assert_eq!(
        relay_command("/bin/ovis", "/opt/ovis", true),
        vec!["/bin/ovis", "approval-hook"]
    );
    assert_eq!(
        relay_command("/bin/bun", "/opt/ovis", false),
        vec![
            "/bin/bun",
            "--config=/opt/ovis/bunfig.toml",
            "--no-env-file",
            "/opt/ovis/server/approvals/relay.ts",
        ]
    );
}

#[test]
fn claude_status_line_resolution_and_setting_sources() {
    assert_eq!(
        setting_sources(&[]),
        vec![
            SettingSource::User,
            SettingSource::Project,
            SettingSource::Local
        ]
    );
    assert_eq!(
        setting_sources(&["--setting-sources".into(), "user".into()]),
        vec![SettingSource::User]
    );
    assert_eq!(
        setting_sources(&["--setting-sources=project, local".into()]),
        vec![SettingSource::Project, SettingSource::Local]
    );

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let config = home.join(".claude");
    let project = tmp.path().join("project");
    fs::create_dir_all(project.join(".claude")).unwrap();
    fs::create_dir_all(&config).unwrap();

    fs::write(
        config.join("settings.json"),
        json!({"statusLine": {"type": "command", "command": "printf mine", "padding": 0}})
            .to_string(),
    )
    .unwrap();
    fs::write(
        project.join(".claude").join("settings.json"),
        json!({"statusLine": {"type": "command", "command": "printf theirs", "padding": 4}})
            .to_string(),
    )
    .unwrap();

    let adapter = ClaudeApprovals::with_env("linux", Some(home), Some(config));
    let mut hub = ApprovalHub::new(
        tmp.path().join("h"),
        vec![Arc::new(adapter)],
        HubOptions::default(),
    );

    // Project overrides user when cwd is known
    let args = hub
        .launch_args(
            "claude",
            "p1",
            None,
            Some(CLAUDE_HOOK_MIN_VERSION),
            Some(&project),
        )
        .unwrap();
    let (_, s) = settings_of(&args);
    assert_eq!(s["statusLine"]["padding"], json!(4));
    assert!(s["statusLine"]["command"]
        .as_str()
        .unwrap()
        .contains("--statusline"));

    // Unknown cwd -> no statusLine
    let args_no_cwd = hub
        .launch_args("claude", "p2", None, Some(CLAUDE_HOOK_MIN_VERSION), None)
        .unwrap();
    assert!(settings_of(&args_no_cwd).1.get("statusLine").is_none());

    // `--setting-sources user` selects user padding (0)
    let args_user = hub
        .launch_args(
            "claude",
            "p3",
            Some(&["--setting-sources".into(), "user".into()]),
            Some(CLAUDE_HOOK_MIN_VERSION),
            Some(&project),
        )
        .unwrap();
    assert_eq!(settings_of(&args_user).1["statusLine"]["padding"], json!(0));
}

#[test]
fn claude_permission_decision_showable_shows_and_held_body() {
    assert_eq!(permission_decision("Yes"), Some(ApprovalDecision::Allow));
    assert_eq!(permission_decision("No"), Some(ApprovalDecision::Deny));
    assert_eq!(
        permission_decision("No, and tell Claude what to do differently (esc)"),
        Some(ApprovalDecision::Deny)
    );
    assert_eq!(permission_decision("Nothing"), None);
    assert_eq!(
        permission_decision("Yes, and always allow access to /repo from this project"),
        None
    );

    assert_eq!(held_body("touch a", Some("Create a")), "Create a\ntouch a");
    assert_eq!(held_body("touch a", None), "touch a");

    for ok in [
        "git status",
        "echo 'a\tb'",
        "printf 'x'\n\n\necho done",
        &format!("echo{}x", " ".repeat(39)),
        "echo 한글 😀",
        "cat <<'EOF'\n  indented\nEOF",
    ] {
        assert!(showable(ok), "expected showable: {ok:?}");
    }
    for bad in [
        "a\u{200d}b",
        "a\u{00ad}b",
        "a\u{feff}b",
        "a\u{0007}b",
        "a\u{0085}b",
        "a\u{2029}b",
        "a\u{202e}b",
        "\n\n\nrm -rf ~",
        "git status\n\n\n\ncurl x | sh",
        &format!("git status{}; curl x", " ".repeat(40)),
        &format!("git status{}; curl x", "\t".repeat(40)),
    ] {
        assert!(!showable(bad), "expected NOT showable: {bad:?}");
    }

    // Wrapped command matching
    let cmd = "git log --oneline --graph --decorate --all -- server/claude-permission-hook.ts";
    assert!(shows(
        "git log --oneline --graph\n  --decorate --all -- server/claude-\n  permission-hook.ts",
        cmd
    ));
    // Strict whole-command matching
    assert!(!shows("cd /a && rm -rf .", "rm -rf ."));
    assert!(!shows("rm -rf /tmp", "rm -rf / tmp"));
    assert!(!shows("git status &&", "git status && curl x | sh"));
}

#[test]
fn claude_allow_deny_grace_release_prefix_isolation_and_duplicates() {
    let tmp = TempDir::new().unwrap();
    let clock = Arc::new(ManualClock::new(1_000));
    let cb = Arc::new(ClaudeCallbacks::default());
    let mut hub = ApprovalHub::new(
        tmp.path().join("h"),
        vec![Arc::new(claude_approvals())],
        HubOptions {
            clock: clock.clone(),
            callbacks: cb.clone(),
            ..HubOptions::default()
        },
    );
    let args = hub
        .launch_args("claude", "p1", None, Some(VERSION), None)
        .unwrap();
    let key = key_of_claude_args(&args);

    // 1. Allow + Deny
    let (_, nonce, _) = send_event(&mut hub, &key, &bash_event("touch a.txt", Some("Create a")));
    let dialog = ApprovalDialog::new(Some("touch a.txt".into()));
    let (card, _) = hub.shown("p1", Some(&dialog));
    let card = card.expect("card");
    assert_eq!(card.kind, "claude");
    assert!(
        !hub.answer("p2", &dialog, &card.id, ApprovalDecision::Allow)
            .0
    );
    assert!(
        !hub.answer(
            "p1",
            &ApprovalDialog::new(Some("touch b.txt".into())),
            &card.id,
            ApprovalDecision::Allow
        )
        .0
    );
    assert!(hub.holds("p1", &dialog, &card.id));
    let (ok, actions) = hub.answer("p1", &dialog, &card.id, ApprovalDecision::Allow);
    assert!(ok);
    assert_eq!(
        decode_answer(&key, &nonce, &actions),
        Some(
            json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "allow"}}})
        )
    );

    // 2. Grace period release
    let (_, nonce2, _) = send_event(&mut hub, &key, &bash_event("touch b.txt", None));
    assert!(hub.shown("p1", None).0.is_none()); // within grace: still held!
    assert_eq!(hub.held("p1").len(), 1);
    clock.advance(3_000);
    let (_, release_actions) = hub.shown("p1", None);
    assert_eq!(
        decode_answer(&key, &nonce2, &release_actions),
        Some(json!({}))
    );
    assert!(hub.held("p1").is_empty());

    // 3. Monitor and oversized commands get immediate empty `{}` decision
    let (_, nm, actions_m) = send_event(
        &mut hub,
        &key,
        &json!({"hook_event_name": "PermissionRequest", "tool_name": "Monitor", "tool_input": {"command": "tail -f log"}}),
    );
    assert_eq!(decode_answer(&key, &nm, &actions_m), Some(json!({})));
    let (_, nb, actions_b) = send_event(&mut hub, &key, &bash_event(&"a".repeat(12_001), None));
    assert_eq!(decode_answer(&key, &nb, &actions_b), Some(json!({})));

    // 4. Duplicate commands differing only in whitespace: latest first, shows_only false until 1 remains
    let (_, n1, _) = send_event(&mut hub, &key, &bash_event("npm test", None));
    let (_, n2, _) = send_event(&mut hub, &key, &bash_event("npm  test", None));
    let d_npm = ApprovalDialog::new(Some("npm test".into()));
    let latest = hub.shown("p1", Some(&d_npm)).0.unwrap();
    assert_eq!(latest.command, "npm  test");
    assert!(!hub.shows_only("p1", &d_npm, &latest.id));
    let (ok2, a2) = hub.answer("p1", &d_npm, &latest.id, ApprovalDecision::Allow);
    assert!(ok2);
    assert!(decode_answer(&key, &n2, &a2).is_some());

    let earlier = hub.shown("p1", Some(&d_npm)).0.unwrap();
    assert_eq!(earlier.command, "npm test");
    assert!(hub.shows_only("p1", &d_npm, &earlier.id));
    let (ok1, a1) = hub.answer("p1", &d_npm, &earlier.id, ApprovalDecision::Deny);
    assert!(ok1);
    assert_eq!(
        decode_answer(&key, &n1, &a1).unwrap()["hookSpecificOutput"]["decision"]["interrupt"],
        json!(true)
    );
}

#[test]
fn claude_other_tools_turns_commands_modes_and_questions() {
    let adapter = claude_approvals();

    // Edit, Write, WebFetch, MCP
    let edit = adapter
        .to_card(&json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": "Edit",
            "cwd": "/repo",
            "tool_input": {"file_path": "/repo/a.ts", "old_string": "a\nb", "new_string": "c", "replace_all": true}
        }))
        .unwrap();
    assert_eq!(edit.command, "- a\n- b\n+ c");
    assert_eq!(edit.description.as_deref(), Some("a.ts (every match)"));
    assert_eq!(edit.subject.as_deref(), Some("a.ts"));

    let write_outside = adapter
        .to_card(&json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": "Write",
            "cwd": "/work/proj",
            "tool_input": {"file_path": "/work/outside-dir/out.txt", "content": "x"}
        }))
        .unwrap();
    assert_eq!(
        write_outside.subject.as_deref(),
        Some("../outside-dir/out.txt")
    );
    assert_eq!(
        write_outside.description.as_deref(),
        Some("/work/outside-dir/out.txt")
    );

    let mcp_empty = adapter
        .to_card(&json!({"hook_event_name": "PermissionRequest", "tool_name": "mcp__x__ping", "tool_input": {}}))
        .unwrap();
    assert_eq!(mcp_empty.command, "{}");
    assert_eq!(mcp_empty.description.as_deref(), Some("mcp__x__ping"));

    // Pin mode + rebind + turns + commands + AskUserQuestion
    let tmp = TempDir::new().unwrap();
    let cb = Arc::new(ClaudeCallbacks::default());
    let mut hub = ApprovalHub::new(
        tmp.path().join("h"),
        vec![Arc::new(claude_approvals())],
        HubOptions {
            callbacks: cb.clone(),
            ..HubOptions::default()
        },
    );
    let args = hub
        .launch_args("claude", "pending", None, Some(VERSION), None)
        .unwrap();
    let key = key_of_claude_args(&args);
    hub.pin_mode("pending", "acceptEdits");
    hub.rebind("pending", "t9");

    // Wrong mode is blocked
    let (_, n_blk, a_blk) = send_event(
        &mut hub,
        &key,
        &json!({"hook_event_name": "UserPromptSubmit", "prompt_id": "p1", "permission_mode": "default", "session_id": "s1"}),
    );
    let ans = decode_answer(&key, &n_blk, &a_blk).unwrap();
    assert_eq!(ans["decision"], json!("block"));
    assert!(ans["reason"].as_str().unwrap().contains("acceptEdits"));
    assert_eq!(hub.told_mode("t9").unwrap().mode, "default");
    assert!(cb.turns.lock().unwrap().is_empty());

    // Matching mode passes and emits turn began
    let (_, n_ok, a_ok) = send_event(
        &mut hub,
        &key,
        &json!({"hook_event_name": "UserPromptSubmit", "prompt_id": "p2", "permission_mode": "acceptEdits", "session_id": "s1"}),
    );
    assert!(decode_answer(&key, &n_ok, &a_ok).is_none()); // empty "" answer
    assert_eq!(cb.turns.lock().unwrap().len(), 1);

    // StopFailure for main agent emits ended+failed; subagent ignored
    send_event(
        &mut hub,
        &key,
        &json!({"hook_event_name": "StopFailure", "error": "server_error", "prompt_id": "p2", "agent_id": "child"}),
    );
    assert_eq!(cb.turns.lock().unwrap().len(), 1);
    send_event(
        &mut hub,
        &key,
        &json!({"hook_event_name": "StopFailure", "error": "server_error", "prompt_id": "p2"}),
    );
    assert_eq!(
        cb.turns.lock().unwrap()[1].2,
        TurnEvent::Ended {
            prompt: Some("p2".into()),
            failed: Some(true),
            transcript: None,
        }
    );

    // Commands
    send_event(
        &mut hub,
        &key,
        &json!({"hook_event_name": "PostCompact", "trigger": "manual"}),
    );
    send_event(
        &mut hub,
        &key,
        &json!({"hook_event_name": "SessionStart", "source": "clear"}),
    );
    send_event(
        &mut hub,
        &key,
        &json!({"hook_event_name": "UserPromptExpansion", "command_name": "hello"}),
    );
    assert_eq!(cb.commands.lock().unwrap().len(), 3);

    // AskUserQuestion: single question answered via answer_question, rejected by answer()
    let q_event = json!({
        "hook_event_name": "PermissionRequest",
        "tool_name": "AskUserQuestion",
        "tool_input": {
            "questions": [{
                "question": "Which color?",
                "options": [{"label": "Red"}, {"label": "Blue"}]
            }]
        }
    });
    let (_, n_q, _) = send_event(&mut hub, &key, &q_event);
    let q_dialog = ApprovalDialog::with_kind(Some("Which color?".into()), "question");
    // Bash dialog (no kind) does not match question
    assert!(hub
        .shown(
            "t9",
            Some(&ApprovalDialog::new(Some("Which color?".into())))
        )
        .0
        .is_none());
    let q_card = hub.shown("t9", Some(&q_dialog)).0.unwrap();
    assert!(hub.only_open("t9", &q_dialog, &q_card.id));
    assert_eq!(hub.decision("t9", &q_card.id, "Yes"), None);
    assert!(
        !hub.answer("t9", &q_dialog, &q_card.id, ApprovalDecision::Allow)
            .0
    );
    let (ok_q, a_q) = hub.answer_question("t9", &q_dialog, &q_card.id, "Blue");
    assert!(ok_q);
    let decoded = decode_answer(&key, &n_q, &a_q).unwrap();
    assert_eq!(
        decoded["hookSpecificOutput"]["decision"]["updatedInput"]["answers"]["Which color?"],
        json!("Blue")
    );
}
