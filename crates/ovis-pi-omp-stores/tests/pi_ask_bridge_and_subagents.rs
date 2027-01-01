//! Boundary unit tests for `pi_ask_bridge` (>= 6 tests) and `pi_subagents` (>= 6 tests).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use ovis_dialogs_core::shared::PromptAnswer;
use ovis_pi_omp_stores::StoreError;
use ovis_pi_omp_stores::pi::{
    AgentSessionReport, PI_ASK_BRIDGE_DIRECTORY, PiAgentReport, PiProcess, PiProvider,
};
use ovis_pi_omp_stores::pi_ask_bridge::{
    PI_ASK_BRIDGE_VERSION, PiAskBridgeState, PiAskDraftStore, PiAskFlow, PiAskOption,
    PiAskQuestion, PiAskSubmitReply, PiAskSubmitRequest, PiAskSubmitter, bind_pi_ask,
    pi_ask_open_calls, same_flow, step_answer, valid_flow, valid_question,
};
use ovis_pi_omp_stores::pi_subagents::{
    PiTaskStatus, RunChecks, pi_run, pi_run_live, pi_subagent_tasks, read_pi_runs, session_runs,
};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

// ======================== pi_ask_bridge boundary tests (7) ========================

fn sample_flow(flow_id: &str, multi: bool) -> PiAskFlow {
    PiAskFlow {
        flow_id: flow_id.to_string(),
        tool_call_id: Some("call-1".to_string()),
        source: "pi-ask".to_string(),
        title: Some("Deploy".to_string()),
        created_at: 1_700_000_000_000.0,
        questions: vec![PiAskQuestion {
            id: "q1".to_string(),
            label: Some("Target".to_string()),
            prompt: "Pick a target".to_string(),
            question_type: Some(if multi { "multi" } else { "single" }.to_string()),
            required: Some(true),
            options: vec![
                PiAskOption {
                    value: "opt-a".to_string(),
                    label: "Alpha".to_string(),
                    description: Some("First option".to_string()),
                    preview: None,
                    recommended: Some(true),
                },
                PiAskOption {
                    value: "opt-b".to_string(),
                    label: "Beta".to_string(),
                    description: None,
                    preview: Some("Preview B".to_string()),
                    recommended: Some(false),
                },
            ],
        }],
    }
}

fn empty_answer(pane_id: &str, prompt_id: &str) -> PromptAnswer {
    PromptAnswer {
        pane_id: pane_id.to_string(),
        prompt_id: prompt_id.to_string(),
        option_index: None,
        option_indices: None,
        custom_text: None,
        step_back: None,
        step_next: None,
        step_index: None,
        draft: None,
    }
}

#[test]
fn pi_ask_bridge_rejects_malformed_question_and_flow_payloads() {
    // Missing/blank id or invalid type rejected
    assert!(
        valid_question(
            &json!({ "id": "", "prompt": "P", "options": [{ "value": "a", "label": "A" }] })
        )
        .is_none()
    );
    assert!(
        valid_question(&json!({ "id": "q1", "prompt": "P", "type": "bogus", "options": [] }))
            .is_none()
    );
    // Empty questions rejected
    assert!(valid_flow(&json!({ "flowId": "f1", "createdAt": 1, "questions": [] })).is_none());
    // Duplicate question ids rejected
    let dup = json!({
        "flowId": "f1",
        "createdAt": 1,
        "questions": [
            { "id": "q1", "prompt": "P1", "options": [{ "value": "o1", "label": "One" }] },
            { "id": "q1", "prompt": "P2", "options": [{ "value": "o1", "label": "One" }] }
        ]
    });
    assert!(valid_flow(&dup).is_none());
}

