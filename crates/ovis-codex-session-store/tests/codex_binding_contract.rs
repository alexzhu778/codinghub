use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use ovis_codex_rollout_parser::{interactive_codex_rollout, rollout_meta_line};
use ovis_codex_session_store::{
    Candidate, CodexSessionStoreError, CodexThreadRecord, FirstExchangeCandidate,
    FreshSessionProcess, MemoryCodexThreadStore, PeerFirstExchange, PeerScreenObservation,
    SessionBindingState, ShortCandidate, StoreSnapshotGuard, as_codex_title, codex_fresh_session,
    footed_short_transcript, footed_tail_transcript, is_interactive_source,
    match_codex_first_exchange, match_short_codex_answers, peers_first_exchanges, reported_rollout,
    resumed_thread, titled_candidate, titled_thread,
};
use ovis_pane_state::AgentSessionInfo;
use serde_json::{Value, json};
use tempfile::TempDir;

const THREAD_RESUMED: &str = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc01";
const THREAD_MATCHED: &str = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc02";
const THREAD_OTHER: &str = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc03";
const THREAD_FRESH: &str = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc04";
const THREAD_HINTED: &str = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc05";
const THREAD_SHORT: &str = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc06";

const ANSWER_RESUMED: &str = "The resumed thread answers from its own rollout, found by the id on the command line without any screen match.";
const ANSWER_MATCHED: &str = "The matched thread was recognised on screen once, and stays bound while tool output scrolls its answer away.";
const ANSWER_OTHER: &str = "Another pane in the same repository started this thread later, and it is that pane's own conversation entirely.";
const ANSWER_FRESH: &str = "A third Codex pane started this fresh thread in the repository, and only the pane that typed its question owns it.";
const ANSWER_HINTED: &str = "Only herdr names this thread for its pane, and nothing on that pane's screen or in any other pane contradicts it.";

const SHORT_ANSWERS: [&str; 2] = [
    "세 사진을 확인하고 한 장으로 합칠게요. 이미지 편집을 위해 imagegen 스킬을 사용할게요.",
    "세 화면이 모두 보이도록, 올려주신 순서대로 가로로 나란히 배치할게요.",
];

fn rollout_jsonl(id: &str, cwd: &str, prompt: &str, answers: &[&str]) -> String {
    let mut lines = vec![
        json!({ "type": "session_meta", "payload": { "id": id, "cwd": cwd } }).to_string(),
        json!({
            "type": "response_item",
            "timestamp": "2026-09-24T00:00:00Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": prompt }]
            }
        })
        .to_string(),
    ];
    for ans in answers {
        lines.push(
            json!({
                "type": "response_item",
                "timestamp": "2026-09-24T00:00:05Z",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [{ "type": "output_text", "text": ans }]
                }
            })
            .to_string(),
        );
    }
    lines.join("\n")
}

fn write_rollout(home: &Path, id: &str, cwd: &str, prompt: &str, answer: &str) -> String {
    let sessions = home.join("sessions");
    fs::create_dir_all(&sessions).expect("create sessions dir");
    let path = sessions.join(format!("rollout-2026-09-24T00-00-00-{id}.jsonl"));
    fs::write(&path, rollout_jsonl(id, cwd, prompt, &[answer])).expect("write rollout");
    path.to_string_lossy().into_owned()
}

fn make_record(
    id: &str,
    rollout_path: &str,
    cwd: &str,
    created_at: i64,
    updated_at: i64,
    source: &str,
    first_user_message: Option<&str>,
) -> CodexThreadRecord {
    CodexThreadRecord {
        id: id.to_string(),
        rollout_path: rollout_path.to_string(),
        cwd: cwd.to_string(),
        archived: false,
        agent_role: None,
        created_at,
        created_at_ms: Some(created_at * 1000),
        updated_at,
        source: Some(source.to_string()),
        first_user_message: first_user_message.map(String::from),
        title: None,
        name: None,
    }
}

struct RolloutHeaderCase {
    name: &'static str,
    file: &'static str,
    interactive: bool,
    payload: Value,
}

