use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use ovis_approvals_codex::{
    ChangeSettingsOutcome, CodexCallbacks, CodexConnection, CodexServers, CodexServersOptions,
    ConversationsOutcome, ModelChangeTarget, PaneModelVia, PlanOutcome, StartTurnOutcome,
    SteerOutcome, TurnEnd, UserInputAnswer, DONE_MS,
};
use ovis_approvals_hub::{
    ApprovalDecision, ApprovalHub, ConversationDeltaEvent, DeltaKind, HubCallbacks, HubOptions,
    ManualClock, TurnEvent,
};
use serde_json::{json, Value};

#[derive(Default)]
struct TestCallbacks {
    status_changes: Mutex<Vec<String>>,
    deltas: Mutex<Vec<(String, ConversationDeltaEvent)>>,
    outside_versions: Mutex<Vec<String>>,
}

impl CodexCallbacks for TestCallbacks {
    fn on_status_changed(&self, pane_id: &str) {
        self.status_changes
            .lock()
            .expect("lock")
            .push(pane_id.to_owned());
    }
    fn on_delta(&self, pane_id: &str, event: &ConversationDeltaEvent) {
        self.deltas
            .lock()
            .expect("lock")
            .push((pane_id.to_owned(), event.clone()));
    }
    fn on_outside_version(&self, version: &str, _message: &str) {
        self.outside_versions
            .lock()
            .expect("lock")
            .push(version.to_owned());
    }
}

#[derive(Default)]
struct TestHubCallbacks {
    failures: Mutex<Vec<Option<String>>>,
    held_count: Mutex<usize>,
    settled_count: Mutex<usize>,
}

impl HubCallbacks for TestHubCallbacks {
    fn on_held(&self, _pane_id: &str) {
        *self.held_count.lock().expect("lock") += 1;
    }
    fn on_settled(&self, _pane_id: &str) {
        *self.settled_count.lock().expect("lock") += 1;
    }
    fn on_turn(&self, _pane_id: &str, _kind: &str, event: &TurnEvent) {
        if let TurnEvent::Ended {
            prompt,
            failed: Some(true),
            ..
        } = event
        {
            self.failures.lock().expect("lock").push(prompt.clone());
        }
    }
}

struct MockCodexServer {
    version: String,
    loaded: Vec<String>,
    threads: HashMap<String, Value>,
    resume_errors: HashSet<String>,
    resumed: HashMap<String, Value>,
    received: Vec<Value>,
}

impl MockCodexServer {
    fn new(version: &str, loaded: Vec<&str>) -> Self {
        Self {
            version: version.to_owned(),
            loaded: loaded.into_iter().map(str::to_owned).collect(),
            threads: HashMap::new(),
            resume_errors: HashSet::new(),
            resumed: HashMap::new(),
            received: Vec::new(),
        }
    }

    fn pump(&mut self, conn: &mut CodexConnection, hub: &mut ApprovalHub) {
        loop {
            let outbound = conn.take_outbound();
            if outbound.is_empty() {
                break;
            }
            for msg in outbound {
                self.received.push(msg.clone());
                let method = msg.get("method").and_then(Value::as_str);
                let id = msg.get("id").cloned();
                let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                let Some(id_val) = id else { continue };
                match method {
                    Some("initialize") => {
                        let resp = json!({
                            "id": id_val,
                            "result": { "userAgent": format!("ovis/{} (Ubuntu; x86_64)", self.version) }
                        });
                        conn.receive(&resp.to_string(), hub);
                    }
                    Some("thread/loaded/list") => {
                        let resp = json!({
                            "id": id_val,
                            "result": { "data": self.loaded, "nextCursor": Value::Null }
                        });
                        conn.receive(&resp.to_string(), hub);
                    }
                    Some("thread/read") => {
                        let tid = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                        let resp = match self.threads.get(tid) {
                            Some(val) => json!({ "id": id_val, "result": val }),
                            None => json!({
                                "id": id_val,
                                "error": { "code": -32600, "message": "thread not loaded" }
                            }),
                        };
                        conn.receive(&resp.to_string(), hub);
                    }
                    Some("thread/resume") => {
                        let tid = params.get("threadId").and_then(Value::as_str).unwrap_or("");
                        let resp = if self.resume_errors.remove(tid) {
                            json!({
                                "id": id_val,
                                "error": { "code": -32600, "message": "no rollout found" }
                            })
                        } else {
                            let res = self.resumed.get(tid).cloned().unwrap_or_else(|| json!({}));
                            json!({ "id": id_val, "result": res })
                        };
                        conn.receive(&resp.to_string(), hub);
                    }
                    _ => {}
                }
            }
        }
    }

