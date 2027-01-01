//! 1:1 port of Ovis `server/acp/client.test.ts` (all 15 original tests, 100% deterministic in-memory)
//! plus 9-engine pruning and error-type coverage.

use std::collections::HashMap;

use ovis_core_connections::acp::{
    AcpOption, AcpStatus, AcpToolCall, AcpTurn, AnswerOutcome, BACKOFF_MS, KeeperClient,
    KeeperClientOptions, KeeperLiveness, KeeperTransport, PromptInput, has_question_forms,
};
use ovis_core_connections::clock::ManualClock;
use ovis_core_connections::engines::{SUPPORTED_ENGINES, is_supported_engine};
use ovis_core_connections::error::AcpError;
use serde_json::{Value, json};

#[derive(Default)]
struct MemoryTransport {
    next_conn_id: u64,
    connected_paths: Vec<String>,
    writes: Vec<(u64, String)>,
    ended: Vec<u64>,
    destroyed: Vec<u64>,
}

impl KeeperTransport for MemoryTransport {
    fn connect(&mut self, socket_path: &str) -> Result<u64, AcpError> {
        self.next_conn_id += 1;
        self.connected_paths.push(socket_path.to_owned());
        Ok(self.next_conn_id)
    }

    fn write_line(&mut self, conn_id: u64, line: &str) -> Result<(), AcpError> {
        self.writes.push((conn_id, line.to_owned()));
        Ok(())
    }

    fn end(&mut self, conn_id: u64) {
        self.ended.push(conn_id);
    }

    fn destroy(&mut self, conn_id: u64) {
        self.destroyed.push(conn_id);
    }
}

struct FakeLiveness {
    running: bool,
}

impl FakeLiveness {
    fn new(running: bool) -> Self {
        Self { running }
    }
}

impl KeeperLiveness for FakeLiveness {
    fn is_keeper_running(&self, _root: &str) -> bool {
        self.running
    }
}

/// Deterministic in-memory keeper & scripted-agent simulator for the 10 scripted-keeper tests.
struct InMemoryKeeper {
    archive: Vec<String>,
    seq: u64,
    next_client_num: u64,
    next_agent_req: u64,
    session: String,
    agent_stdin_closed: bool,
    pending_permission: Option<(String, u64, u64, String)>, // (keeper_id, origin_client, origin_req_id, session_id)
    resolved_permissions: HashMap<String, String>,
}

impl InMemoryKeeper {
    fn new(session: &str) -> Self {
        let mut k = Self {
            archive: Vec::new(),
            seq: 0,
            next_client_num: 0,
            next_agent_req: 0,
            session: session.to_owned(),
            agent_stdin_closed: false,
            pending_permission: None,
            resolved_permissions: HashMap::new(),
        };
        k.push_row(
            "keeper",
            None,
            &json!({ "method": "_keeper/session", "params": { "sessionId": session } }),
        );
        k
    }

    fn push_row(&mut self, dir: &str, client: Option<u64>, body: &Value) -> String {
        self.seq += 1;
        let mut obj = json!({
            "seq": self.seq,
            "dir": dir,
            "raw": serde_json::to_string(body).unwrap(),
        });
        if let Some(c) = client {
            obj["client"] = json!(c);
        }
        let line = format!("{}\n", serde_json::to_string(&obj).unwrap());
        self.archive.push(line.clone());
        line
    }

    fn attach_client(
        &mut self,
        client: &mut KeeperClient<MemoryTransport, FakeLiveness>,
        clock: &ManualClock,
    ) -> (u64, u64) {
        let conn_id = client.active_conn().unwrap();
        client.on_connect(conn_id).unwrap();
        // Parse replay from the client's first write on conn_id
        let replay_from = client
            .transport()
            .writes
            .iter()
            .rev()
            .find(|(c, _)| *c == conn_id)
            .and_then(|(_, line)| serde_json::from_str::<Value>(line).ok())
            .and_then(|v| v["replay"].as_u64())
            .unwrap_or(1);

        self.next_client_num += 1;
        let client_num = self.next_client_num;
        let mut payload = String::new();
        for (idx, line) in self.archive.iter().enumerate() {
            let row_seq = (idx + 1) as u64;
            if row_seq >= replay_from {
                payload.push_str(line);
            }
        }
        payload.push_str(&format!(
            "{}\n",
            json!({ "through": self.seq, "client": client_num })
        ));
        client.on_data(conn_id, &payload, clock);
        (conn_id, client_num)
    }