fn rollout_header_cases() -> Vec<RolloutHeaderCase> {
    vec![
        RolloutHeaderCase {
            name: "Codex 0.162.1 TUI thread",
            file: "rollout-2026-10-20T09-00-01-01a0d000-0000-7000-8000-000000000001.jsonl",
            interactive: true,
            payload: json!({
                "session_id": "01a0d000-0000-7000-8000-000000000001",
                "id": "01a0d000-0000-7000-8000-000000000001",
                "timestamp": "2026-10-20T09:00:01.000Z",
                "cwd": "{{CWD}}",
                "runtime_workspace_roots": ["{{CWD}}"],
                "originator": "codex-tui",
                "cli_version": "0.162.1",
                "source": "cli",
                "thread_source": "user",
                "model_provider": "openai",
                "base_instructions": { "text": "Fixture instructions.", "provenance": { "type": "fixture", "model": "fixture" } },
                "history_mode": "paginated",
                "context_window": { "window_id": "01a0d000-0000-7000-8000-0000000000a1" },
                "git": {}
            }),
        },
        RolloutHeaderCase {
            name: "Codex 0.163.0 desktop app thread",
            file: "rollout-2026-10-20T09-00-02-01a0d000-0000-7000-8000-000000000002.jsonl",
            interactive: true,
            payload: json!({
                "session_id": "01a0d000-0000-7000-8000-000000000002",
                "id": "01a0d000-0000-7000-8000-000000000002",
                "timestamp": "2026-10-20T09:00:02.000Z",
                "cwd": "{{CWD}}",
                "runtime_workspace_roots": ["{{CWD}}"],
                "originator": "Codex Desktop",
                "cli_version": "0.163.0",
                "source": "vscode",
                "thread_source": "user",
                "model_provider": "openai",
                "base_instructions": { "text": "Fixture instructions.", "provenance": { "type": "fixture", "model": "fixture" } },
                "history_mode": "paginated",
                "context_window": { "window_id": "01a0d000-0000-7000-8000-0000000000a2" },
                "git": { "commit_hash": "0000000000000000000000000000000000000000", "branch": "main", "repository_url": "https://example.invalid/fixture.git" }
            }),
        },
        RolloutHeaderCase {
            name: "legacy thread without source, thread_source or session_id",
            file: "rollout-2026-10-20T09-00-03-01a0d000-0000-7000-8000-000000000003.jsonl",
            interactive: true,
            payload: json!({
                "id": "01a0d000-0000-7000-8000-000000000003",
                "timestamp": "2026-10-20T09:00:03.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex_cli_rs",
                "cli_version": "0.0.0-fixture"
            }),
        },
        RolloutHeaderCase {
            name: "ids in another letter case than the file name",
            file: "rollout-2026-10-20T09-00-04-01a0d000-0000-7000-8000-00000000000a.jsonl",
            interactive: true,
            payload: json!({
                "session_id": "01a0d000-0000-7000-8000-00000000000a",
                "id": "01A0D000-0000-7000-8000-00000000000A",
                "timestamp": "2026-10-20T09:00:04.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex-tui",
                "cli_version": "0.162.1",
                "source": "cli",
                "thread_source": "user"
            }),
        },
        RolloutHeaderCase {
            name: "null child markers",
            file: "rollout-2026-10-20T09-00-05-01a0d000-0000-7000-8000-000000000005.jsonl",
            interactive: true,
            payload: json!({
                "session_id": "01a0d000-0000-7000-8000-000000000005",
                "id": "01a0d000-0000-7000-8000-000000000005",
                "parent_thread_id": null,
                "agent_role": null,
                "timestamp": "2026-10-20T09:00:05.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex-tui",
                "cli_version": "0.162.1",
                "source": "cli",
                "thread_source": "user"
            }),
        },
        RolloutHeaderCase {
            name: "legacy file name without a UUID",
            file: "rollout-legacy-fixture.jsonl",
            interactive: true,
            payload: json!({
                "id": "01a0d000-0000-7000-8000-000000000006",
                "timestamp": "2026-10-20T09:00:06.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex_cli_rs",
                "cli_version": "0.0.0-fixture",
                "source": "cli"
            }),
        },
        RolloutHeaderCase {
            name: "Codex 0.163.0 subagent whose id matches its file",
            file: "rollout-2026-10-20T09-00-07-01a0d000-0000-7000-8000-000000000007.jsonl",
            interactive: false,
            payload: json!({
                "session_id": "01a0d000-0000-7000-8000-000000000001",
                "id": "01a0d000-0000-7000-8000-000000000007",
                "forked_from_id": "01a0d000-0000-7000-8000-000000000001",
                "parent_thread_id": "01a0d000-0000-7000-8000-000000000001",
                "timestamp": "2026-10-20T09:00:07.000Z",
                "cwd": "{{CWD}}",
                "runtime_workspace_roots": ["{{CWD}}"],
                "originator": "Codex Desktop",
                "cli_version": "0.163.0",
                "source": { "subagent": { "thread_spawn": { "parent_thread_id": "01a0d000-0000-7000-8000-000000000001", "depth": 1, "agent_path": "/root/fixture", "agent_nickname": "Fixture", "agent_role": null } } },
                "thread_source": "subagent",
                "agent_nickname": "Fixture",
                "agent_path": "/root/fixture",
                "model_provider": "openai",
                "history_mode": "paginated",
                "subagent_history_start_ordinal": 3,
                "multi_agent_version": "fixture"
            }),
        },
        RolloutHeaderCase {
            name: "self-consistent child with only parent_thread_id",
            file: "rollout-2026-10-20T09-00-08-01a0d000-0000-7000-8000-000000000008.jsonl",
            interactive: false,
            payload: json!({
                "session_id": "01a0d000-0000-7000-8000-000000000008",
                "id": "01a0d000-0000-7000-8000-000000000008",
                "parent_thread_id": "01a0d000-0000-7000-8000-000000000001",
                "timestamp": "2026-10-20T09:00:08.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex-tui",
                "cli_version": "0.162.1",
                "source": "cli",
                "thread_source": "user"
            }),
        },
        RolloutHeaderCase {
            name: "child with only agent_role",
            file: "rollout-2026-10-20T09-00-09-01a0d000-0000-7000-8000-000000000009.jsonl",
            interactive: false,
            payload: json!({
                "id": "01a0d000-0000-7000-8000-000000000009",
                "agent_role": "worker",
                "timestamp": "2026-10-20T09:00:09.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex_cli_rs",
                "cli_version": "0.0.0-fixture",
                "source": "vscode"
            }),
        },
        RolloutHeaderCase {
            name: "child with thread_source subagent and a string source",
            file: "rollout-2026-10-20T09-00-10-01a0d000-0000-7000-8000-000000000010.jsonl",
            interactive: false,
            payload: json!({
                "session_id": "01a0d000-0000-7000-8000-000000000010",
                "id": "01a0d000-0000-7000-8000-000000000010",
                "timestamp": "2026-10-20T09:00:10.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex-tui",
                "cli_version": "0.162.1",
                "source": "cli",
                "thread_source": "subagent"
            }),
        },
        RolloutHeaderCase {
            name: "Codex 0.163.0 exec run",
            file: "rollout-2026-10-20T09-00-11-01a0d000-0000-7000-8000-000000000011.jsonl",
            interactive: false,
            payload: json!({
                "session_id": "01a0d000-0000-7000-8000-000000000011",
                "id": "01a0d000-0000-7000-8000-000000000011",
                "timestamp": "2026-10-20T09:00:11.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex_exec",
                "cli_version": "0.163.0",
                "source": "exec",
                "thread_source": "user",
                "model_provider": "openai",
                "history_mode": "paginated"
            }),
        },
        RolloutHeaderCase {
            name: "id contradicting the file name",
            file: "rollout-2026-10-20T09-00-12-01a0d000-0000-7000-8000-000000000012.jsonl",
            interactive: false,
            payload: json!({
                "session_id": "01a0d000-0000-7000-8000-000000000099",
                "id": "01a0d000-0000-7000-8000-000000000099",
                "timestamp": "2026-10-20T09:00:12.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex-tui",
                "cli_version": "0.162.1",
                "source": "cli",
                "thread_source": "user"
            }),
        },
        RolloutHeaderCase {
            name: "session_id contradicting the file name and id",
            file: "rollout-2026-10-20T09-00-13-01a0d000-0000-7000-8000-000000000013.jsonl",
            interactive: false,
            payload: json!({
                "session_id": "01a0d000-0000-7000-8000-000000000001",
                "id": "01a0d000-0000-7000-8000-000000000013",
                "timestamp": "2026-10-20T09:00:13.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex-tui",
                "cli_version": "0.162.1",
                "source": "cli",
                "thread_source": "user"
            }),
        },
        RolloutHeaderCase {
            name: "id that is not a string",
            file: "rollout-2026-10-20T09-00-14-01a0d000-0000-7000-8000-000000000014.jsonl",
            interactive: false,
            payload: json!({
                "id": 14,
                "timestamp": "2026-10-20T09:00:14.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex_cli_rs",
                "cli_version": "0.0.0-fixture",
                "source": "cli"
            }),
        },
        RolloutHeaderCase {
            name: "id that is not a UUID beside a canonical name",
            file: "rollout-2026-10-20T09-00-15-01a0d000-0000-7000-8000-000000000015.jsonl",
            interactive: false,
            payload: json!({
                "id": "not-a-thread",
                "timestamp": "2026-10-20T09:00:15.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex_cli_rs",
                "cli_version": "0.0.0-fixture",
                "source": "cli"
            }),
        },
        RolloutHeaderCase {
            name: "source that is neither a string nor an object",
            file: "rollout-2026-10-20T09-00-16-01a0d000-0000-7000-8000-000000000016.jsonl",
            interactive: false,
            payload: json!({
                "id": "01a0d000-0000-7000-8000-000000000016",
                "timestamp": "2026-10-20T09:00:16.000Z",
                "cwd": "{{CWD}}",
                "originator": "codex_cli_rs",
                "cli_version": "0.0.0-fixture",
                "source": 1
            }),
        },
    ]
}

