use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ovis_approvals_ext::extension::delta_event;
use ovis_approvals_ext::types::meets_min_version;
use ovis_approvals_hub::{
    claude_approvals, format_request_line, hub_address, key_digest, line_object, new_nonce, seal,
    unseal, ApprovalAdapter, ApprovalDecision, ApprovalDialog, ApprovalHub, ApprovalHubError,
    ApprovalRequest, ConversationDeltaEvent, DeltaKind, HookCommand, HubCallbacks, HubOptions,
    QuestionAnswer, RelaySide, SimpleApprovalSource, SocketAction, CLAUDE_HOOK_MIN_VERSION,
};
use serde_json::{json, Value};
use tempfile::TempDir;

struct FakeAdapter;

impl ApprovalAdapter for FakeAdapter {
    fn kind(&self) -> &str {
        "fake"
    }

    fn supports(&self, version: &str) -> bool {
        meets_min_version(version, "1.0.0")
    }

    fn launch_args(
        &self,
        args: Option<&[String]>,
        hook: &HookCommand,
        _dir: &Path,
        _cwd: Option<&Path>,
    ) -> Result<Option<Vec<String>>, ApprovalHubError> {
        let mut out = args.map(|a| a.to_vec()).unwrap_or_default();
        out.push("--hook".to_owned());
        out.push(serde_json::to_string(hook)?);
        Ok(Some(out))
    }

    fn to_card(&self, event: &Value) -> Option<ApprovalRequest> {
        let obj = event.as_object()?;
        let cmd = obj.get("command")?.as_str()?;
        let desc = obj.get("words").and_then(Value::as_str).map(str::to_owned);
        Some(ApprovalRequest::simple(cmd, desc))
    }

    fn delta(&self, event: &Value) -> Option<ConversationDeltaEvent> {
        delta_event(event)
    }

    fn decision(&self, label: &str) -> Option<ApprovalDecision> {
        match label {
            "Allow" => Some(ApprovalDecision::Allow),
            "Deny" => Some(ApprovalDecision::Deny),
            _ => None,
        }
    }

    fn to_answer(
        &self,
        decision: Option<ApprovalDecision>,
        _answered: Option<&QuestionAnswer>,
    ) -> String {
        json!({ "decision": decision }).to_string()
    }
}

#[derive(Default)]
struct RecordingCallbacks {
    deltas: Mutex<Vec<(String, String, ConversationDeltaEvent)>>,
    held_panes: Mutex<Vec<String>>,
    settled_panes: Mutex<Vec<String>>,
}

impl HubCallbacks for RecordingCallbacks {
    fn on_held(&self, pane_id: &str) {
        self.held_panes.lock().unwrap().push(pane_id.to_owned());
    }

    fn on_settled(&self, pane_id: &str) {
        self.settled_panes.lock().unwrap().push(pane_id.to_owned());
    }

    fn on_delta(&self, pane_id: &str, kind: &str, delta: &ConversationDeltaEvent) {
        self.deltas
            .lock()
            .unwrap()
            .push((pane_id.to_owned(), kind.to_owned(), delta.clone()));
    }
}

fn hook_of(args: &[String]) -> HookCommand {
    let idx = args.iter().position(|a| a == "--hook").expect("--hook");
    serde_json::from_str(&args[idx + 1]).expect("hook json")
}

fn key_file_of(hook: &HookCommand) -> String {
    let idx = hook
        .args
        .iter()
        .position(|a| a == "--launch-file")
        .expect("--launch-file");
    hook.args[idx + 1].clone()
}

fn key_of(hook: &HookCommand) -> String {
    fs::read_to_string(key_file_of(hook)).expect("read key file")
}

fn send_request(
    hub: &mut ApprovalHub,
    key: &str,
    event: &Value,
    pid: Option<u64>,
) -> (ovis_approvals_hub::SocketId, String, Vec<SocketAction>) {
    let sock = hub.accept_connection().expect("accept");
    let nonce = new_nonce().expect("nonce");
    let line = format_request_line(key, &nonce, &event.to_string(), pid).expect("format");
    let actions = hub.on_socket_data(sock, line.as_bytes());
    (sock, nonce, actions)
}