    fn process_client_writes(
        &mut self,
        client_num: u64,
        conn_id: u64,
        client: &mut KeeperClient<MemoryTransport, FakeLiveness>,
        other: Option<(&mut KeeperClient<MemoryTransport, FakeLiveness>, u64)>,
        clock: &ManualClock,
    ) {
        let writes: Vec<String> = client
            .transport_mut()
            .writes
            .drain(..)
            .filter(|(c, _)| *c == conn_id)
            .map(|(_, l)| l)
            .collect();
        let mut broadcast = String::new();

        for line in writes {
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if msg.get("replay").is_some() {
                continue;
            }
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                if method == "session/prompt" {
                    let req_id = msg["id"].as_u64().unwrap();
                    let text = msg["params"]["prompt"][0]["text"].as_str().unwrap_or("");
                    if self.agent_stdin_closed {
                        broadcast.push_str(&self.push_row(
                            "to-client",
                            Some(client_num),
                            &json!({
                                "id": req_id,
                                "error": { "code": -32000, "message": "could not write to agent stdin" }
                            }),
                        ));
                        continue;
                    }
                    let keeper_prompt_id = format!("p-{}", self.seq + 1);
                    broadcast.push_str(&self.push_row(
                        "keeper",
                        None,
                        &json!({
                            "method": "_keeper/delivered",
                            "params": { "client": client_num, "id": req_id }
                        }),
                    ));
                    broadcast.push_str(&self.push_row(
                        "to-agent",
                        None,
                        &json!({
                            "id": keeper_prompt_id,
                            "method": "session/prompt",
                            "params": { "sessionId": self.session, "prompt": msg["params"]["prompt"] }
                        }),
                    ));

                    if text.starts_with("echo ") {
                        let reply = format!("echo bytes={}", text.len());
                        broadcast.push_str(&self.push_row(
                            "from-agent",
                            None,
                            &json!({
                                "method": "session/update",
                                "params": {
                                    "sessionId": self.session,
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": reply }
                                    }
                                }
                            }),
                        ));
                        broadcast.push_str(&self.push_row(
                            "from-agent",
                            None,
                            &json!({ "id": keeper_prompt_id, "result": { "stopReason": "end_turn" } }),
                        ));
                        broadcast.push_str(&self.push_row(
                            "to-client",
                            Some(client_num),
                            &json!({ "id": req_id, "result": { "stopReason": "end_turn" } }),
                        ));
                    } else if text == "end-and-close-input" {
                        self.agent_stdin_closed = true;
                        broadcast.push_str(&self.push_row(
                            "from-agent",
                            None,
                            &json!({ "id": keeper_prompt_id, "result": { "stopReason": "end_turn" } }),
                        ));
                        broadcast.push_str(&self.push_row(
                            "to-client",
                            Some(client_num),
                            &json!({ "id": req_id, "result": { "stopReason": "end_turn" } }),
                        ));
                    } else if text == "ask" {
                        self.next_agent_req += 1;
                        let perm_id = format!("agent-{}", self.next_agent_req);
                        broadcast.push_str(&self.push_row(
                            "from-agent",
                            None,
                            &json!({
                                "id": perm_id,
                                "method": "session/request_permission",
                                "params": {
                                    "sessionId": self.session,
                                    "toolCall": {
                                        "title": "touch x",
                                        "kind": "execute",
                                        "rawInput": { "command": "touch x" }
                                    },
                                    "options": [
                                        { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                                        { "optionId": "reject", "name": "Reject", "kind": "reject_once" }
                                    ]
                                }
                            }),
                        ));
                        self.pending_permission =
                            Some((perm_id, client_num, req_id, keeper_prompt_id));
                    } else if text == "quit" {
                        broadcast.push_str(&self.push_row(
                            "from-agent",
                            None,
                            &json!({
                                "method": "session/update",
                                "params": {
                                    "sessionId": self.session,
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": "bye" }
                                    }
                                }
                            }),
                        ));
                        broadcast.push_str(&self.push_row(
                            "keeper",
                            None,
                            &json!({ "method": "_keeper/agent_exit", "params": {} }),
                        ));
                    }
                }
            } else if let Some(perm_id) = msg.get("id").and_then(Value::as_str) {
                let option_id = msg["result"]["outcome"]["optionId"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                let by = format!("client-{client_num}");
                if let Some((pending_id, origin_client, origin_req_id, keeper_prompt_id)) =
                    self.pending_permission.take()
                {
                    if pending_id == perm_id {
                        self.resolved_permissions
                            .insert(perm_id.to_owned(), by.clone());
                        broadcast.push_str(&self.push_row(
                            "keeper",
                            None,
                            &json!({
                                "method": "_keeper/resolved",
                                "params": { "id": perm_id, "by": by, "optionId": option_id }
                            }),
                        ));
                        broadcast.push_str(&self.push_row(
                            "from-agent",
                            None,
                            &json!({
                                "method": "session/update",
                                "params": {
                                    "sessionId": self.session,
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": format!("answered {option_id}") }
                                    }
                                }
                            }),
                        ));
                        broadcast.push_str(&self.push_row(
                            "from-agent",
                            None,
                            &json!({ "id": keeper_prompt_id, "result": { "stopReason": "end_turn" } }),
                        ));
                        broadcast.push_str(&self.push_row(
                            "to-client",
                            Some(origin_client),
                            &json!({ "id": origin_req_id, "result": { "stopReason": "end_turn" } }),
                        ));
                    } else {
                        self.pending_permission =
                            Some((pending_id, origin_client, origin_req_id, keeper_prompt_id));
                    }
                }
            }
        }

        if !broadcast.is_empty() {
            client.on_data(conn_id, &broadcast, clock);
            if let Some((other_client, other_conn)) = other {
                other_client.on_data(other_conn, &broadcast, clock);
            }
        }
    }
}