#[test]
fn reads_a_resumed_rollout_by_its_interactive_header_4691() {
    let dir = TempDir::new().expect("tempdir");
    let codex_home = dir.path().join("codex");
    let sessions = codex_home.join("sessions");
    fs::create_dir_all(&sessions).expect("sessions");
    let cwd = dir.path().join("classifier");
    fs::create_dir_all(&cwd).expect("cwd");
    let cwd_str = cwd.to_string_lossy().into_owned();

    let mut store = MemoryCodexThreadStore::new();
    let cases = rollout_header_cases();
    assert_eq!(cases.len(), 16);

    for fixture in &cases {
        let path = sessions.join(fixture.file);
        let raw_meta = json!({ "type": "session_meta", "payload": fixture.payload }).to_string();
        let meta = raw_meta.replace("\"{{CWD}}\"", &json!(cwd_str).to_string());
        let answer = format!(
            "The thread of the fixture \"{}\" answers this from its own rollout file.",
            fixture.name
        );
        let content = [
            meta,
            json!({
                "type": "response_item",
                "timestamp": "2026-10-20T09:00:00Z",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": format!("question for {}", fixture.name) }]
                }
            })
            .to_string(),
            json!({
                "type": "response_item",
                "timestamp": "2026-10-20T09:00:05Z",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [{ "type": "output_text", "text": answer }]
                }
            })
            .to_string(),
        ]
        .join("\n")
            + "\n";
        fs::write(&path, &content).expect("write fixture rollout");

        let meta_map = rollout_meta_line(&path).expect("read meta line");
        let is_interactive = meta_map
            .as_ref()
            .and_then(|m| m.get("payload"))
            .is_some_and(|payload| interactive_codex_rollout(payload, fixture.file));
        assert_eq!(
            is_interactive, fixture.interactive,
            "interactive classification mismatch for fixture: {}",
            fixture.name
        );

        let id = fixture
            .file
            .strip_suffix(".jsonl")
            .and_then(|s| s.get(s.len().saturating_sub(36)..))
            .filter(|s| s.len() == 36 && s.chars().filter(|&c| c == '-').count() == 4)
            .map(String::from)
            .or_else(|| {
                fixture
                    .payload
                    .get("id")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .unwrap_or_else(|| "non-uuid".to_string());

        store.insert(make_record(
            &id,
            &path.to_string_lossy(),
            &cwd_str,
            1,
            1,
            "cli",
            Some(&format!("question for {}", fixture.name)),
        ));

        let argv = vec![vec!["codex".to_string(), "resume".to_string(), id.clone()]];
        assert_eq!(
            resumed_thread(&argv).as_deref(),
            if id.len() == 36 {
                Some(id.as_str())
            } else {
                None
            }
        );
    }
}