    fn send(&self, conn: &mut CodexConnection, hub: &mut ApprovalHub, msg: &Value) {
        conn.receive(&msg.to_string(), hub);
    }

    fn last_rpc_id(&self, method: &str) -> Option<u64> {
        self.received
            .iter()
            .rev()
            .find(|m| m.get("method").and_then(Value::as_str) == Some(method))
            .and_then(|m| m.get("id"))
            .and_then(Value::as_u64)
    }
}

fn setup(
    version: &str,
    loaded: Vec<&str>,
) -> (
    tempfile::TempDir,
    ApprovalHub,
    Arc<TestHubCallbacks>,
    CodexConnection,
    Arc<TestCallbacks>,
    Arc<ManualClock>,
    MockCodexServer,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let hub_cb = Arc::new(TestHubCallbacks::default());
    let mut hub = ApprovalHub::new(
        dir.path().join("h"),
        vec![],
        HubOptions {
            callbacks: hub_cb.clone(),
            ..HubOptions::default()
        },
    );
    let cb = Arc::new(TestCallbacks::default());
    let clock = Arc::new(ManualClock::new(1_000));
    let mut conn = CodexConnection::new(
        "/tmp/codex.sock",
        "w1:p1",
        Arc::new(Mutex::new(Vec::new())),
        cb.clone(),
        clock.clone(),
    );
    let mut mock = MockCodexServer::new(version, loaded);
    conn.on_open();
    mock.pump(&mut conn, &mut hub);
    (dir, hub, hub_cb, conn, cb, clock, mock)
}

fn start_running(
    mock: &mut MockCodexServer,
    conn: &mut CodexConnection,
    hub: &mut ApprovalHub,
    tid: &str,
) {
    mock.send(
        conn,
        hub,
        &json!({ "method": "thread/started", "params": { "thread": { "id": tid, "parentThreadId": null, "ephemeral": false } } }),
    );
    mock.send(
        conn,
        hub,
        &json!({ "method": "thread/status/changed", "params": { "threadId": tid, "status": { "type": "active", "activeFlags": [] } } }),
    );
    mock.pump(conn, hub);
}

#[test]
fn unsupported_server_version_closes_immediately() {
    let (_dir, _hub, _hub_cb, conn, cb, _clock, mock) = setup("0.175.0", vec![]);
    assert!(conn.is_closed());
    assert!(!conn.is_ready());
    let methods: Vec<&str> = mock
        .received
        .iter()
        .filter_map(|m| m.get("method").and_then(Value::as_str))
        .collect();
    assert_eq!(methods, vec!["initialize"]);
    assert_eq!(
        *cb.outside_versions.lock().expect("lock"),
        vec!["0.175.0".to_owned()]
    );
}