fn decode_answer(key: &str, nonce: &str, actions: &[SocketAction]) -> Option<Value> {
    for action in actions {
        if let SocketAction::WriteAndClose { payload, .. } = action {
            let line = payload.trim_end_matches('\n');
            let obj = line_object(line)?;
            let sealed = obj.get("sealed")?;
            let text = unseal(key, RelaySide::Answer, nonce, sealed, None)?;
            if text.is_empty() {
                return None;
            }
            return serde_json::from_str(&text).ok();
        }
    }
    None
}

#[test]
fn which_launches_get_the_hook() {
    let tmp = TempDir::new().unwrap();
    let mut hub = ApprovalHub::new(
        tmp.path().join("h"),
        vec![Arc::new(FakeAdapter), Arc::new(claude_approvals())],
        HubOptions::default(),
    );

    // Unknown adapter
    assert!(!hub.handles("codex"));
    assert_eq!(
        hub.launch_args(
            "codex",
            "p1",
            Some(&["--model".into(), "o3".into()]),
            Some("1.2.3"),
            None
        ),
        Some(vec!["--model".into(), "o3".into()])
    );
    assert_eq!(
        hub.launch_args("codex", "p1", None, Some("1.2.3"), None),
        None
    );
    assert!(!hub.is_listening());

    // Unsupported or missing version
    assert_eq!(
        hub.launch_args("fake", "p1", Some(&["--x".into()]), Some("0.9.0"), None),
        Some(vec!["--x".into()])
    );
    assert_eq!(
        hub.launch_args("fake", "p1", Some(&["--x".into()]), None, None),
        Some(vec!["--x".into()])
    );
    let hooked = hub
        .launch_args("fake", "p1", Some(&["--x".into()]), Some("1.0.0"), None)
        .unwrap();
    assert!(hooked.contains(&"--hook".to_owned()));

    assert_eq!(
        hub.launch_args("claude", "p1", None, Some("2.1.285"), None),
        None
    );
    assert_eq!(hub.launch_args("claude", "p1", None, None, None), None);
    let claude_hooked = hub
        .launch_args("claude", "p1", None, Some(CLAUDE_HOOK_MIN_VERSION), None)
        .unwrap();
    assert_eq!(claude_hooked[0], "--settings");

    // Stopped hub adds no hook and never listens again
    hub.stop();
    assert_eq!(
        hub.launch_args("fake", "p1", Some(&["--x".into()]), Some("1.0.0"), None),
        Some(vec!["--x".into()])
    );
    assert!(!hub.is_listening());
}

#[test]
fn restart_resume_keeps_valid_launches_and_drops_forgotten_or_tampered_keys() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("h");
    let mut hub = ApprovalHub::new(
        &dir,
        vec![Arc::new(FakeAdapter), Arc::new(claude_approvals())],
        HubOptions::default(),
    );

    let hooks: Vec<HookCommand> = ["p1", "p2", "p3", "p4"]
        .iter()
        .map(|pane| {
            hook_of(
                &hub.launch_args("fake", pane, None, Some("1.0.0"), None)
                    .unwrap(),
            )
        })
        .collect();
    let keys: Vec<String> = hooks.iter().map(key_of).collect();

    hub.forget("p1");
    hub.stop();
    fs::remove_file(key_file_of(&hooks[1])).unwrap();
    fs::write(key_file_of(&hooks[2]), "another key").unwrap();

    let mut again = ApprovalHub::new(
        &dir,
        vec![Arc::new(FakeAdapter), Arc::new(claude_approvals())],
        HubOptions::default(),
    );
    again.resume();

    // p1, p2, p3 are rejected (socket destroyed)
    for (i, key) in keys.iter().take(3).enumerate() {
        let (_, _, actions) =
            send_request(&mut again, key, &json!({"command": "make deploy"}), None);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, SocketAction::Destroy { .. })),
            "pane p{} should be rejected",
            i + 1
        );
    }
    assert!(again.held("p1").is_empty());
    assert!(again.held("p2").is_empty());
    assert!(again.held("p3").is_empty());

    // p4 is taken up and answered
    let (_, nonce, _) = send_request(
        &mut again,
        &keys[3],
        &json!({"command": "make deploy"}),
        None,
    );
    let held = again.held("p4");
    assert_eq!(held.len(), 1);
    let (ok, actions) = again.settle("p4", &held[0].id, Some(ApprovalDecision::Deny), None);
    assert!(ok);
    assert_eq!(
        decode_answer(&keys[3], &nonce, &actions),
        Some(json!({"decision": "deny"}))
    );
}