#[test]
fn reads_a_literal_short_first_answer_and_beside_another_pane() {
    let prompt = "Reply with only the number 42.";
    let screen = format!(
        "OpenAI Codex (v0.162.1)\n\n• Model changed to gpt-5\n\n› {prompt}\n\n• 42\n\n› \n"
    );
    let cand = FirstExchangeCandidate {
        path: "short-42".to_string(),
        text: rollout_jsonl(
            "01a0c7a1-56d9-7e20-9f08-f7a2d973bd42",
            "/repo",
            prompt,
            &["42"],
        ),
        first_user_message: Some(prompt.to_string()),
        created_at_ms: Some(2_000_002_000.0),
    };
    let start_ms = 2_000_000_000.0;
    assert_eq!(
        match_codex_first_exchange(
            &screen,
            std::slice::from_ref(&cand),
            start_ms,
            &HashSet::new()
        ),
        Some("short-42".to_string())
    );

    // Beside another Codex pane with a different first exchange
    let greet_prompt = "hello";
    let greet_reply = "Hello! What would you like to work on?";
    let greet_screen = format!(
        "OpenAI Codex (v0.162.1)\n\n• Model changed to gpt-5\n\n› {greet_prompt}\n\n• {greet_reply}\n\n› \n"
    );
    let peer_screen = "OpenAI Codex (v0.162.1)\n› Other task\n• A different conversation.\n› \n";
    let greet_cand = FirstExchangeCandidate {
        path: "greet".to_string(),
        text: rollout_jsonl(
            "01a0c7a1-56d9-7e20-9f08-f7a2d973bd43",
            "/repo",
            greet_prompt,
            &[greet_reply],
        ),
        first_user_message: Some(greet_prompt.to_string()),
        created_at_ms: Some(2_000_002_000.0),
    };
    let peer_cand = FirstExchangeCandidate {
        path: "peer".to_string(),
        text: rollout_jsonl(
            "01a0c7a1-56d9-7e20-9f08-f7a2d973bd44",
            "/repo",
            "Other task",
            &["A different conversation."],
        ),
        first_user_message: Some("Other task".to_string()),
        created_at_ms: Some(2_000_005_000.0),
    };
    let peers = vec![PeerFirstExchange {
        pane_id: "peer-1".to_string(),
        screen: peer_screen.to_string(),
        start_lower_bound_ms: Some(2_000_004_000.0),
    }];
    let claimed = peers_first_exchanges(
        &greet_screen,
        &[greet_cand.clone(), peer_cand.clone()],
        &peers,
        &HashSet::new(),
    )
    .expect("no peer collision");
    assert!(claimed.contains("peer"));
    assert!(!claimed.contains("greet"));
    assert_eq!(
        match_codex_first_exchange(&greet_screen, &[greet_cand, peer_cand], start_ms, &claimed),
        Some("greet".to_string())
    );
}