// Original test 1: "a disconnected caller can cancel its keeper-readiness wait before replay"
#[test]
fn test_01_disconnected_caller_can_cancel_ready_wait_before_replay() {
    let mut client = KeeperClient::new(
        "",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let ready = client.start_ready();
    assert_eq!(client.poll_ready(ready), None);
    client.cancel_ready(ready);
    assert_eq!(client.poll_ready(ready), Some(Err(AcpError::Disconnected)));
    client.close();
}

// Original test 2: "reserves an answer while replay is pending, without waiting for the watermark twice"
#[test]
fn test_02_reserves_answer_while_replay_pending() {
    let clock = ManualClock::new(1_000);
    let mut client = KeeperClient::new(
        "",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let conn = client.active_conn().unwrap();
    let raw = serde_json::to_string(&json!({
        "id": "example",
        "method": "session/request_permission",
        "params": {
            "sessionId": "s",
            "options": [{ "optionId": "dismiss", "name": "Dismiss", "kind": "reject_once" }]
        }
    }))
    .unwrap();
    let lines = format!(
        "{}\n{}\n",
        json!({ "seq": 1, "dir": "keeper", "raw": serde_json::to_string(&json!({ "method": "_keeper/session", "params": { "sessionId": "s" } })).unwrap() }),
        json!({ "seq": 2, "dir": "from-agent", "raw": raw })
    );
    client.on_data(conn, &lines, &clock);

    let first = client.start_answer("example", "dismiss", &clock);
    let duplicate = client.start_answer("example", "dismiss", &clock);
    assert_eq!(client.poll_answer(duplicate), Some(AnswerOutcome::Lost));
    assert_eq!(client.poll_answer(first), None);

    client.close();
    assert_eq!(client.poll_answer(first), Some(AnswerOutcome::Gone));
}

// Original test 3: "fills in a permission request's tool call from what the agent announced for it, as Kiro names only a title"
#[test]
fn test_03_fills_in_permission_request_tool_call_from_announcement() {
    let clock = ManualClock::new(1_000);
    let mut client = KeeperClient::new(
        "",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let conn = client.active_conn().unwrap();
    let mut seq = 0u64;
    let mut send_row =
        |client: &mut KeeperClient<MemoryTransport, FakeLiveness>, dir: &str, body: Value| {
            seq += 1;
            let line = format!(
                "{}\n",
                json!({ "seq": seq, "dir": dir, "raw": serde_json::to_string(&body).unwrap() })
            );
            client.on_data(conn, &line, &clock);
        };

    send_row(
        &mut client,
        "keeper",
        json!({ "method": "_keeper/session", "params": { "sessionId": "s" } }),
    );
    let raw_input = json!({ "path": "/work/w1.txt", "text": "x" });
    send_row(
        &mut client,
        "from-agent",
        json!({
            "method": "session/update",
            "params": {
                "sessionId": "s",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-1",
                    "title": "Write File",
                    "kind": "edit",
                    "status": "in_progress",
                    "rawInput": raw_input
                }
            }
        }),
    );
    send_row(
        &mut client,
        "from-agent",
        json!({
            "method": "session/update",
            "params": {
                "sessionId": "s",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-2",
                    "title": "Other",
                    "kind": "execute",
                    "rawInput": { "command": "ls" }
                }
            }
        }),
    );
    send_row(
        &mut client,
        "from-agent",
        json!({
            "id": "ask-1",
            "method": "session/request_permission",
            "params": {
                "sessionId": "s",
                "toolCall": { "toolCallId": "call-1", "status": "pending", "title": "Write File" },
                "options": [
                    { "optionId": "accept", "name": "Allow", "kind": "allow_once" },
                    { "optionId": "reject", "name": "Deny", "kind": "reject_once" }
                ]
            }
        }),
    );
    send_row(
        &mut client,
        "from-agent",
        json!({
            "id": "ask-2",
            "method": "session/request_permission",
            "params": {
                "sessionId": "s",
                "toolCall": { "toolCallId": "call-2", "title": "Other", "kind": "read", "rawInput": { "command": "pwd" } },
                "options": [{ "optionId": "reject", "name": "Deny", "kind": "reject_once" }]
            }
        }),
    );

    let tool_calls: Vec<AcpToolCall> = client.pending().into_iter().map(|a| a.tool_call).collect();
    assert_eq!(
        tool_calls,
        vec![
            AcpToolCall {
                title: Some("Write File".to_owned()),
                kind: Some("edit".to_owned()),
                raw_input,
                content: Value::Null,
            },
            AcpToolCall {
                title: Some("Other".to_owned()),
                kind: Some("read".to_owned()),
                raw_input: json!({ "command": "pwd" }),
                content: Value::Null,
            },
        ]
    );

    // Next session does not inherit previous session's tool_calls
    send_row(
        &mut client,
        "keeper",
        json!({ "method": "_keeper/session", "params": { "sessionId": "t" } }),
    );
    send_row(
        &mut client,
        "from-agent",
        json!({
            "id": "ask-3",
            "method": "session/request_permission",
            "params": {
                "sessionId": "t",
                "toolCall": { "toolCallId": "call-1", "title": "Write File" },
                "options": [{ "optionId": "reject", "name": "Deny", "kind": "reject_once" }]
            }
        }),
    );
    assert_eq!(
        client
            .pending()
            .into_iter()
            .map(|a| a.tool_call)
            .collect::<Vec<_>>(),
        vec![AcpToolCall {
            title: Some("Write File".to_owned()),
            kind: None,
            raw_input: Value::Null,
            content: Value::Null,
        }]
    );
    client.close();
}

// Original test 4: "ignores a question arriving after the client closes"
#[test]
fn test_04_ignores_question_arriving_after_close() {
    let clock = ManualClock::new(1_000);
    let mut client = KeeperClient::new(
        "",
        KeeperClientOptions {
            question_harness: Some("claude".to_owned()),
        },
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let conn = client.active_conn().unwrap();
    client.on_data(
        conn,
        &format!(
            "{}\n",
            json!({ "seq": 1, "dir": "keeper", "raw": serde_json::to_string(&json!({ "method": "_keeper/session", "params": { "sessionId": "s" } })).unwrap() })
        ),
        &clock,
    );
    client.close();
    let raw = serde_json::to_string(&json!({
        "id": "late-question",
        "method": "elicitation/create",
        "params": { "sessionId": "s", "message": "What color?" }
    }))
    .unwrap();
    client.on_data(
        conn,
        &format!("{}\n", json!({ "seq": 2, "dir": "from-agent", "raw": raw })),
        &clock,
    );
    assert_eq!(client.current_question(&clock), None);
}

// Original test 5: "captures the replacement session's opening selection but does not refresh it for the same session"
#[test]
fn test_05_captures_replacement_session_opening_selection() {
    let clock = ManualClock::new(1_000);
    let mut client = KeeperClient::new(
        "",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let conn = client.active_conn().unwrap();
    let mut seq = 0u64;
    let mut note = |client: &mut KeeperClient<MemoryTransport, FakeLiveness>,
                    method: &str,
                    params: Value| {
        seq += 1;
        let line = format!(
            "{}\n",
            json!({ "seq": seq, "dir": "keeper", "raw": serde_json::to_string(&json!({ "method": method, "params": params })).unwrap() })
        );
        client.on_data(conn, &line, &clock);
    };

    note(
        &mut client,
        "_keeper/selections",
        json!({ "mode": "agent", "allowAll": false }),
    );
    note(
        &mut client,
        "_keeper/session",
        json!({ "sessionId": "first" }),
    );
    let init1 = client.initial_permissions().unwrap();
    assert_eq!(init1.mode.as_deref(), Some("agent"));
    assert_eq!(init1.allow_all, Some(false));

    note(
        &mut client,
        "_keeper/selections",
        json!({ "mode": "read-only", "allowAll": true }),
    );
    note(
        &mut client,
        "_keeper/session",
        json!({ "sessionId": "replacement" }),
    );
    note(
        &mut client,
        "_keeper/selections",
        json!({ "mode": "read-only", "allowAll": false }),
    );
    note(
        &mut client,
        "_keeper/session",
        json!({ "sessionId": "replacement" }),
    );

    let init2 = client.initial_permissions().unwrap();
    assert_eq!(init2.mode.as_deref(), Some("read-only"));
    assert_eq!(init2.allow_all, Some(true));
    client.close();
}

// Original test 6: "names its process before its socket appears, so a client refused by a socket not listening yet waits for it"
#[test]
fn test_06_client_refused_while_keeper_alive_retries_with_backoff() {
    let clock = ManualClock::new(0);
    let mut client = KeeperClient::new(
        "/tmp/fake-keeper",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let conn1 = client.active_conn().unwrap();
    // Socket refused before connect while keeper is alive -> schedules reconnect, does NOT set keeper_gone
    client.on_close(conn1, &clock);
    assert!(!client.keeper_gone);
    assert_eq!(client.active_conn(), None);

    clock.advance(BACKOFF_MS[0] - 1);
    client.tick(&clock).unwrap();
    assert_eq!(client.active_conn(), None);

    clock.advance(1);
    client.tick(&clock).unwrap();
    assert!(client.active_conn().is_some());
    assert_eq!(client.transport().connected_paths.len(), 2);
    client.close();
}

// Original test 7: "replays what happened before it attached, then follows live, and reports the turn's stop reason and text"
#[test]
fn test_07_replays_history_then_follows_live_and_reports_turn() {
    let clock = ManualClock::new(1_000);
    let mut keeper = InMemoryKeeper::new("sess-1");

    let mut first = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c1, n1) = keeper.attach_client(&mut first, &clock);
    assert!(first.connected());
    assert_eq!(first.session.as_deref(), Some("sess-1"));

    let req1 = first
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-1", "prompt": [{ "type": "text", "text": "echo hello" }] }),
        )
        .unwrap();
    keeper.process_client_writes(n1, c1, &mut first, None, &clock);
    assert_eq!(
        first.poll_request(req1),
        Some(Ok(json!({ "stopReason": "end_turn" })))
    );
    assert_eq!(
        first.turn,
        Some(AcpTurn {
            running: false,
            stop_reason: Some("end_turn".to_owned()),
            text: "echo bytes=10".to_owned(),
            error: None,
        })
    );

    // Later client rebuilds the same state from archive replay
    let mut later = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c2, _n2) = keeper.attach_client(&mut later, &clock);
    assert_eq!(later.session, first.session);
    assert_eq!(later.turn, first.turn);

    // Sees next turn live sent by first client
    let req2 = first
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-1", "prompt": [{ "type": "text", "text": "echo again!" }] }),
        )
        .unwrap();
    keeper.process_client_writes(n1, c1, &mut first, Some((&mut later, c2)), &clock);
    assert_eq!(
        first.poll_request(req2),
        Some(Ok(json!({ "stopReason": "end_turn" })))
    );
    assert_eq!(
        later.turn.as_ref().map(|t| t.text.as_str()),
        Some("echo bytes=11")
    );
    assert_eq!(
        later.turn.as_ref().and_then(|t| t.stop_reason.as_deref()),
        Some("end_turn")
    );
    assert_eq!(later.turn.as_ref().map(|t| t.running), Some(false));
}