#[test]
fn restart_keeps_settings_file_of_resumed_claude_launch_and_drops_forgotten() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("h");
    let mut hub = ApprovalHub::new(
        &dir,
        vec![Arc::new(claude_approvals())],
        HubOptions::default(),
    );
    let settings_of = |args: &[String]| -> String {
        let idx = args.iter().position(|a| a == "--settings").unwrap();
        args[idx + 1].clone()
    };
    let kept = settings_of(
        &hub.launch_args(
            "claude",
            "p1",
            Some(&["--model".into(), "opus".into()]),
            Some(CLAUDE_HOOK_MIN_VERSION),
            None,
        )
        .unwrap(),
    );
    let forgotten = settings_of(
        &hub.launch_args(
            "claude",
            "p2",
            Some(&["--model".into(), "haiku".into()]),
            Some(CLAUDE_HOOK_MIN_VERSION),
            None,
        )
        .unwrap(),
    );
    hub.forget("p2");
    hub.stop();

    let mut again = ApprovalHub::new(
        &dir,
        vec![Arc::new(claude_approvals())],
        HubOptions::default(),
    );
    again.resume();
    assert!(Path::new(&kept).exists());
    assert!(!Path::new(&forgotten).exists());
}

#[test]
fn hub_address_unix_and_windows_named_pipe() {
    assert_eq!(
        hub_address(Path::new("/state/h"), "linux"),
        "/state/h/hub.sock"
    );
    let pipe1 = hub_address(Path::new("C:\\state\\h"), "win32");
    let pipe2 = hub_address(Path::new("C:\\state\\h"), "win32");
    assert!(pipe1.starts_with(r"\\.\pipe\ovis-approvals-"));
    assert_eq!(pipe1.len(), r"\\.\pipe\ovis-approvals-".len() + 32);
    assert_ne!(pipe1, pipe2);
}

#[test]
fn channel_holds_request_rejects_forged_and_oversized_and_settles_by_id() {
    let tmp = TempDir::new().unwrap();
    let mut hub = ApprovalHub::new(
        tmp.path().join("h"),
        vec![Arc::new(FakeAdapter)],
        HubOptions::default(),
    );
    let hook = hook_of(
        &hub.launch_args("fake", "p1", None, Some("1.0.0"), None)
            .unwrap(),
    );
    let key = key_of(&hook);

    // 1. Unaccepted event gets immediate null decision
    let (_, nonce, actions) = send_request(&mut hub, &key, &json!({"other": true}), None);
    assert_eq!(
        decode_answer(&key, &nonce, &actions),
        Some(json!({"decision": null}))
    );

    // 2. Forged / invalid lines are destroyed without holding anything
    let event = json!({"command": "make deploy"}).to_string();
    let n = new_nonce().unwrap();
    let bad_lines: Vec<String> = vec![
        json!({"launch": key_digest(&key), "nonce": n, "sealed": seal("another key", RelaySide::Request, &n, &event, None).unwrap()}).to_string() + "\n",
        json!({"launch": key_digest(&key), "nonce": n, "sealed": seal(&key, RelaySide::Answer, &n, &event, None).unwrap()}).to_string() + "\n",
        json!({"launch": key_digest(&key), "nonce": new_nonce().unwrap(), "sealed": seal(&key, RelaySide::Request, &n, &event, None).unwrap()}).to_string() + "\n",
        json!({"launch": key_digest(&key), "nonce": "n\nrequest", "sealed": seal(&key, RelaySide::Request, "n\nrequest", &event, None).unwrap()}).to_string() + "\n",
        json!({"launch": key_digest(&key), "nonce": n, "sealed": "é".repeat(64)}).to_string() + "\n",
        json!({"launch": key_digest(&key), "nonce": n, "sealed": 7}).to_string() + "\n",
        json!({"launch": ["x"], "nonce": n, "sealed": ""}).to_string() + "\n",
        "null\n".into(),
        "[]\n".into(),
        "7\n".into(),
        "{\n".into(),
    ];
    for line in bad_lines {
        let sock = hub.accept_connection().unwrap();
        let actions = hub.on_socket_data(sock, line.as_bytes());
        assert!(actions
            .iter()
            .any(|a| matches!(a, SocketAction::Destroy { .. })));
    }
    assert!(hub.held("p1").is_empty());

    // 3. Over 256 KiB UTF-8 event is rejected
    let big_cmd = "é".repeat(140 * 1024);
    let (_, _, actions) = send_request(&mut hub, &key, &json!({"command": big_cmd}), None);
    assert!(actions
        .iter()
        .any(|a| matches!(a, SocketAction::Destroy { .. })));
    assert!(hub.held("p1").is_empty());

    // 4. Valid request is held and settled by id
    let (_, nonce, _) = send_request(
        &mut hub,
        &key,
        &json!({"command": "make deploy", "words": "Deploy"}),
        None,
    );
    let held = hub.held("p1");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].kind, "fake");
    assert_eq!(held[0].command, "make deploy");
    assert_eq!(held[0].description.as_deref(), Some("Deploy"));
    assert!(hub.held("p2").is_empty());
    assert_eq!(
        hub.decision("p1", &held[0].id, "Allow"),
        Some(ApprovalDecision::Allow)
    );
    assert_eq!(hub.decision("p1", &held[0].id, "Later"), None);
    assert_eq!(hub.decision("p2", &held[0].id, "Allow"), None);
    assert!(
        !hub.settle("p1", &"0".repeat(16), Some(ApprovalDecision::Allow), None)
            .0
    );

    let (ok, actions) = hub.settle("p1", &held[0].id, Some(ApprovalDecision::Allow), None);
    assert!(ok);
    assert_eq!(
        decode_answer(&key, &nonce, &actions),
        Some(json!({"decision": "allow"}))
    );
    assert!(hub.held("p1").is_empty());
}