#[test]
fn resumed_thread_until_newer_interactive_thread_begins() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("codex");
    let cwd = dir.path().to_string_lossy().into_owned();
    let resumed_path = write_rollout(
        &home,
        THREAD_RESUMED,
        &cwd,
        "question for resumed",
        ANSWER_RESUMED,
    );

    let mut store = MemoryCodexThreadStore::new();
    store.insert(make_record(
        THREAD_RESUMED,
        &resumed_path,
        &cwd,
        100,
        100,
        "cli",
        Some("question for resumed"),
    ));

    let argv = vec![vec![
        "/usr/local/bin/codex".to_string(),
        "resume".to_string(),
        THREAD_RESUMED.to_string(),
    ]];
    assert_eq!(resumed_thread(&argv).as_deref(), Some(THREAD_RESUMED));

    let state = SessionBindingState::new();
    assert!(
        state
            .newer_threads(&store, &cwd, 1000, Some(THREAD_RESUMED), "p1", &home, None)
            .expect("newer_threads")
            .is_empty()
    );

    store.insert(make_record(
        "01a0c7a1-56d9-7e20-9f08-f7a2d973bc10",
        &home.join("sessions/missing.jsonl").to_string_lossy(),
        &cwd,
        2000,
        2000,
        "cli",
        None,
    ));
    let newer = state
        .newer_threads(&store, &cwd, 1000, Some(THREAD_RESUMED), "p1", &home, None)
        .expect("newer_threads");
    assert_eq!(newer.len(), 1);
}