#[test]
fn subscribe_retries_after_refusal_and_never_duplicates() {
    let (_dir, mut hub, _hub_cb, mut conn, _cb, _clock, mut mock) = setup("0.171.0", vec![]);
    mock.resume_errors.insert("t1".to_owned());
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "thread/status/changed", "params": { "threadId": "t1", "status": { "type": "active" } } }),
    );
    mock.pump(&mut conn, &mut hub);
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "thread/status/changed", "params": { "threadId": "t1", "status": { "type": "active" } } }),
    );
    mock.pump(&mut conn, &mut hub);
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "thread/status/changed", "params": { "threadId": "t1", "status": { "type": "active" } } }),
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "thread/status/changed", "params": { "threadId": "t2", "status": { "type": "active" } } }),
    );
    mock.pump(&mut conn, &mut hub);

    let resumed_tids: Vec<&str> = mock
        .received
        .iter()
        .filter(|m| m.get("method").and_then(Value::as_str) == Some("thread/resume"))
        .filter_map(|m| {
            m.get("params")
                .and_then(|p| p.get("threadId"))
                .and_then(Value::as_str)
        })
        .collect();
    assert_eq!(resumed_tids, vec!["t1", "t1", "t2"]);
}

#[test]
fn approval_hold_settle_resolved_and_close() {
    let (_dir, mut hub, _hub_cb, mut conn, _cb, _clock, mut mock) = setup("0.171.0", vec![]);
    start_running(&mut mock, &mut conn, &mut hub, "t1");

    // 1. Allow -> accept
    let req1 = json!({
        "id": 10,
        "method": "item/commandExecution/requestApproval",
        "params": { "command": "/bin/bash -lc 'ls -la'", "cwd": "/home/user/work" }
    });
    mock.send(&mut conn, &mut hub, &req1);
    let held = hub.held("w1:p1");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].command, "ls -la");
    let (ok, _) = hub.settle("w1:p1", &held[0].id, Some(ApprovalDecision::Allow), None);
    assert!(ok);
    let out = conn.take_outbound();
    assert_eq!(
        out,
        vec![json!({ "id": 10, "result": { "decision": "accept" } })]
    );

    // 2. Deny -> cancel
    let req2 = json!({
        "id": 11,
        "method": "item/commandExecution/requestApproval",
        "params": { "command": "/bin/bash -lc 'rm -rf x'" }
    });
    mock.send(&mut conn, &mut hub, &req2);
    let card2 = hub.held("w1:p1")[0].id.clone();
    hub.settle("w1:p1", &card2, Some(ApprovalDecision::Deny), None);
    assert_eq!(
        conn.take_outbound(),
        vec![json!({ "id": 11, "result": { "decision": "cancel" } })]
    );

    // 3. serverRequest/resolved releases without sending answer
    let req3 = json!({
        "id": 12,
        "method": "item/commandExecution/requestApproval",
        "params": { "command": "/bin/bash -lc 'echo hi'" }
    });
    mock.send(&mut conn, &mut hub, &req3);
    assert_eq!(hub.held("w1:p1").len(), 1);
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "serverRequest/resolved", "params": { "threadId": "t1", "requestId": 12 } }),
    );
    assert!(hub.held("w1:p1").is_empty());
    assert!(conn.take_outbound().is_empty());

    // 4. Connection close releases remaining held cards without sending answers
    let req4 = json!({
        "id": 13,
        "method": "item/commandExecution/requestApproval",
        "params": { "command": "/bin/bash -lc 'pwd'" }
    });
    mock.send(&mut conn, &mut hub, &req4);
    assert_eq!(hub.held("w1:p1").len(), 1);
    conn.close(&mut hub);
    assert!(hub.held("w1:p1").is_empty());
    assert!(conn.take_outbound().is_empty());
}

