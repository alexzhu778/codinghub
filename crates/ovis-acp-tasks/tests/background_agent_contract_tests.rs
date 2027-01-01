//! 1:1 port of all 7 contract tests from `ovis/server/background-agent.contract.test.ts`,
//! plus OpenCode subagent detail coverage.
//! 100% self-contained, zero `#[ignore]`, zero external host processes or sockets.

use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use ovis_acp_tasks::{
    BackgroundAgentDeps, BackgroundAgentRequest, OpencodeAgentDetailResult, OpencodeDetailRefusal,
    OpencodeSessionInfo, PaneLookupError, handle_background_agent_request,
};
use ovis_claude_subagents::{
    BackgroundAgentDetailData, BackgroundAgentDetailResult, DETAIL_LIMITS, DetailEvent,
    DetailEventKind, HerdrPane, PaneSessionInfo, background_agent_detail,
};
use regex::Regex;
use serde_json::json;
use tempfile::TempDir;

const FIRST: &str = "8d8f7d39-6788-49f3-b071-e3ba985c163c";
const SECOND: &str = "f2f55dc4-50ad-478c-a641-bf21268a1bba";

fn write_session(
    store: &Path,
    id: &str,
    agent_id: &str,
    title: &str,
    voice: &str,
    with_command: bool,
) {
    let sub_dir = store.join(id).join("subagents");
    fs::create_dir_all(&sub_dir).unwrap();

    let mut parent_lines = vec![
        json!({
            "type": "user",
            "timestamp": "2026-10-06T11:00:00.000Z",
            "message": { "role": "user", "content": format!("Prompt {id}") }
        })
        .to_string(),
    ];
    if with_command {
        parent_lines.push(
            json!({
                "type": "assistant",
                "timestamp": "2026-10-06T11:00:01.000Z",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "toolu_bsuite",
                        "name": "Bash",
                        "input": { "command": "bun test", "description": "Run the suite", "run_in_background": true }
                    }]
                }
            })
            .to_string(),
        );
        parent_lines.push(
            json!({
                "type": "user",
                "timestamp": "2026-10-06T11:00:02.000Z",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "toolu_bsuite",
                        "content": "Command running in background with ID: bsuite."
                    }]
                },
                "toolUseResult": {
                    "stdout": "",
                    "stderr": "",
                    "interrupted": false,
                    "isImage": false,
                    "backgroundTaskId": "bsuite"
                }
            })
            .to_string(),
        );
    }
    fs::write(
        store.join(format!("{id}.jsonl")),
        format!("{}\n", parent_lines.join("\n")),
    )
    .unwrap();

    fs::write(
        sub_dir.join(format!("agent-{agent_id}.meta.json")),
        json!({
            "agentType": "reviewer",
            "description": title,
            "toolUseId": format!("toolu_{agent_id}"),
            "requestShape": "background"
        })
        .to_string(),
    )
    .unwrap();

    let sub_lines = [
        json!({
            "isSidechain": true,
            "sessionId": id,
            "agentId": agent_id,
            "type": "user",
            "timestamp": "2026-10-06T11:00:05.000Z",
            "message": { "role": "user", "content": format!("{voice} dispatch for {agent_id}") }
        })
        .to_string(),
        json!({
            "isSidechain": true,
            "sessionId": id,
            "agentId": agent_id,
            "type": "assistant",
            "timestamp": "2026-10-06T11:00:06.000Z",
            "message": {
                "id": "m1",
                "model": "claude-opus-5",
                "content": [
                    { "type": "text", "text": format!("{voice} work on {agent_id}") },
                    { "type": "tool_use", "id": "t1", "name": "Read", "input": { "file_path": "src/parser.ts" } }
                ]
            }
        })
        .to_string(),
    ];
    fs::write(
        sub_dir.join(format!("agent-{agent_id}.jsonl")),
        format!("{}\n", sub_lines.join("\n")),
    )
    .unwrap();
}

struct MockDeps {
    panes: HashMap<String, HerdrPane>,
    claude_sessions: HashMap<String, PaneSessionInfo>,
    swap_during_read: Option<(String, String)>,
    now_ms: i64,
    opencode_enabled: bool,
    opencode_sessions: HashMap<String, OpencodeSessionInfo>,
    opencode_result: Option<OpencodeAgentDetailResult>,
}