#[test]
fn keeps_matched_rollout_while_flooded_and_drops_for_new_process_or_newer_interactive_not_subagent_or_exec()
 {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("codex");
    let cwd = dir.path().to_string_lossy().into_owned();
    let matched_path = write_rollout(
        &home,
        THREAD_MATCHED,
        &cwd,
        "question for matched",
        ANSWER_MATCHED,
    );

    let mut store = MemoryCodexThreadStore::new();
    store.insert(make_record(
        THREAD_MATCHED,
        &matched_path,
        &cwd,
        100,
        100,
        "cli",
        Some("question for matched"),
    ));

    let mut state = SessionBindingState::new();
    let screen = format!("› question for matched\n{ANSWER_MATCHED}\n");
    state.bind_screen("pane-1", "1001", &matched_path, 500_000, &screen, false);

    assert_eq!(
        state
            .validate_binding(&store, "pane-1", "1001", &cwd, &home, None, &[], true)
            .expect("validate"),
        Some(matched_path.clone())
    );

    assert_eq!(
        state
            .validate_binding(&store, "pane-1", "1002", &cwd, &home, None, &[], true)
            .expect("validate"),
        None
    );

    let subagent_source = json!({
        "subagent": {
            "thread_spawn": {
                "parent_thread_id": THREAD_MATCHED,
                "depth": 1,
                "agent_role": null
            }
        }
    })
    .to_string();
    assert!(!is_interactive_source(Some(&subagent_source), true));
    assert!(!is_interactive_source(Some("exec"), true));
    assert!(is_interactive_source(Some("cli"), true));
    assert!(is_interactive_source(Some("vscode"), true));

    store.insert(make_record(
        "01a0c7a1-56d9-7e20-9f08-f7a2d973bc20",
        &home.join("sessions/sub.jsonl").to_string_lossy(),
        &cwd,
        600,
        600,
        &subagent_source,
        None,
    ));
    for i in 0..40 {
        store.insert(make_record(
            &format!("01a0c7a1-56d9-7e20-9f08-f7a2d973e{i:03}"),
            &home
                .join(format!("sessions/exec-{i}.jsonl"))
                .to_string_lossy(),
            &cwd,
            601 + i,
            601 + i,
            "exec",
            None,
        ));
    }

    assert_eq!(
        state
            .validate_binding(&store, "pane-1", "1001", &cwd, &home, None, &[], true)
            .expect("validate after subagent + 40 execs"),
        Some(matched_path.clone())
    );

    store.insert(make_record(
        "01a0c7a1-56d9-7e20-9f08-f7a2d973bc21",
        &home.join("sessions/new.jsonl").to_string_lossy(),
        &cwd,
        700,
        700,
        "cli",
        None,
    ));
    assert_eq!(
        state
            .validate_binding(&store, "pane-1", "1001", &cwd, &home, None, &[], true)
            .expect("validate after /new"),
        None
    );
}

#[test]
fn peer_claiming_requires_prompt_and_excludes_ambiguous_or_closed_peers() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("codex");
    let cwd = dir.path().to_string_lossy().into_owned();
    let matched_path = write_rollout(
        &home,
        THREAD_MATCHED,
        &cwd,
        "question for matched",
        ANSWER_MATCHED,
    );
    let other_path = write_rollout(
        &home,
        THREAD_OTHER,
        &cwd,
        "question for other",
        ANSWER_OTHER,
    );
    let fresh_path = write_rollout(
        &home,
        THREAD_FRESH,
        &cwd,
        "question for fresh",
        ANSWER_FRESH,
    );

    let matched_cand = Candidate {
        path: matched_path.clone(),
        text: fs::read_to_string(&matched_path).expect("read matched"),
    };
    let other_cand = Candidate {
        path: other_path.clone(),
        text: fs::read_to_string(&other_path).expect("read other"),
    };
    let fresh_cand = Candidate {
        path: fresh_path.clone(),
        text: fs::read_to_string(&fresh_path).expect("read fresh"),
    };

    let mut firsts = HashMap::new();
    firsts.insert(other_path.clone(), "question for other".to_string());
    firsts.insert(fresh_path.clone(), "question for fresh".to_string());

    let mut state = SessionBindingState::new();
    state.bind_screen("pane-mine", "1001", &matched_path, 500_000, "", false);

    let quoting_peer = PeerScreenObservation {
        pane_id: "pane-quoting".to_string(),
        process_key: "1002".to_string(),
        screen: format!("{ANSWER_OTHER}\n"),
        bound_candidate: None,
    };
    let claimed = state.claim_from_peer_screens(
        std::slice::from_ref(&other_path),
        std::slice::from_ref(&other_cand),
        std::slice::from_ref(&matched_cand),
        &firsts,
        &[quoting_peer],
        600_000,
    );
    assert!(claimed.is_empty());

    let saying_peer = PeerScreenObservation {
        pane_id: "pane-theirs".to_string(),
        process_key: "1003".to_string(),
        screen: format!("› question for other\n{ANSWER_OTHER}\n"),
        bound_candidate: None,
    };
    let claimed = state.claim_from_peer_screens(
        std::slice::from_ref(&other_path),
        std::slice::from_ref(&other_cand),
        std::slice::from_ref(&matched_cand),
        &firsts,
        &[saying_peer],
        600_000,
    );
    assert!(claimed.contains(&other_path));
    assert_eq!(
        state.get("pane-theirs").map(|b| b.path.as_str()),
        Some(other_path.as_str())
    );

    let both_peer = PeerScreenObservation {
        pane_id: "pane-both".to_string(),
        process_key: "1004".to_string(),
        screen: format!("› question for fresh\n{ANSWER_FRESH}\n{ANSWER_MATCHED}\n"),
        bound_candidate: None,
    };
    let claimed_both = state.claim_from_peer_screens(
        std::slice::from_ref(&fresh_path),
        std::slice::from_ref(&fresh_cand),
        std::slice::from_ref(&matched_cand),
        &firsts,
        &[both_peer],
        600_000,
    );
    assert!(claimed_both.is_empty());

    state.prune_closed(&HashSet::from(["pane-mine".to_string()]));
    assert!(state.get("pane-theirs").is_none());
    assert!(state.get("pane-mine").is_some());
}