// Original test 8: "refuses a chat submission after the agent closed stdin but stayed alive"
#[test]
fn test_08_refuses_submit_after_agent_closed_stdin() {
    let clock = ManualClock::new(1_000);
    let mut keeper = InMemoryKeeper::new("sess-2");
    let mut client = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c1, n1) = keeper.attach_client(&mut client, &clock);

    let req = client
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-2", "prompt": [{ "type": "text", "text": "end-and-close-input" }] }),
        )
        .unwrap();
    keeper.process_client_writes(n1, c1, &mut client, None, &clock);
    assert_eq!(
        client.poll_request(req),
        Some(Ok(json!({ "stopReason": "end_turn" })))
    );

    let sub = client
        .start_submit(PromptInput::Text("not delivered".to_owned()), None, &clock)
        .unwrap();
    keeper.process_client_writes(n1, c1, &mut client, None, &clock);
    let err = client.poll_submit(sub).unwrap().unwrap_err();
    assert!(err.to_string().contains("could not write"));
}

// Original test 9: "shows a permission request with the agent's options unchanged, and the chosen option reaches the agent"
#[test]
fn test_09_shows_permission_request_and_delivers_chosen_option() {
    let clock = ManualClock::new(1_000);
    let mut keeper = InMemoryKeeper::new("sess-3");
    let mut client = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c1, n1) = keeper.attach_client(&mut client, &clock);

    let turn_req = client
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-3", "prompt": [{ "type": "text", "text": "ask" }] }),
        )
        .unwrap();
    keeper.process_client_writes(n1, c1, &mut client, None, &clock);
    assert_eq!(client.pending().len(), 1);
    let asked = &client.pending()[0];
    assert_eq!(
        asked.options,
        vec![
            AcpOption {
                option_id: "allow".to_owned(),
                name: "Allow".to_owned(),
                kind: "allow_once".to_owned()
            },
            AcpOption {
                option_id: "reject".to_owned(),
                name: "Reject".to_owned(),
                kind: "reject_once".to_owned()
            },
        ]
    );
    assert_eq!(asked.tool_call.title.as_deref(), Some("touch x"));
    assert_eq!(asked.tool_call.kind.as_deref(), Some("execute"));
    assert_eq!(asked.tool_call.raw_input, json!({ "command": "touch x" }));
    assert_eq!(asked.session_id.as_deref(), Some("sess-3"));
    assert!(asked.keeper_id.starts_with("agent-"));

    let keeper_id = asked.keeper_id.clone();
    let ans = client.start_answer(&keeper_id, "reject", &clock);
    keeper.process_client_writes(n1, c1, &mut client, None, &clock);
    assert_eq!(client.poll_answer(ans), Some(AnswerOutcome::Won));
    assert_eq!(
        client.poll_request(turn_req),
        Some(Ok(json!({ "stopReason": "end_turn" })))
    );
    assert_eq!(
        client.turn.as_ref().map(|t| t.text.as_str()),
        Some("answered reject")
    );
    assert!(client.pending().is_empty());
}