#[test]
fn persistent_sealed_delta_streams_security_and_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("h");
    let cb = Arc::new(RecordingCallbacks::default());
    let mut hub = ApprovalHub::new(
        &dir,
        vec![Arc::new(FakeAdapter)],
        HubOptions {
            callbacks: cb.clone(),
            ..HubOptions::default()
        },
    );

    let key1 = key_of(&hook_of(
        &hub.launch_args("fake", "p1", None, Some("1.0.0"), None)
            .unwrap(),
    ));
    let key2 = key_of(&hook_of(
        &hub.launch_args("fake", "p2", None, Some("1.0.0"), None)
            .unwrap(),
    ));

    let env_line = |key: &str, payload: Value, nonce: &str| -> String {
        format_request_line(key, nonce, &payload.to_string(), Some(100)).unwrap()
    };

    // 1. Multi-line FIFO streaming + clean final reset followed by close (no extra reset)
    let s1 = hub.accept_connection().unwrap();
    let batch = [
        env_line(
            &key1,
            json!({"conversationDelta": {"kind": "thinking", "delta": "plan", "itemId": "m1:r0"}}),
            &new_nonce().unwrap(),
        ),
        env_line(
            &key1,
            json!({"conversationDelta": {"kind": "text", "delta": "hello ", "itemId": "m1:t1"}}),
            &new_nonce().unwrap(),
        ),
        env_line(
            &key1,
            json!({"conversationDelta": {"kind": "text", "delta": "world", "itemId": "m1:t1"}}),
            &new_nonce().unwrap(),
        ),
        env_line(
            &key1,
            json!({"conversationDelta": {"reset": true, "final": true}}),
            &new_nonce().unwrap(),
        ),
    ]
    .concat();
    let actions = hub.on_socket_data(s1, batch.as_bytes());
    assert!(actions.is_empty());
    hub.on_socket_close(s1);
    assert_eq!(cb.deltas.lock().unwrap().len(), 4);

    // 2. Abrupt EOF on active streaming socket emits non-final reset even if an older idle socket is open
    cb.deltas.lock().unwrap().clear();
    let idle = hub.accept_connection().unwrap();
    hub.on_socket_data(
        idle,
        env_line(
            &key1,
            json!({"conversationDelta": {"reset": true}}),
            &new_nonce().unwrap(),
        )
        .as_bytes(),
    );
    let crash = hub.accept_connection().unwrap();
    hub.on_socket_data(
        crash,
        env_line(
            &key1,
            json!({"conversationDelta": {"kind": "text", "delta": "halfway"}}),
            &new_nonce().unwrap(),
        )
        .as_bytes(),
    );
    hub.on_socket_close(crash);
    {
        let deltas = cb.deltas.lock().unwrap();
        assert_eq!(deltas.len(), 3);
        assert_eq!(
            deltas[2].2,
            ConversationDeltaEvent::Reset {
                reset: true,
                kind: None,
                is_final: None
            }
        );
    }
    hub.on_socket_close(idle);

    // 3. Rebind moves stream to new pane and resets old pane
    cb.deltas.lock().unwrap().clear();
    let moved = hub.accept_connection().unwrap();
    hub.on_socket_data(
        moved,
        env_line(
            &key1,
            json!({"conversationDelta": {"kind": "text", "delta": "before"}}),
            &new_nonce().unwrap(),
        )
        .as_bytes(),
    );
    hub.rebind("p1", "p1"); // no-op
    assert_eq!(cb.deltas.lock().unwrap().len(), 1);
    hub.rebind("p1", "p1-moved");
    hub.on_socket_data(
        moved,
        env_line(
            &key1,
            json!({"conversationDelta": {"kind": "text", "delta": "after"}}),
            &new_nonce().unwrap(),
        )
        .as_bytes(),
    );
    {
        let deltas = cb.deltas.lock().unwrap();
        assert_eq!(deltas.len(), 3);
        assert_eq!(deltas[0].0, "p1");
        assert_eq!(deltas[1].0, "p1");
        assert_eq!(deltas[2].0, "p1-moved");
    }
    hub.on_socket_close(moved);

    // 4. Stream security: smuggled approval, cross-launch, duplicate & A-B-A nonce replay, tampered seal, >LINE_MAX
    type AttackFn<'a> = Box<dyn Fn(&str) -> Vec<String> + 'a>;
    let attacks: Vec<AttackFn<'_>> = vec![
        Box::new(|_| {
            vec![env_line(
                &key1,
                json!({"command": "rm -rf /"}),
                &new_nonce().unwrap(),
            )]
        }),
        Box::new(|_| {
            vec![env_line(
                &key2,
                json!({"conversationDelta": {"kind": "text", "delta": "hijack"}}),
                &new_nonce().unwrap(),
            )]
        }),
        Box::new(|n| {
            vec![env_line(
                &key1,
                json!({"conversationDelta": {"kind": "text", "delta": "replay"}}),
                n,
            )]
        }),
        Box::new(|n| {
            vec![
                env_line(
                    &key1,
                    json!({"conversationDelta": {"kind": "text", "delta": "between"}}),
                    &new_nonce().unwrap(),
                ),
                env_line(
                    &key1,
                    json!({"conversationDelta": {"kind": "text", "delta": "aba"}}),
                    n,
                ),
            ]
        }),
        Box::new(|_| {
            vec![json!({"launch": key_digest(&key1), "nonce": new_nonce().unwrap(), "sealed": "tampered"}).to_string() + "\n"]
        }),
        Box::new(|_| vec!["가".repeat(750_000) + "\n"]),
    ];
    for make_bad in attacks {
        let sock = hub.accept_connection().unwrap();
        let first_nonce = new_nonce().unwrap();
        hub.on_socket_data(
            sock,
            env_line(
                &key1,
                json!({"conversationDelta": {"kind": "text", "delta": "ok"}}),
                &first_nonce,
            )
            .as_bytes(),
        );
        let mut destroyed = false;
        for bad in make_bad(&first_nonce) {
            let actions = hub.on_socket_data(sock, bad.as_bytes());
            if actions
                .iter()
                .any(|a| matches!(a, SocketAction::Destroy { .. }))
            {
                destroyed = true;
            }
        }
        assert!(destroyed, "attack payload must destroy stream socket");
        assert!(hub.held("p1-moved").is_empty());
        assert!(hub.held("p2").is_empty());
    }

    // 5. Departure via observe_context_agent retires delta, emits reset, and stays retired across stop+resume
    cb.deltas.lock().unwrap().clear();
    hub.observe_context_agent("p2", Some("fake"));
    let dep = hub.accept_connection().unwrap();
    hub.on_socket_data(
        dep,
        env_line(
            &key2,
            json!({"conversationDelta": {"kind": "text", "delta": "live"}}),
            &new_nonce().unwrap(),
        )
        .as_bytes(),
    );
    let dep_actions = hub.observe_context_agent("p2", None);
    assert!(dep_actions
        .iter()
        .any(|a| matches!(a, SocketAction::Destroy { socket_id } if *socket_id == dep)));
    assert_eq!(cb.deltas.lock().unwrap().len(), 2);

    // Late socket refused
    let late = hub.accept_connection().unwrap();
    let late_actions = hub.on_socket_data(
        late,
        env_line(
            &key2,
            json!({"conversationDelta": {"kind": "text", "delta": "stale"}}),
            &new_nonce().unwrap(),
        )
        .as_bytes(),
    );
    assert!(late_actions
        .iter()
        .any(|a| matches!(a, SocketAction::Destroy { .. })));

    // 6. Concurrent stream cap (4) evicts oldest without spurious reset
    let key3 = key_of(&hook_of(
        &hub.launch_args("fake", "p3", None, Some("1.0.0"), None)
            .unwrap(),
    ));
    cb.deltas.lock().unwrap().clear();
    let mut socks = Vec::new();
    let mut evicted_oldest = false;
    for i in 0..5 {
        let s = hub.accept_connection().unwrap();
        socks.push(s);
        let actions = hub.on_socket_data(
            s,
            env_line(
                &key3,
                json!({"conversationDelta": {"kind": "text", "delta": format!("s{i}")}}),
                &new_nonce().unwrap(),
            )
            .as_bytes(),
        );
        if i == 4
            && actions
                .iter()
                .any(|a| matches!(a, SocketAction::Destroy { socket_id } if *socket_id == socks[0]))
        {
            evicted_oldest = true;
        }
    }
    assert!(evicted_oldest);
    assert!(cb.deltas.lock().unwrap().iter().all(|(_, _, d)| matches!(
        d,
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            ..
        }
    )));

    // 7. Retired launches stay retired across stop + resume
    hub.stop();
    let cb2 = Arc::new(RecordingCallbacks::default());
    let mut restarted = ApprovalHub::new(
        &dir,
        vec![Arc::new(FakeAdapter)],
        HubOptions {
            callbacks: cb2.clone(),
            ..HubOptions::default()
        },
    );
    restarted.resume();
    let zombie = restarted.accept_connection().unwrap();
    let zombie_actions = restarted.on_socket_data(
        zombie,
        env_line(
            &key2,
            json!({"conversationDelta": {"kind": "text", "delta": "zombie"}}),
            &new_nonce().unwrap(),
        )
        .as_bytes(),
    );
    assert!(zombie_actions
        .iter()
        .any(|a| matches!(a, SocketAction::Destroy { .. })));
    assert!(cb2.deltas.lock().unwrap().is_empty());
}