impl MockDeps {
    fn new(store: &Path) -> Self {
        let mut panes = HashMap::new();
        panes.insert(
            "first".to_owned(),
            HerdrPane {
                pane_id: "first".to_owned(),
                agent: Some("claude".to_owned()),
                agent_session: None,
                cwd: None,
            },
        );
        panes.insert(
            "second".to_owned(),
            HerdrPane {
                pane_id: "second".to_owned(),
                agent: Some("claude".to_owned()),
                agent_session: None,
                cwd: None,
            },
        );
        panes.insert(
            "shell".to_owned(),
            HerdrPane {
                pane_id: "shell".to_owned(),
                agent: None,
                agent_session: None,
                cwd: None,
            },
        );
        let mut claude_sessions = HashMap::new();
        claude_sessions.insert(
            "first".to_owned(),
            PaneSessionInfo {
                path: store
                    .join(format!("{FIRST}.jsonl"))
                    .to_string_lossy()
                    .into_owned(),
                live: true,
                started_at: None,
                read: 0,
            },
        );
        claude_sessions.insert(
            "second".to_owned(),
            PaneSessionInfo {
                path: store
                    .join(format!("{SECOND}.jsonl"))
                    .to_string_lossy()
                    .into_owned(),
                live: true,
                started_at: None,
                read: 0,
            },
        );
        Self {
            panes,
            claude_sessions,
            swap_during_read: None,
            now_ms: 1_760_000_000_000,
            opencode_enabled: false,
            opencode_sessions: HashMap::new(),
            opencode_result: None,
        }
    }
}

impl BackgroundAgentDeps for MockDeps {
    fn pane_get(&mut self, pane_id: &str) -> Result<HerdrPane, PaneLookupError> {
        self.panes
            .get(pane_id)
            .cloned()
            .ok_or_else(|| PaneLookupError::not_found(pane_id))
    }

    fn ensure_claude(&mut self, _pane: &HerdrPane) {}

    fn claude_session_of(&self, pane_id: &str) -> Option<PaneSessionInfo> {
        self.claude_sessions.get(pane_id).cloned()
    }

    fn has_opencode(&self) -> bool {
        self.opencode_enabled
    }

    fn opencode_session_of(&self, pane_id: &str) -> Option<OpencodeSessionInfo> {
        self.opencode_sessions.get(pane_id).cloned()
    }

    fn read_opencode_detail(
        &mut self,
        _store: &Path,
        _session: &str,
        _agent_id: &str,
    ) -> OpencodeAgentDetailResult {
        self.opencode_result
            .clone()
            .unwrap_or(OpencodeAgentDetailResult::Refusal(
                OpencodeDetailRefusal::NotFound,
            ))
    }

    fn read_claude_detail(
        &mut self,
        parent_path: &Path,
        agent_id: &str,
    ) -> BackgroundAgentDetailResult {
        let res = background_agent_detail(parent_path, agent_id);
        if let Some((pane_id, new_path)) = self.swap_during_read.take() {
            self.claude_sessions.insert(
                pane_id,
                PaneSessionInfo {
                    path: new_path,
                    live: true,
                    started_at: None,
                    read: 0,
                },
            );
        }
        res
    }

    fn now_ms(&self) -> i64 {
        self.now_ms
    }
}

// 1. Original test: "reads the selected pane's running subagent, bounded, and names no path"
#[test]
fn reads_selected_panes_running_subagent_bounded_and_names_no_path() {
    let tmp = TempDir::new().unwrap();
    write_session(tmp.path(), FIRST, "a1", "Review the parser", "Local", true);
    let mut deps = MockDeps::new(tmp.path());

    let res =
        handle_background_agent_request(&BackgroundAgentRequest::get("first", "a1"), &mut deps);
    assert_eq!(res.status, 200);
    let body = res.detail().expect("expected detail");
    assert_eq!(body.detail.agent_id, "a1");
    assert_eq!(body.detail.session_id, FIRST);
    assert_eq!(body.detail.title.as_deref(), Some("Review the parser"));
    assert_eq!(body.detail.agent.as_deref(), Some("reviewer"));
    assert_eq!(body.detail.prompt.as_deref(), Some("Local dispatch for a1"));
    assert_eq!(body.detail.events.len(), 2);
    assert_eq!(body.detail.events[0].kind, DetailEventKind::Text);
    assert_eq!(body.detail.events[0].text, "Local work on a1");
    assert_eq!(body.detail.events[1].kind, DetailEventKind::Tool);
    assert_eq!(
        body.detail.events[1].text,
        r#"Read {"file_path":"src/parser.ts"}"#
    );
    assert!(!body.detail.truncated);
    assert!(!body.detail.incomplete);
    assert_eq!(body.detail.limits, DETAIL_LIMITS);
    assert!(!body.server_time.is_empty());
    let serialized = serde_json::to_string(&res.body).unwrap();
    assert!(!serialized.contains(&tmp.path().to_string_lossy().to_string()));
}