// Original test 10: "lets only the first of two clients' answers through"
#[test]
fn test_10_lets_only_first_of_two_clients_answers_through() {
    let clock = ManualClock::new(1_000);
    let mut keeper = InMemoryKeeper::new("sess-4");
    let mut one = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let mut two = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c1, n1) = keeper.attach_client(&mut one, &clock);
    let (c2, _n2) = keeper.attach_client(&mut two, &clock);

    let _turn = one
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-4", "prompt": [{ "type": "text", "text": "ask" }] }),
        )
        .unwrap();
    keeper.process_client_writes(n1, c1, &mut one, Some((&mut two, c2)), &clock);
    let id = one.pending()[0].keeper_id.clone();
    assert_eq!(two.pending().len(), 1);

    let a1 = one.start_answer(&id, "allow", &clock);
    let a2 = two.start_answer(&id, "reject", &clock);
    keeper.process_client_writes(n1, c1, &mut one, Some((&mut two, c2)), &clock);

    let mut outcomes = vec![one.poll_answer(a1).unwrap(), two.poll_answer(a2).unwrap()];
    outcomes.sort_by_key(|o| format!("{o:?}"));
    assert_eq!(outcomes, vec![AnswerOutcome::Lost, AnswerOutcome::Won]);
    assert_eq!(
        one.turn.as_ref().map(|t| t.text.as_str()),
        Some("answered allow")
    );
    // Third answer to settled request returns Lost immediately without sending
    let a3 = one.start_answer(&id, "allow", &clock);
    assert_eq!(one.poll_answer(a3), Some(AnswerOutcome::Lost));
}