#[test]
fn matches_short_answers_and_footed_short_transcript() {
    let short_screen = format!(
        "› question for short\n{}\n{}\n",
        SHORT_ANSWERS[0], SHORT_ANSWERS[1]
    );
    let short_cand = ShortCandidate {
        path: THREAD_SHORT.to_string(),
        text: rollout_jsonl(THREAD_SHORT, "/repo", "question for short", &SHORT_ANSWERS),
        cut: false,
    };
    let other_cand = ShortCandidate {
        path: "other".to_string(),
        text: rollout_jsonl(
            "01a0c7a1-56d9-7e20-9f08-f7a2d973c001",
            "/repo",
            "other",
            &["Unrelated answer number 1."],
        ),
        cut: false,
    };
    assert_eq!(
        match_short_codex_answers(&short_screen, &[short_cand.clone(), other_cand]),
        Some(THREAD_SHORT.to_string())
    );
    let twin_cand = ShortCandidate {
        path: "twin".to_string(),
        text: short_cand.text.clone(),
        cut: false,
    };
    assert_eq!(
        match_short_codex_answers(&short_screen, &[short_cand, twin_cand]),
        None
    );

    let footed_screen = "› question\n\n• Short reply here.\n\n  Worked for 2s • 1:00 PM\n\n› Ask Codex to do anything\n  GPT-6.1 Terra xhigh fast · /repo";
    let tail_cand = Candidate {
        path: "tail-own".to_string(),
        text: [
            json!({ "type": "event_msg", "payload": { "type": "item_completed", "turn_id": "t", "item": { "type": "UserMessage", "content": [{ "text": "question" }] } } }).to_string(),
            json!({ "type": "response_item", "payload": { "type": "message", "role": "assistant", "phase": "final_answer", "content": [{ "type": "output_text", "text": "Short reply here." }] } }).to_string(),
            json!({ "type": "event_msg", "payload": { "type": "task_complete", "turn_id": "t", "last_agent_message": "Short reply here." } }).to_string(),
        ]
        .join("\n"),
    };
    let owners = HashSet::from(["tail-own".to_string()]);
    assert_eq!(
        footed_short_transcript(
            footed_screen,
            std::slice::from_ref(&tail_cand),
            &owners,
            |_| true,
        ),
        Some("tail-own".to_string())
    );
    let long_answer = "The footed tail matcher binds a completed long answer when the screen shows only its trailing lines above the idle footer.";
    let long_screen = format!(
        "› question\n\n• {long_answer}\n\n  Worked for 4s • 1:01 PM\n\n› Ask Codex to do anything\n  GPT-6.1 Terra xhigh fast · /repo"
    );
    let long_cand = Candidate {
        path: "tail-own".to_string(),
        text: [
            json!({ "type": "event_msg", "payload": { "type": "item_completed", "turn_id": "t", "item": { "type": "UserMessage", "content": [{ "text": "question" }] } } }).to_string(),
            json!({ "type": "response_item", "payload": { "type": "message", "role": "assistant", "phase": "final_answer", "content": [{ "type": "output_text", "text": long_answer }] } }).to_string(),
            json!({ "type": "event_msg", "payload": { "type": "task_complete", "turn_id": "t", "last_agent_message": long_answer } }).to_string(),
        ]
        .join("\n"),
    };
    assert_eq!(
        footed_tail_transcript(&long_screen, &[long_cand], &owners, |_| true, Vec::new,),
        Some("tail-own".to_string())
    );
}