#[test]
fn pi_ask_bridge_tracks_open_tool_calls_across_transcript_entries() {
    let call_entry = json!({
        "type": "message",
        "message": {
            "role": "assistant",
            "stopReason": "toolUse",
            "content": [{ "type": "toolCall", "id": "call-1", "name": "ask_user" }]
        }
    });
    let open = pi_ask_open_calls(&[], &call_entry);
    assert_eq!(open, vec!["call-1"]);

    let result_entry = json!({
        "type": "message",
        "message": {
            "role": "toolResult",
            "toolCallId": "call-1",
            "toolName": "ask_user",
            "content": [{ "type": "text", "text": "done" }]
        }
    });
    let closed = pi_ask_open_calls(&open, &result_entry);
    assert!(closed.is_empty());
}

#[test]
fn pi_ask_bridge_step_answer_validates_single_select_and_custom_text() {
    let flow = sample_flow("f1", false);
    let q = &flow.questions[0];

    let ok = step_answer(q, Some(&[1]), None).unwrap().unwrap();
    assert_eq!(ok.values.as_deref(), Some(&["opt-b".to_string()][..]));

    // Out-of-bounds option index returns Err
    assert!(step_answer(q, Some(&[9]), None).is_err());

    // Blank custom text produces None (no answer)
    assert_eq!(step_answer(q, None, Some("   ")).unwrap(), None);

    // Valid custom text accepted
    let custom = step_answer(q, None, Some("  custom reply  "))
        .unwrap()
        .unwrap();
    assert_eq!(custom.custom_text.as_deref(), Some("custom reply"));
}

#[test]
fn pi_ask_bridge_step_answer_validates_multi_select_dedup_and_empty() {
    let flow = sample_flow("f1", true);
    let q = &flow.questions[0];

    // Empty selection produces None
    assert_eq!(step_answer(q, Some(&[]), None).unwrap(), None);

    // Duplicate indices deduplicated
    let res = step_answer(q, Some(&[0, 1, 0]), None).unwrap().unwrap();
    assert_eq!(
        res.values.as_deref(),
        Some(&["opt-a".to_string(), "opt-b".to_string()][..])
    );
}

#[test]
fn pi_ask_bridge_same_flow_detects_mutations() {
    let f1 = sample_flow("f1", false);
    let f2 = sample_flow("f1", false);
    assert!(same_flow(&f1, &f2));

    let f3 = sample_flow("f1", true);
    assert!(!same_flow(&f1, &f3));
}

struct MockBridgeProvider {
    home: String,
    agent_dir: String,
    pid: u64,
    transcript: String,
    state: Option<PiAskBridgeState>,
}

impl PiProvider for MockBridgeProvider {
    fn home(&self) -> String {
        self.home.clone()
    }
    fn bridge_agent_dir(&self) -> String {
        self.agent_dir.clone()
    }
    fn foreground_processes(&self, _pane_id: &str) -> Option<Vec<PiProcess>> {
        Some(vec![PiProcess {
            pid: Some(self.pid),
            name: Some("pi".to_string()),
            argv: Some(vec!["pi".to_string()]),
            cwd: Some(self.home.clone()),
        }])
    }
    fn environ_of(&self, _pid: u64) -> Option<Vec<String>> {
        Some(vec![format!("PI_CODING_AGENT_DIR={}", self.agent_dir)])
    }
    fn agent_get(&self, _pane_id: &str) -> Option<PiAgentReport> {
        Some(PiAgentReport {
            agent: Some("pi".to_string()),
            agent_session: Some(AgentSessionReport {
                agent: Some("pi".to_string()),
                source: Some("herdr:pi".to_string()),
                kind: Some("path".to_string()),
                value: Some(self.transcript.clone()),
            }),
        })
    }
    fn own_socket(&self, _socket: &Path) -> bool {
        self.state.is_some()
    }
    fn bridge_state(&self, _socket: &Path) -> Option<PiAskBridgeState> {
        self.state.clone()
    }
}

struct MockSubmitter {
    reply: Option<PiAskSubmitReply>,
}

impl PiAskSubmitter for MockSubmitter {
    fn submit(&self, _socket: &Path, _request: &PiAskSubmitRequest) -> Option<PiAskSubmitReply> {
        self.reply.clone()
    }
}