// Original test 11: "keeps a pending request across a dropped connection, and it is still answerable after the reconnect"
#[test]
fn test_11_keeps_pending_request_across_dropped_connection_and_reconnect() {
    let clock = ManualClock::new(1_000);
    let mut keeper = InMemoryKeeper::new("sess-5");
    let mut client = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c1, n1) = keeper.attach_client(&mut client, &clock);

    let turn_req = client
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-5", "prompt": [{ "type": "text", "text": "ask" }] }),
        )
        .unwrap();
    keeper.process_client_writes(n1, c1, &mut client, None, &clock);
    let id = client.pending()[0].keeper_id.clone();

    // Drop the connection
    client.on_close(c1, &clock);
    assert_eq!(
        client.poll_request(turn_req),
        Some(Err(AcpError::Disconnected))
    );

    // Advance backoff to reconnect
    clock.advance(BACKOFF_MS[0]);
    client.tick(&clock).unwrap();
    let (c2, n2) = keeper.attach_client(&mut client, &clock);
    assert!(client.connected());
    assert_eq!(
        client
            .pending()
            .into_iter()
            .map(|r| r.keeper_id)
            .collect::<Vec<_>>(),
        vec![id.clone()]
    );

    let ans = client.start_answer(&id, "allow", &clock);
    keeper.process_client_writes(n2, c2, &mut client, None, &clock);
    assert_eq!(client.poll_answer(ans), Some(AnswerOutcome::Won));
    assert_eq!(client.turn.as_ref().map(|t| t.running), Some(false));
    assert_eq!(
        client.turn.as_ref().map(|t| t.text.as_str()),
        Some("answered allow")
    );
}