#[test]
fn herdr_reported_rollout_is_only_a_hint_and_titled_thread_works() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("codex");
    let cwd = dir.path().to_string_lossy().into_owned();
    let hinted_path = write_rollout(
        &home,
        THREAD_HINTED,
        &cwd,
        "question for hinted",
        ANSWER_HINTED,
    );

    let mut store = MemoryCodexThreadStore::new();
    let mut rec = make_record(
        THREAD_HINTED,
        &hinted_path,
        &cwd,
        100,
        100,
        "cli",
        Some("question for hinted"),
    );
    rec.title = Some("Fix login race condition".to_string());
    store.insert(rec);

    let session = AgentSessionInfo {
        value: THREAD_HINTED.to_string(),
        source: "herdr:codex".to_string(),
        agent: "codex".to_string(),
        kind: "thread".to_string(),
    };
    let resolved = reported_rollout(&store, Some(&session), &home).expect("reported_rollout");
    assert_eq!(resolved.as_deref(), Some(Path::new(&hinted_path)));

    assert_eq!(
        as_codex_title("⠋ Fix login   race condition", true),
        "| Fix login race condition"
    );
    assert_eq!(
        as_codex_title("Fix login   race condition", false),
        "Fix login race condition"
    );
    let title_with_id = format!("⠋ {THREAD_HINTED}");
    assert_eq!(
        titled_thread(Some(&title_with_id)).as_deref(),
        Some(THREAD_HINTED)
    );
    assert_eq!(
        titled_candidate(
            &store,
            Some(&title_with_id),
            &[Some(cwd.as_str())],
            true,
            &home,
        )
        .expect("titled_candidate")
        .as_deref(),
        Some(Path::new(&hinted_path))
    );
}

#[test]
fn store_snapshot_guard_detects_concurrent_writes_and_fresh_session_respects_store() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("state_5.sqlite");
    fs::write(&db_path, b"sqlite-v1").expect("write db");

    let guard = StoreSnapshotGuard::open(dir.path()).expect("open");
    assert!(guard.settled().is_ok());

    fs::write(&db_path, b"sqlite-v2-updated").expect("update db");
    let err = guard.settled().expect_err("must detect change");
    assert!(matches!(err, CodexSessionStoreError::StoreChanged(_)));

    let start_screen = "╭────────────────────────────────────────────╮\n│ >_ OpenAI Codex (v0.162.1)                 │\n╰────────────────────────────────────────────╯\n› Explain this codebase\n  gpt-5 high · 100% left · /repo\n  ? for shortcuts\n";
    let proc_info = FreshSessionProcess {
        pid: 4242,
        argv: vec!["codex".to_string()],
        codex_home: Some(dir.path().to_path_buf()),
        start_lower_bound_ms: Some(10_000_000),
    };
    let mut store = MemoryCodexThreadStore::new();
    let res = codex_fresh_session(
        "pane-fresh",
        "4242",
        std::slice::from_ref(&proc_info),
        &["/repo".to_string()],
        Some(dir.path()),
        start_screen,
        Some(&store),
    )
    .expect("codex_fresh_session");
    assert_eq!(res.as_deref(), Some("unwritten:codex:pane-fresh:4242"));

    store.insert(make_record(
        THREAD_FRESH,
        "/repo/rollout.jsonl",
        "/repo",
        10_005,
        10_005,
        "cli",
        Some("Hello"),
    ));
    let res_after = codex_fresh_session(
        "pane-fresh",
        "4242",
        &[proc_info],
        &["/repo".to_string()],
        Some(dir.path()),
        start_screen,
        Some(&store),
    )
    .expect("codex_fresh_session after");
    assert_eq!(res_after, None);
}