#[test]
fn pi_ask_bridge_bind_and_draft_store_returns_prompt_changed_on_stale_revision() {
    let dir = TempDir::new().unwrap();
    let agent_dir = dir.path().join(".pi/agent");
    let sessions = agent_dir.join("sessions");
    let slug = sessions.join("proj");
    fs::create_dir_all(&slug).unwrap();
    fs::create_dir_all(agent_dir.join(PI_ASK_BRIDGE_DIRECTORY)).unwrap();
    let transcript = slug.join("s.jsonl");
    fs::write(&transcript, "{}\n").unwrap();
    let transcript_str = transcript.to_str().unwrap();

    let flow = sample_flow("flow-1", false);
    let state = PiAskBridgeState {
        version: PI_ASK_BRIDGE_VERSION,
        pid: 42,
        session_file: Some(transcript_str.to_string()),
        flows: vec![serde_json::to_value(&flow).unwrap()],
        open_calls: Some(vec!["call-1".to_string()]),
    };
    let provider = MockBridgeProvider {
        home: dir.path().to_str().unwrap().to_string(),
        agent_dir: agent_dir.to_str().unwrap().to_string(),
        pid: 42,
        transcript: transcript_str.to_string(),
        state: Some(state),
    };

    let bound =
        bind_pi_ask("pane-1", transcript_str, agent_dir.to_str(), &provider).expect("bound flow");
    let mut store = PiAskDraftStore::new();
    let (parsed, mut form) = store.pi_ask_user_prompt("pane-1", transcript_str, &bound);
    assert_eq!(parsed.prompt.agent, "pi");
    assert_eq!(parsed.prompt.options.len(), 3);

    form.revision += 99;
    let submitter = MockSubmitter {
        reply: Some(PiAskSubmitReply::Ok { ok: true }),
    };
    let mut ans = empty_answer("pane-1", &parsed.prompt.id);
    ans.option_index = Some(0);
    let err = store
        .answer_pi_ask_user(
            "pane-1",
            &form,
            &ans,
            agent_dir.to_str().unwrap(),
            &provider,
            &submitter,
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::PromptChanged(_)));
}

#[test]
fn pi_ask_bridge_draft_store_submits_and_handles_unconfirmed_and_reply_failed() {
    let dir = TempDir::new().unwrap();
    let agent_dir = dir.path().join(".pi/agent");
    let sessions = agent_dir.join("sessions");
    let slug = sessions.join("proj");
    fs::create_dir_all(&slug).unwrap();
    fs::create_dir_all(agent_dir.join(PI_ASK_BRIDGE_DIRECTORY)).unwrap();
    let transcript = slug.join("s.jsonl");
    fs::write(&transcript, "{}\n").unwrap();
    let transcript_str = transcript.to_str().unwrap();

    let flow = sample_flow("flow-1", false);
    let state = PiAskBridgeState {
        version: PI_ASK_BRIDGE_VERSION,
        pid: 42,
        session_file: Some(transcript_str.to_string()),
        flows: vec![serde_json::to_value(&flow).unwrap()],
        open_calls: Some(vec!["call-1".to_string()]),
    };
    let provider = MockBridgeProvider {
        home: dir.path().to_str().unwrap().to_string(),
        agent_dir: agent_dir.to_str().unwrap().to_string(),
        pid: 42,
        transcript: transcript_str.to_string(),
        state: Some(state),
    };
    let bound =
        bind_pi_ask("pane-1", transcript_str, agent_dir.to_str(), &provider).expect("bound flow");
    let mut store = PiAskDraftStore::new();
    let (parsed, form) = store.pi_ask_user_prompt("pane-1", transcript_str, &bound);

    let mut ans = empty_answer("pane-1", &parsed.prompt.id);
    ans.option_index = Some(0);

    // None reply -> BridgeUnconfirmed
    let unconfirmed = MockSubmitter { reply: None };
    let err = store
        .answer_pi_ask_user(
            "pane-1",
            &form,
            &ans,
            sessions.to_str().unwrap(),
            &provider,
            &unconfirmed,
        )
        .unwrap_err();
    assert!(matches!(err, StoreError::BridgeUnconfirmed(_)));

    // Error reply -> ReplyFailed
    let rejected = MockSubmitter {
        reply: Some(PiAskSubmitReply::Err {
            ok: false,
            error: "rejected".to_string(),
            message: "bad".to_string(),
        }),
    };
    let err2 = store
        .answer_pi_ask_user(
            "pane-1",
            &form,
            &ans,
            sessions.to_str().unwrap(),
            &provider,
            &rejected,
        )
        .unwrap_err();
    assert!(matches!(err2, StoreError::ReplyFailed(_)));

    // Confirmed Ok -> outcome with ok=true, answered=true
    let ok_submitter = MockSubmitter {
        reply: Some(PiAskSubmitReply::Ok { ok: true }),
    };
    let outcome = store
        .answer_pi_ask_user(
            "pane-1",
            &form,
            &ans,
            sessions.to_str().unwrap(),
            &provider,
            &ok_submitter,
        )
        .unwrap();
    assert!(outcome.ok && outcome.answered);
}