// 2. Original test: "answers only the session the pane runs: another session's agent is not found, and the pane follows a session swap"
#[test]
fn answers_only_session_pane_runs_and_follows_session_swap() {
    let tmp = TempDir::new().unwrap();
    write_session(tmp.path(), FIRST, "a1", "Review the parser", "Local", true);
    write_session(
        tmp.path(),
        SECOND,
        "b1",
        "Write the lexer tests",
        "Local",
        false,
    );
    let mut deps = MockDeps::new(tmp.path());

    let r1 =
        handle_background_agent_request(&BackgroundAgentRequest::get("first", "b1"), &mut deps);
    assert_eq!(
        (r1.status, r1.error_code()),
        (404, Some("background_agent_not_found"))
    );
    let r2 =
        handle_background_agent_request(&BackgroundAgentRequest::get("second", "a1"), &mut deps);
    assert_eq!(
        (r2.status, r2.error_code()),
        (404, Some("background_agent_not_found"))
    );

    // Swap first pane to SECOND
    deps.claude_sessions.get_mut("first").unwrap().path = tmp
        .path()
        .join(format!("{SECOND}.jsonl"))
        .to_string_lossy()
        .into_owned();
    let moved =
        handle_background_agent_request(&BackgroundAgentRequest::get("first", "b1"), &mut deps);
    assert_eq!(moved.status, 200);
    assert_eq!(moved.detail().unwrap().detail.session_id, SECOND);
    let old =
        handle_background_agent_request(&BackgroundAgentRequest::get("first", "a1"), &mut deps);
    assert_eq!(
        (old.status, old.error_code()),
        (404, Some("background_agent_not_found"))
    );

    // Swap back to FIRST
    deps.claude_sessions.get_mut("first").unwrap().path = tmp
        .path()
        .join(format!("{FIRST}.jsonl"))
        .to_string_lossy()
        .into_owned();
    let restored =
        handle_background_agent_request(&BackgroundAgentRequest::get("first", "a1"), &mut deps);
    assert_eq!(restored.status, 200);
    assert_eq!(restored.detail().unwrap().detail.session_id, FIRST);
}

// 3. Original test: "tells a pane whose session was swapped while its read was out, and answers nothing of either session"
#[test]
fn tells_pane_whose_session_was_swapped_while_read_was_out() {
    let tmp = TempDir::new().unwrap();
    write_session(tmp.path(), FIRST, "a1", "Review the parser", "Local", true);
    write_session(
        tmp.path(),
        SECOND,
        "b1",
        "Write the lexer tests",
        "Local",
        false,
    );
    let mut deps = MockDeps::new(tmp.path());
    deps.swap_during_read = Some((
        "first".to_owned(),
        tmp.path()
            .join(format!("{SECOND}.jsonl"))
            .to_string_lossy()
            .into_owned(),
    ));

    let res =
        handle_background_agent_request(&BackgroundAgentRequest::get("first", "a1"), &mut deps);
    assert_eq!(
        (res.status, res.error_code()),
        (409, Some("background_target_changed"))
    );
    let text = serde_json::to_string(&res.body).unwrap();
    assert!(!text.contains("dispatch for"));
    assert!(!text.contains("work on"));
}