#[test]
fn turn_ends_failures_subagents_and_thread_switch() {
    let (_dir, mut hub, hub_cb, mut conn, _cb, _clock, mut mock) = setup("0.171.0", vec![]);
    start_running(&mut mock, &mut conn, &mut hub, "t1");
    assert_eq!(conn.turn_end(), Some(TurnEnd::Running));

    // Start turn u1; retryable / wrong-thread / wrong-turn errors ignored
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "turn/started", "params": { "threadId": "t1", "turn": { "id": "u1", "rootTurnId": "u1" } } }),
    );
    // Subagent turn under u1 does not hijack main thread
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "turn/started", "params": { "threadId": "s1", "turn": { "id": "v1", "rootTurnId": "u1" } } }),
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "turn/completed", "params": { "threadId": "s1", "turn": { "id": "v1", "status": "completed" } } }),
    );
    assert_eq!(conn.turn_end(), Some(TurnEnd::Running));
    assert_eq!(conn.status().expect("status").thread_id, "t1");

    // Terminal error + failed turn/completed reports failure once
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "error", "params": { "threadId": "t1", "turnId": "u1", "willRetry": true, "error": { "message": "retry" } } }),
    );
    assert!(hub_cb.failures.lock().expect("lock").is_empty());
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "error", "params": { "threadId": "t1", "turnId": "u1", "willRetry": false, "error": { "message": "Usage limit" } } }),
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "turn/completed", "params": { "threadId": "t1", "turn": { "id": "u1", "status": "failed" } } }),
    );
    assert_eq!(conn.turn_end(), Some(TurnEnd::Failed));
    assert_eq!(
        *hub_cb.failures.lock().expect("lock"),
        vec![Some("u1".to_owned())]
    );

    // Reroute + token usage + thread switch clears state
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "turn/started", "params": { "threadId": "t1", "turn": { "id": "u2" } } }),
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "model/rerouted", "params": { "threadId": "t1", "turnId": "u2", "toModel": "m-safe" } }),
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "thread/tokenUsage/updated", "params": { "threadId": "t1", "tokenUsage": { "last": { "totalTokens": 500 }, "modelContextWindow": 1000 } } }),
    );
    let st = conn.status().expect("status");
    assert_eq!(st.model.as_deref(), Some("m-safe"));
    assert_eq!(st.context.as_ref().map(|c| c.used), Some(500.0));

    // Switch to t2 clears old thread state
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "thread/started", "params": { "thread": { "id": "t2", "parentThreadId": null, "ephemeral": false } } }),
    );
    assert_eq!(conn.turn_end(), None);
    let st2 = conn.status().expect("status t2");
    assert_eq!(st2.thread_id, "t2");
    assert_eq!(st2.model, None);
    assert_eq!(st2.context, None);
}