// ======================== pi_subagents boundary tests (7) ========================

struct FakeRunChecks {
    alive_pids: HashSet<u64>,
    starts: HashMap<u64, f64>,
    boot: Option<String>,
}

impl RunChecks for FakeRunChecks {
    fn alive(&self, pid: u64) -> bool {
        self.alive_pids.contains(&pid)
    }

    fn start_of(&self, pid: u64) -> Option<f64> {
        self.starts.get(&pid).copied()
    }

    fn boot_id(&self) -> Option<&str> {
        self.boot.as_deref()
    }
}

fn write_run_status(dir: &Path, run_id: &str, body: &Value) {
    let run_dir = dir.join(run_id);
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(run_dir.join("status.json"), body.to_string()).unwrap();
}

#[test]
fn pi_subagents_parses_live_running_run_and_formats_iso_timestamps() {
    let dir = TempDir::new().unwrap();
    write_run_status(
        dir.path(),
        "run-1",
        &json!({
            "runId": "run-1",
            "state": "running",
            "startedAt": 1_700_000_000_000u64,
            "pid": 1234,
            "bootId": "boot-a",
            "label": "Check diffs",
            "steps": [{ "agent": "reviewer" }]
        }),
    );
    let checks = FakeRunChecks {
        alive_pids: HashSet::from([1234]),
        starts: HashMap::from([(1234, 1_700_000_000_000.0)]),
        boot: Some("boot-a".to_string()),
    };
    let mut cache = HashMap::new();
    let runs = read_pi_runs(dir.path(), &mut cache, true, None);
    assert_eq!(runs.len(), 1);
    assert!(pi_run_live(&runs[0], 1_700_000_010_000.0, &checks));
    let tasks = pi_subagent_tasks(&runs, 1_700_000_010_000.0, &checks);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, PiTaskStatus::Running);
    assert!(tasks[0].started_at.as_deref().unwrap().ends_with('Z'));
}

#[test]
fn pi_subagents_marks_wrong_boot_id_as_not_live() {
    let mut map = Map::new();
    map.insert("state".into(), json!("running"));
    map.insert("startedAt".into(), json!(1_700_000_000_000u64));
    map.insert("pid".into(), json!(9999));
    map.insert("bootId".into(), json!("old-boot"));
    let run = pi_run("run-dead", &map);

    let checks = FakeRunChecks {
        alive_pids: HashSet::from([9999]),
        starts: HashMap::new(),
        boot: Some("new-boot".to_string()),
    };
    assert!(!pi_run_live(&run, 1_700_000_010_000.0, &checks));
}