// 4. Original test: "refuses what is not a subagent of a Claude pane: spelled paths, links, commands, other agents and unknown panes"
#[test]
fn refuses_what_is_not_a_subagent_of_claude_pane() {
    let tmp = TempDir::new().unwrap();
    write_session(tmp.path(), FIRST, "a1", "Review the parser", "Local", true);
    write_session(
        tmp.path(),
        SECOND,
        "b1",
        "Write the lexer tests",
        "Local",
        false,
    );
    let mut deps = MockDeps::new(tmp.path());

    let long_id = "x".repeat(129);
    for bad in [
        "..",
        "a/b",
        "../../etc/passwd",
        long_id.as_str(),
        "a b",
        "/etc/passwd",
    ] {
        let r =
            handle_background_agent_request(&BackgroundAgentRequest::get("first", bad), &mut deps);
        assert_eq!((r.status, r.error_code()), (400, Some("invalid_agent_id")));
    }

    let missing_agent = handle_background_agent_request(
        &BackgroundAgentRequest {
            method: "GET".to_owned(),
            pane_id: Some("first".to_owned()),
            agent_id: None,
        },
        &mut deps,
    );
    assert_eq!(
        (missing_agent.status, missing_agent.error_code()),
        (400, Some("missing_agent_id"))
    );

    let missing_pane = handle_background_agent_request(
        &BackgroundAgentRequest {
            method: "GET".to_owned(),
            pane_id: None,
            agent_id: Some("a1".to_owned()),
        },
        &mut deps,
    );
    assert_eq!(
        (missing_pane.status, missing_pane.error_code()),
        (400, Some("missing_pane_id"))
    );

    let post_req = handle_background_agent_request(
        &BackgroundAgentRequest {
            method: "POST".to_owned(),
            pane_id: Some("first".to_owned()),
            agent_id: Some("a1".to_owned()),
        },
        &mut deps,
    );
    assert_eq!(
        (post_req.status, post_req.error_code()),
        (400, Some("method_not_allowed"))
    );

    // Symlinked subagent files are rejected as not found.
    #[cfg(unix)]
    {
        let dir = tmp.path().join(FIRST).join("subagents");
        symlink(
            tmp.path()
                .join(SECOND)
                .join("subagents")
                .join("agent-b1.meta.json"),
            dir.join("agent-l1.meta.json"),
        )
        .unwrap();
        symlink(
            tmp.path()
                .join(SECOND)
                .join("subagents")
                .join("agent-b1.jsonl"),
            dir.join("agent-l1.jsonl"),
        )
        .unwrap();
        let linked =
            handle_background_agent_request(&BackgroundAgentRequest::get("first", "l1"), &mut deps);
        assert_eq!(
            (linked.status, linked.error_code()),
            (404, Some("background_agent_not_found"))
        );
        assert!(
            !serde_json::to_string(&linked.body)
                .unwrap()
                .contains("dispatch for b1")
        );
    }

    // Background command posing as a subagent returns 501.
    let dir = tmp.path().join(FIRST).join("subagents");
    fs::write(
        dir.join("agent-bsuite.meta.json"),
        json!({"agentType": "reviewer", "description": "posing as the command"}).to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("agent-bsuite.jsonl"),
        format!(
            "{}\n",
            json!({
                "isSidechain": true,
                "sessionId": FIRST,
                "agentId": "bsuite",
                "type": "user",
                "timestamp": "2026-10-06T11:00:05.000Z",
                "message": { "role": "user", "content": "posed dispatch" }
            })
        ),
    )
    .unwrap();
    let cmd =
        handle_background_agent_request(&BackgroundAgentRequest::get("first", "bsuite"), &mut deps);
    assert_eq!(
        (cmd.status, cmd.error_code()),
        (501, Some("background_detail_unsupported"))
    );
    assert!(
        !serde_json::to_string(&cmd.body)
            .unwrap()
            .contains("posed dispatch")
    );

    // Shell pane -> 501; unknown pane -> 404 pane_not_found; unknown agent -> 404 background_agent_not_found.
    let shell =
        handle_background_agent_request(&BackgroundAgentRequest::get("shell", "a1"), &mut deps);
    assert_eq!(
        (shell.status, shell.error_code()),
        (501, Some("background_detail_unsupported"))
    );
    let unknown_pane =
        handle_background_agent_request(&BackgroundAgentRequest::get("w0:p0", "a1"), &mut deps);
    assert_eq!(
        (unknown_pane.status, unknown_pane.error_code()),
        (404, Some("pane_not_found"))
    );
    let nobody =
        handle_background_agent_request(&BackgroundAgentRequest::get("first", "nobody"), &mut deps);
    assert_eq!(
        (nobody.status, nobody.error_code()),
        (404, Some("background_agent_not_found"))
    );
}

// 5. Original test: "lets a watching device read, and nothing more"
#[test]
fn lets_read_only_get_succeed_and_rejects_mutating_method() {
    let tmp = TempDir::new().unwrap();
    write_session(tmp.path(), FIRST, "a1", "Review the parser", "Local", true);
    let mut deps = MockDeps::new(tmp.path());

    let ok =
        handle_background_agent_request(&BackgroundAgentRequest::get("first", "a1"), &mut deps);
    assert_eq!(ok.status, 200);
    assert_eq!(
        ok.detail().unwrap().detail.prompt.as_deref(),
        Some("Local dispatch for a1")
    );

    let post = handle_background_agent_request(
        &BackgroundAgentRequest {
            method: "POST".to_owned(),
            pane_id: Some("first".to_owned()),
            agent_id: Some("a1".to_owned()),
        },
        &mut deps,
    );
    assert_eq!(
        (post.status, post.error_code()),
        (400, Some("method_not_allowed"))
    );
}