#[test]
fn plan_model_state_change_settings_and_steer_workflows() {
    let (_dir, mut hub, _hub_cb, mut conn, _cb, _clock, mut mock) = setup("0.171.0", vec!["t1"]);
    mock.threads.insert(
        "t1".to_owned(),
        json!({ "thread": { "id": "t1", "model": "gpt-5.5", "reasoningEffort": "medium" } }),
    );
    start_running(&mut mock, &mut conn, &mut hub, "t1");
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "thread/settings/updated", "params": { "threadId": "t1", "threadSettings": { "model": "gpt-6.2-astra", "effort": "low" } } }),
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "thread/status/changed", "params": { "threadId": "t1", "status": { "type": "idle" } } }),
    );

    // /plan workflow with live model switch and config effort override
    let plan_op = conn.begin_plan("t1", || true);
    mock.pump(&mut conn, &mut hub);
    let modes_id = mock
        .last_rpc_id("collaborationMode/list")
        .expect("modes id");
    let config_id = mock.last_rpc_id("config/read").expect("config id");
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "thread/settings/updated", "params": { "threadId": "t1", "threadSettings": { "model": "gpt-6.2-sol" } } }),
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "id": modes_id, "result": { "data": [{ "mode": "plan", "reasoning_effort": "medium" }] } }),
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "id": config_id, "result": { "config": { "plan_mode_reasoning_effort": "high" } } }),
    );
    mock.pump(&mut conn, &mut hub);
    let update_id = mock
        .last_rpc_id("thread/settings/update")
        .expect("update id");
    let update_msg = mock
        .received
        .iter()
        .find(|m| m.get("id").and_then(Value::as_u64) == Some(update_id))
        .expect("update msg");
    assert_eq!(
        update_msg["params"],
        json!({
            "threadId": "t1",
            "collaborationMode": {
                "mode": "plan",
                "settings": {
                    "model": "gpt-6.2-sol",
                    "reasoning_effort": "high",
                    "developer_instructions": null
                }
            }
        })
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "id": update_id, "result": {} }),
    );
    assert_eq!(conn.take_plan_outcome(plan_op), Some(PlanOutcome::Applied));

    // model_state caches model/list
    let ms_op = conn.begin_model_state();
    mock.pump(&mut conn, &mut hub);
    let ml_id = mock.last_rpc_id("model/list").expect("model/list");
    mock.send(
        &mut conn,
        &mut hub,
        &json!({
            "id": ml_id,
            "result": {
                "data": [
                    {
                        "id": "gpt-5.5",
                        "model": "gpt-5.5",
                        "displayName": "GPT-5.5",
                        "hidden": false,
                        "defaultReasoningEffort": "medium",
                        "supportedReasoningEfforts": [
                            { "reasoningEffort": "low", "description": "" },
                            { "reasoningEffort": "medium", "description": "" }
                        ]
                    },
                    { "id": "hidden-m", "model": "hidden-m", "displayName": "Hidden", "hidden": true }
                ],
                "nextCursor": null
            }
        }),
    );
    let state = conn
        .take_model_state_outcome(ms_op)
        .expect("resolved")
        .expect("state");
    assert_eq!(state.via, PaneModelVia::Codex);
    assert_eq!(state.models.len(), 1);
    assert_eq!(state.current.model.as_deref(), Some("gpt-5.5"));
    assert_eq!(state.current.effort.as_deref(), Some("medium"));

    // change_settings applied + refused
    let cs_op = conn.begin_change_settings(
        "t1",
        ModelChangeTarget::Effort {
            effort: "low".to_owned(),
        },
    );
    mock.pump(&mut conn, &mut hub);
    let cs_upd = mock.last_rpc_id("thread/settings/update").expect("cs upd");
    mock.send(&mut conn, &mut hub, &json!({ "id": cs_upd, "result": {} }));
    mock.pump(&mut conn, &mut hub);
    assert_eq!(
        conn.take_change_settings_outcome(cs_op),
        Some(ChangeSettingsOutcome::Applied)
    );

    let cs_bad = conn.begin_change_settings(
        "t1",
        ModelChangeTarget::Effort {
            effort: "bogus".to_owned(),
        },
    );
    mock.pump(&mut conn, &mut hub);
    let cs_bad_id = mock.last_rpc_id("thread/settings/update").expect("cs bad");
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "id": cs_bad_id, "error": { "code": -32600, "message": "bad" } }),
    );
    assert_eq!(
        conn.take_change_settings_outcome(cs_bad),
        Some(ChangeSettingsOutcome::Refused)
    );

    // steer workflow
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "turn/started", "params": { "threadId": "t1", "turn": { "id": "turn-1" } } }),
    );
    assert!(conn.can_steer("t1"));
    let steer_op = conn.begin_steer("t1", "follow up", "cid-1", || {});
    mock.pump(&mut conn, &mut hub);
    let steer_rpc = mock.last_rpc_id("turn/steer").expect("steer rpc");
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "id": steer_rpc, "result": { "turnId": "turn-1" } }),
    );
    assert_eq!(
        conn.take_steer_outcome(steer_op),
        Some(SteerOutcome::Accepted)
    );
}