#[test]
fn pi_subagents_detects_pid_reuse_via_start_time_mismatch() {
    let mut map = Map::new();
    map.insert("state".into(), json!("running"));
    map.insert("startedAt".into(), json!(1_700_000_000_000u64));
    map.insert("pid".into(), json!(500));
    let run = pi_run("run-reuse", &map);

    let checks = FakeRunChecks {
        alive_pids: HashSet::from([500]),
        starts: HashMap::from([(500, 1_700_000_500_000.0)]),
        boot: None,
    };
    assert!(!pi_run_live(&run, 1_700_000_600_000.0, &checks));
}

#[test]
fn pi_subagents_ignores_malformed_json_and_non_run_entries() {
    let dir = TempDir::new().unwrap();
    let bad = dir.path().join("broken");
    fs::create_dir_all(&bad).unwrap();
    fs::write(bad.join("status.json"), "{not valid json").unwrap();
    fs::write(dir.path().join("notes.txt"), "hello").unwrap();

    let mut cache = HashMap::new();
    assert!(read_pi_runs(dir.path(), &mut cache, true, None).is_empty());
}

#[test]
fn pi_subagents_rejects_symlinked_status_file_and_missing_dir() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("real-status.json");
    fs::write(
        &target,
        json!({ "state": "complete", "startedAt": 1000 }).to_string(),
    )
    .unwrap();
    let run_dir = dir.path().join("symlinked");
    fs::create_dir_all(&run_dir).unwrap();
    std::os::unix::fs::symlink(&target, run_dir.join("status.json")).unwrap();

    let mut cache = HashMap::new();
    assert!(read_pi_runs(dir.path(), &mut cache, true, None).is_empty());
    assert!(read_pi_runs(&dir.path().join("nonexistent"), &mut cache, true, None).is_empty());
}

#[test]
fn pi_subagents_filters_runs_by_parent_session_id() {
    let dir = TempDir::new().unwrap();
    let s1 = dir
        .path()
        .join("2026-01-01T00-00-00-000Z_01a1e9d4-fce1-73a2-82b6-11a1ac60faa8.jsonl");
    fs::write(
        &s1,
        r#"{"type":"session","version":3,"id":"01a1e9d4-fce1-73a2-82b6-11a1ac60faa8","cwd":"/work","timestamp":"2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();

    let mut m1 = Map::new();
    m1.insert("state".into(), json!("complete"));
    m1.insert(
        "sessionId".into(),
        json!("01a1e9d4-fce1-73a2-82b6-11a1ac60faa8"),
    );
    let r1 = pi_run("r1", &m1);

    let mut m2 = Map::new();
    m2.insert("state".into(), json!("complete"));
    m2.insert("sessionId".into(), json!("sess-bbb"));
    let r2 = pi_run("r2", &m2);

    let filtered = session_runs(&[r1, r2], s1.to_str().unwrap());
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, "r1");
}

#[test]
fn pi_subagents_maps_completed_and_failed_statuses_cleanly() {
    let dir = TempDir::new().unwrap();
    write_run_status(
        dir.path(),
        "done-1",
        &json!({
            "state": "complete",
            "startedAt": 1000,
            "endedAt": 2000,
            "pid": 777
        }),
    );
    write_run_status(
        dir.path(),
        "fail-1",
        &json!({
            "state": "failed",
            "startedAt": 3000,
            "endedAt": 4000,
            "pid": 778
        }),
    );
    let checks = FakeRunChecks {
        alive_pids: HashSet::new(),
        starts: HashMap::new(),
        boot: None,
    };
    let mut cache = HashMap::new();
    let runs = read_pi_runs(dir.path(), &mut cache, true, None);
    let tasks = pi_subagent_tasks(&runs, 5000.0, &checks);
    assert_eq!(tasks.len(), 2);
    assert!(tasks.iter().any(|t| t.status == PiTaskStatus::Failed));
    assert!(tasks.iter().any(|t| t.status == PiTaskStatus::Completed));
}