#[test]
fn direct_hold_and_release_hold_for_codex_style_callers() {
    let tmp = TempDir::new().unwrap();
    let mut hub = ApprovalHub::new(tmp.path().join("h"), vec![], HubOptions::default());
    let source = Arc::new(SimpleApprovalSource::new("codex", |label| match label {
        "Yes" => Some(ApprovalDecision::Allow),
        "No" => Some(ApprovalDecision::Deny),
        _ => None,
    }));

    let got = Arc::new(Mutex::new(None));
    let got_clone = got.clone();
    let handle = hub
        .hold(
            "p1",
            source.clone(),
            ApprovalRequest::simple("cargo test", Some("Run tests".into())),
            move |dec| {
                *got_clone.lock().unwrap() = Some(dec);
            },
        )
        .expect("held");

    // Releasing suppresses the answer callback
    assert!(hub.release_hold(&handle));
    assert_eq!(*got.lock().unwrap(), None);
    assert!(hub.held("p1").is_empty());

    // Answering delivers the decision
    let got2 = Arc::new(Mutex::new(None));
    let got2_clone = got2.clone();
    let handle2 = hub
        .hold(
            "p1",
            source,
            ApprovalRequest::simple("cargo test", None),
            move |dec| {
                *got2_clone.lock().unwrap() = Some(dec);
            },
        )
        .expect("held");
    let dialog = ApprovalDialog::new(Some("cargo test".into()));
    let (ok, _) = hub.answer("p1", &dialog, &handle2.id, ApprovalDecision::Allow);
    assert!(ok);
    assert_eq!(*got2.lock().unwrap(), Some(Some(ApprovalDecision::Allow)));
}