// Original test 12: "asks nothing of its own: a turn with no permission request ends with no pending request at any point"
#[test]
fn test_12_turn_with_no_permission_request_has_zero_pending() {
    let clock = ManualClock::new(1_000);
    let mut keeper = InMemoryKeeper::new("sess-6");
    let mut client = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c1, n1) = keeper.attach_client(&mut client, &clock);
    let changes_before = client.change_count();
    let req = client
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-6", "prompt": [{ "type": "text", "text": "echo read only" }] }),
        )
        .unwrap();
    keeper.process_client_writes(n1, c1, &mut client, None, &clock);
    assert_eq!(
        client.poll_request(req),
        Some(Ok(json!({ "stopReason": "end_turn" })))
    );
    assert!(client.change_count() > changes_before);
    assert!(client.pending().is_empty());
}

// Original test 13: "ends the turn when the agent exits mid-turn"
#[test]
fn test_13_ends_turn_when_agent_exits_mid_turn() {
    let clock = ManualClock::new(1_000);
    let mut keeper = InMemoryKeeper::new("sess-7");
    let mut client = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c1, n1) = keeper.attach_client(&mut client, &clock);
    let _req = client
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-7", "prompt": [{ "type": "text", "text": "quit" }] }),
        )
        .unwrap();
    keeper.process_client_writes(n1, c1, &mut client, None, &clock);
    assert!(client.agent_gone);
    assert_eq!(client.turn.as_ref().map(|t| t.running), Some(false));
    assert_eq!(client.turn.as_ref().map(|t| t.text.as_str()), Some("bye"));
}