#[test]
fn start_turn_conversations_questions_and_deltas() {
    let (_dir, mut hub, _hub_cb, mut conn, cb, clock, mut mock) = setup("0.171.0", vec!["t1"]);
    mock.threads.insert(
        "t1".to_owned(),
        json!({ "thread": { "id": "t1", "path": "/tmp/rollout.jsonl", "status": { "type": "idle" } } }),
    );
    start_running(&mut mock, &mut conn, &mut hub, "t1");
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "thread/status/changed", "params": { "threadId": "t1", "status": { "type": "idle" } } }),
    );

    // start_turn + wait resolution on turn/completed
    let op = conn.begin_start_turn("t1", "hello", "cid-1", || true, None);
    mock.pump(&mut conn, &mut hub);
    let ts_id = mock.last_rpc_id("turn/start").expect("turn/start");
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "id": ts_id, "result": { "turn": { "id": "u-new" } } }),
    );
    let wait_id = match conn.take_start_turn_outcome(op) {
        Some(StartTurnOutcome::Started { wait_id }) => wait_id,
        other => panic!("unexpected start_turn outcome: {other:?}"),
    };
    assert_eq!(conn.turn_wait_status(wait_id), None);
    // Delta streaming
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "item/agentMessage/delta", "params": { "threadId": "t1", "delta": "hi ", "itemId": "m1" } }),
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "item/reasoning/textDelta", "params": { "threadId": "t1", "delta": "think", "itemId": "r1" } }),
    );
    mock.send(
        &mut conn,
        &mut hub,
        &json!({ "method": "turn/completed", "params": { "threadId": "t1", "turn": { "id": "u-new", "status": "completed" } } }),
    );
    assert_eq!(conn.turn_wait_status(wait_id), Some(true));
    assert!(cb.deltas.lock().expect("lock").iter().any(|(_, ev)| {
        matches!(ev, ConversationDeltaEvent::Delta { kind: DeltaKind::Text, delta, .. } if delta == "hi ")
    }));
    assert!(cb.deltas.lock().expect("lock").iter().any(|(_, ev)| {
        matches!(ev, ConversationDeltaEvent::Delta { kind: DeltaKind::Thinking, delta, .. } if delta == "think")
    }));

    // Conversations coalescing
    let c1 = conn.begin_conversations();
    let c2 = conn.begin_conversations();
    mock.pump(&mut conn, &mut hub);
    let o1 = conn.take_conversations_outcome(c1);
    let o2 = conn.take_conversations_outcome(c2);
    assert_eq!(o1, o2);
    match o1 {
        Some(ConversationsOutcome::Threads { threads }) => {
            assert_eq!(threads.len(), 1);
            assert_eq!(threads[0].thread_id, "t1");
            assert_eq!(threads[0].path.as_deref(), Some("/tmp/rollout.jsonl"));
            assert!(!threads[0].running);
        }
        other => panic!("unexpected conversations: {other:?}"),
    }

    // Questions & answered TTL via CodexServers + ManualClock
    let dir2 = tempfile::tempdir().expect("tempdir2");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir2.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod dir2");
    }
    let mut servers = CodexServers::new(CodexServersOptions {
        tmp: Some(dir2.path().to_path_buf()),
        clock: clock.clone(),
        ..CodexServersOptions::default()
    });
    let _prog = servers
        .launch("p2", Some(&[]), Some("0.171.0"), &mut hub)
        .expect("launch p2");
    assert!(servers.attach_connection("p2"));
    let mut mock2 = MockCodexServer::new("0.171.0", vec!["t1"]);
    {
        let c = servers.connection_mut("p2").expect("conn");
        mock2.pump(c, &mut hub);
        start_running(&mut mock2, c, &mut hub, "t1");
        mock2.send(
            c,
            &mut hub,
            &json!({
                "id": 77,
                "method": "item/tool/requestUserInput",
                "params": {
                    "threadId": "t1",
                    "turnId": "u1",
                    "itemId": "i1",
                    "questions": [{
                        "id": "size",
                        "header": "Size",
                        "question": "Pick a size",
                        "isOther": true,
                        "isSecret": false,
                        "options": [{ "label": "Small", "description": "S" }]
                    }]
                }
            }),
        );
    }
    assert_eq!(servers.questions("p2").len(), 1);
    assert!(!servers.waits_on_none("p2"));
    let mut ans = IndexMap::new();
    ans.insert(
        "size".to_owned(),
        UserInputAnswer {
            answers: vec!["Small".to_owned()],
        },
    );
    assert!(servers.answer_question("p2", "77", &ans));
    assert!(servers.questions("p2").is_empty());
    assert!(servers.waits_on_none("p2"));
    assert_eq!(servers.answered("p2").len(), 1);
    clock.advance(DONE_MS);
    assert!(servers.answered("p2").is_empty());
}