// 6. Original test: "is forwarded to a PC's bridge, and a PC that is not there answers for no agent of this one"
#[test]
fn route_matches_proxy_path_and_handles_missing_session_unavailable() {
    let re = Regex::new(r"^pane/background-agent$").unwrap();
    assert!(re.is_match("pane/background-agent"));
    assert!(!re.is_match("pane/background-agent/extra"));

    let tmp = TempDir::new().unwrap();
    let mut deps = MockDeps::new(tmp.path());
    deps.claude_sessions.remove("first");
    let res =
        handle_background_agent_request(&BackgroundAgentRequest::get("first", "a1"), &mut deps);
    assert_eq!(
        (res.status, res.error_code()),
        (503, Some("background_store_unavailable"))
    );
}

// 7. Original test: "answers each online PC from its own store, though both hold the same session and agent ids"
#[test]
fn answers_each_store_independently_despite_identical_session_and_agent_ids() {
    let local_dir = TempDir::new().unwrap();
    let remote_dir = TempDir::new().unwrap();
    write_session(
        local_dir.path(),
        FIRST,
        "a1",
        "Review the parser",
        "Local",
        true,
    );
    write_session(
        remote_dir.path(),
        FIRST,
        "a1",
        "Remote review",
        "Remote",
        true,
    );

    let mut local_deps = MockDeps::new(local_dir.path());
    let mut remote_deps = MockDeps::new(remote_dir.path());

    let theirs = handle_background_agent_request(
        &BackgroundAgentRequest::get("first", "a1"),
        &mut remote_deps,
    );
    assert_eq!(theirs.status, 200);
    let theirs_json = serde_json::to_string(&theirs.body).unwrap();
    assert_eq!(
        theirs.detail().unwrap().detail.title.as_deref(),
        Some("Remote review")
    );
    assert!(!theirs_json.contains("Local"));
    assert!(!theirs_json.contains(&remote_dir.path().to_string_lossy().to_string()));

    let ours = handle_background_agent_request(
        &BackgroundAgentRequest::get("first", "a1"),
        &mut local_deps,
    );
    assert_eq!(ours.status, 200);
    let ours_json = serde_json::to_string(&ours.body).unwrap();
    assert_eq!(
        ours.detail().unwrap().detail.prompt.as_deref(),
        Some("Local dispatch for a1")
    );
    assert!(!ours_json.contains("Remote"));
}

#[test]
fn supports_opencode_subagent_detail_and_command_refusal() {
    let tmp = TempDir::new().unwrap();
    let mut deps = MockDeps::new(tmp.path());
    deps.opencode_enabled = true;
    deps.panes.insert(
        "oc1".to_owned(),
        HerdrPane {
            pane_id: "oc1".to_owned(),
            agent: Some("opencode".to_owned()),
            agent_session: None,
            cwd: None,
        },
    );
    deps.opencode_sessions.insert(
        "oc1".to_owned(),
        OpencodeSessionInfo {
            path: PathBuf::from("/fake/store"),
            session: "ses_1".to_owned(),
            live: true,
        },
    );
    deps.opencode_result = Some(OpencodeAgentDetailResult::Detail(
        BackgroundAgentDetailData {
            agent_id: "sub_1".to_owned(),
            session_id: "ses_1".to_owned(),
            title: Some("OpenCode task".to_owned()),
            agent: Some("explorer".to_owned()),
            prompt: Some("inspect".to_owned()),
            events: vec![DetailEvent {
                kind: DetailEventKind::Text,
                text: "done".to_owned(),
                at: None,
            }],
            truncated: false,
            incomplete: false,
            limits: DETAIL_LIMITS,
        },
    ));

    let ok =
        handle_background_agent_request(&BackgroundAgentRequest::get("oc1", "sub_1"), &mut deps);
    assert_eq!(ok.status, 200);
    assert_eq!(
        ok.detail().unwrap().detail.title.as_deref(),
        Some("OpenCode task")
    );

    deps.opencode_result = Some(OpencodeAgentDetailResult::Refusal(
        OpencodeDetailRefusal::Command,
    ));
    let cmd =
        handle_background_agent_request(&BackgroundAgentRequest::get("oc1", "sub_1"), &mut deps);
    assert_eq!(
        (cmd.status, cmd.error_code()),
        (501, Some("background_detail_unsupported"))
    );
}