// Original test 14: "clears pending cards when a killed keeper leaves its socket behind"
#[test]
fn test_14_clears_pending_cards_when_killed_keeper_dies() {
    let clock = ManualClock::new(1_000);
    let mut keeper = InMemoryKeeper::new("sess-8");
    let mut client = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c1, n1) = keeper.attach_client(&mut client, &clock);
    let _req = client
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-8", "prompt": [{ "type": "text", "text": "ask" }] }),
        )
        .unwrap();
    keeper.process_client_writes(n1, c1, &mut client, None, &clock);
    let id = client.pending()[0].keeper_id.clone();

    // Keeper is SIGKILLed: first socket drops (was_connected=true -> schedules retry),
    // then reconnect attempt fails before connect while liveness is false -> keeper_gone=true
    client.liveness_mut().running = false;
    client.on_close(c1, &clock);
    clock.advance(BACKOFF_MS[0]);
    client.tick(&clock).unwrap();
    let c2 = client.active_conn().unwrap();
    client.on_close(c2, &clock);

    assert!(client.keeper_gone);
    assert!(client.pending().is_empty());
    let ans = client.start_answer(&id, "reject", &clock);
    assert_eq!(client.poll_answer(ans), Some(AnswerOutcome::Gone));
}

// Original test 15: "drops a request the agent can no longer receive: after a keeper restart its answer is gone"
#[test]
fn test_15_drops_request_after_keeper_restart() {
    let clock = ManualClock::new(1_000);
    let mut keeper1 = InMemoryKeeper::new("sess-9");
    let mut client1 = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c1, n1) = keeper1.attach_client(&mut client1, &clock);
    let _req = client1
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-9", "prompt": [{ "type": "text", "text": "ask" }] }),
        )
        .unwrap();
    keeper1.process_client_writes(n1, c1, &mut client1, None, &clock);
    let old_id = client1.pending()[0].keeper_id.clone();
    let saved_session = client1.session.clone();
    client1.close();

    // Keeper restarts with the same loaded session and expires old pending permission
    let mut keeper2 = InMemoryKeeper::new("sess-9");
    let mut again = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let (c2, n2) = keeper2.attach_client(&mut again, &clock);
    assert_eq!(again.session, saved_session);
    assert!(again.pending().is_empty());
    let req2 = again
        .start_request(
            "session/prompt",
            json!({ "sessionId": "sess-9", "prompt": [{ "type": "text", "text": "echo next" }] }),
        )
        .unwrap();
    keeper2.process_client_writes(n2, c2, &mut again, None, &clock);
    assert_eq!(
        again.poll_request(req2),
        Some(Ok(json!({ "stopReason": "end_turn" })))
    );
    assert_eq!(again.turn.as_ref().map(|t| t.running), Some(false));
    let ans = again.start_answer(&old_id, "allow", &clock);
    assert_eq!(again.poll_answer(ans), Some(AnswerOutcome::Gone));
    assert_eq!(again.status(&clock), AcpStatus::Done);
}

#[test]
fn test_extra_nine_engine_pruning_and_submit_timeout() {
    assert_eq!(SUPPORTED_ENGINES.len(), 13);
    for engine in SUPPORTED_ENGINES {
        assert!(is_supported_engine(engine));
    }
    assert!(is_supported_engine("copilot"));
    assert!(is_supported_engine("devin"));
    assert!(is_supported_engine("muse"));
    assert!(is_supported_engine("gemini"));
    assert!(!is_supported_engine("gjc"));
    assert!(!is_supported_engine("kiro"));
    assert!(has_question_forms("claude"));
    assert!(has_question_forms("codex"));
    assert!(has_question_forms("opencode"));
    assert!(has_question_forms("agy"));
    assert!(!has_question_forms("gjc"));

    // Submit timeout returns explicit AcpError::Timeout
    let clock = ManualClock::new(1_000);
    let mut keeper = InMemoryKeeper::new("sess-t");
    let mut client = KeeperClient::new(
        "/tmp/k",
        KeeperClientOptions::default(),
        MemoryTransport::default(),
        FakeLiveness::new(true),
    )
    .unwrap();
    let _ = keeper.attach_client(&mut client, &clock);
    let sub = client
        .start_submit(PromptInput::Text("hello".to_owned()), None, &clock)
        .unwrap();
    clock.advance(5_000);
    client.tick(&clock).unwrap();
    assert_eq!(
        client.poll_submit(sub),
        Some(Err(AcpError::Timeout {
            operation: "submit",
            timeout_ms: 5_000,
        }))
    );
}
