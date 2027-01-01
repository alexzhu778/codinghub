use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use ovis_approvals_ext::codex_status::ServedStatus;
use ovis_approvals_ext::types::PaneContext as ExtPaneContext;
use ovis_conversation_and_ledgers::protocol::PaneContext;
use ovis_herdr_layout::types::PlanSummary;
use ovis_pane_state::types::{AgentSessionInfo, AgentStatus, HerdrPane};
use ovis_workspace_readers::session_plan::{SessionPlanDeps, SessionPlans, rollout_thread};
use ovis_workspace_readers::session_plan_reader::{
    PlanBudget, PlanSource, forget_plans, read_plan,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn at(minute: u32) -> String {
    format!("2026-10-07T00:{minute:02}:00.000Z")
}

struct JsonlFile {
    _dir: TempDir,
    path: PathBuf,
}

impl JsonlFile {
    fn new(name: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(name);
        fs::write(&path, "").unwrap();
        Self { _dir: dir, path }
    }

    fn add(&self, value: Value) {
        let mut f = OpenOptions::new().append(true).open(&self.path).unwrap();
        writeln!(f, "{value}").unwrap();
    }

    fn append_raw(&self, text: &str) {
        let mut f = OpenOptions::new().append(true).open(&self.path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    fn path_str(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

struct ClaudeFixture {
    file: JsonlFile,
    next_id: usize,
}

impl ClaudeFixture {
    fn new() -> Self {
        Self {
            file: JsonlFile::new("claude.jsonl"),
            next_id: 0,
        }
    }

    fn path(&self) -> &Path {
        &self.file.path
    }

    fn path_str(&self) -> String {
        self.file.path_str()
    }

    fn add(&self, value: Value) {
        self.file.add(value);
    }

    fn create(&mut self, subject: &str, minute: u32, active_form: Option<&str>) -> String {
        self.next_id += 1;
        let id = self.next_id.to_string();
        let tool_id = format!("toolu_{id}");
        let mut input = json!({ "subject": subject });
        if let Some(af) = active_form {
            input["activeForm"] = json!(af);
        }
        self.file.add(json!({
            "type": "assistant",
            "timestamp": at(minute),
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": tool_id,
                    "name": "TaskCreate",
                    "input": input
                }]
            }
        }));
        self.file.add(json!({
            "type": "user",
            "timestamp": at(minute),
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": tool_id,
                    "content": format!("Task #{id} created successfully: {subject}")
                }]
            },
            "toolUseResult": { "task": { "id": id, "subject": subject } }
        }));
        id
    }

    fn update(&mut self, task_id: &str, status: &str, minute: u32) {
        self.next_id += 1;
        let tool_id = format!("toolu_u{}", self.next_id);
        self.file.add(json!({
            "type": "assistant",
            "timestamp": at(minute),
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": tool_id,
                    "name": "TaskUpdate",
                    "input": { "taskId": task_id, "status": status }
                }]
            }
        }));
        self.file.add(json!({
            "type": "user",
            "timestamp": at(minute),
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": tool_id,
                    "content": format!("Updated task #{task_id}")
                }]
            }
        }));
    }
}

fn pane(pane_id: &str, agent: &str, session: &str) -> HerdrPane {
    HerdrPane {
        pane_id: pane_id.to_owned(),
        workspace_id: String::new(),
        tab_id: String::new(),
        focused: false,
        cwd: Some("/w".to_owned()),
        foreground_cwd: None,
        agent: Some(agent.to_owned()),
        agent_status: AgentStatus::Idle,
        agent_session: Some(AgentSessionInfo {
            agent: agent.to_owned(),
            kind: "id".to_owned(),
            source: "test".to_owned(),
            value: session.to_owned(),
        }),
        agent_kind: None,
        agent_message: None,
    }
}

#[derive(Default)]
struct MockDeps {
    claude: Option<String>,
    claude_pane: Option<String>,
    codex: Option<String>,
    codex_lookups: Vec<String>,
    served: Option<ServedStatus>,
    window: Option<u64>,
    window_asked: Vec<(String, Option<String>)>,
    changes: Vec<(String, Option<PlanSummary>)>,
    contexts: Vec<(String, Option<PaneContext>)>,
    now_ms: u64,
}

impl SessionPlanDeps for MockDeps {
    fn claude_path(&mut self, pane_id: &str) -> Option<String> {
        if let Some(ref only) = self.claude_pane
            && only != pane_id
        {
            return None;
        }
        self.claude.clone()
    }

    fn codex_path(&mut self, pane: &HerdrPane) -> Option<String> {
        let sess = pane
            .agent_session
            .as_ref()
            .map(|s| s.value.clone())
            .unwrap_or_default();
        self.codex_lookups.push(sess);
        self.codex.clone()
    }

    fn codex_served(&mut self, _pane_id: &str) -> Option<ServedStatus> {
        self.served.clone()
    }

    fn on_change(&mut self, pane_id: &str, summary: Option<PlanSummary>) {
        self.changes.push((pane_id.to_owned(), summary));
    }

    fn on_context(&mut self, pane_id: &str, context: Option<PaneContext>) {
        self.contexts.push((pane_id.to_owned(), context));
    }

    fn claude_window(&mut self, transcript_path: &str, model: Option<&str>) -> Option<u64> {
        self.window_asked
            .push((transcript_path.to_owned(), model.map(str::to_owned)));
        self.window
    }

    fn now(&self) -> u64 {
        self.now_ms
    }
}

#[test]
fn claude_context_tracks_main_session_only_and_clears_on_shell_or_session_change() {
    let s = ClaudeFixture::new();
    let mut plans = SessionPlans::new(MockDeps {
        claude: Some(s.path_str()),
        claude_pane: Some("p1".to_owned()),
        ..MockDeps::default()
    });
    let request = |input: u64, sidechain: bool| {
        let mut msg = json!({
            "type": "assistant",
            "timestamp": at(1),
            "message": {
                "role": "assistant",
                "model": "claude-opus-5-5",
                "content": [{ "type": "text", "text": "ok" }],
                "usage": {
                    "input_tokens": input,
                    "cache_creation_input_tokens": 1000,
                    "cache_read_input_tokens": 1000
                }
            }
        });
        if sidechain {
            msg["isSidechain"] = json!(true);
        }
        s.add(msg);
    };

    request(240_000, false);
    plans.refresh(&[pane("p1", "claude", "A")]);
    plans.poll();
    assert_eq!(
        plans.context_of("p1"),
        Some(PaneContext {
            used: 242_000,
            window: Some(1_000_000),
        })
    );
    assert_eq!(plans.deps().contexts.len(), 1);

    request(5_000, true);
    plans.poll();
    assert_eq!(plans.deps().contexts.len(), 1);

    request(98_000, false);
    plans.poll();
    assert_eq!(
        plans.context_of("p1"),
        Some(PaneContext {
            used: 100_000,
            window: Some(1_000_000),
        })
    );

    // Session change clears context immediately before poll
    plans.refresh(&[pane("p1", "claude", "B")]);
    assert_eq!(plans.context_of("p1"), None);
    assert_eq!(plans.deps().contexts.last().unwrap().1, None);

    // Switching to shell clears context
    plans.poll();
    assert!(plans.context_of("p1").is_some());
    plans.refresh(&[pane("p1", "shell", "B")]);
    assert_eq!(plans.context_of("p1"), None);
}

#[test]
fn claude_window_capture_and_model_switch_command() {
    let s = ClaudeFixture::new();
    s.add(json!({
        "type": "assistant",
        "timestamp": at(1),
        "message": {
            "role": "assistant",
            "model": "claude-opus-5-5",
            "content": [{ "type": "text", "text": "ok" }],
            "usage": { "input_tokens": 30_000 }
        }
    }));
    let mut plans = SessionPlans::new(MockDeps {
        claude: Some(s.path_str()),
        ..MockDeps::default()
    });
    plans.refresh(&[pane("p1", "claude", "s1")]);
    plans.poll();
    assert_eq!(
        plans.context_of("p1"),
        Some(PaneContext {
            used: 30_000,
            window: None,
        })
    );

    plans.deps_mut().window = Some(200_000);
    plans.poll();
    assert_eq!(
        plans.context_of("p1"),
        Some(PaneContext {
            used: 30_000,
            window: Some(200_000),
        })
    );
    assert_eq!(
        plans.deps().window_asked.last().unwrap(),
        &(s.path_str(), Some("claude-opus-5-5".to_owned()))
    );

    s.add(json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": "<local-command-stdout>Set model to `Sonnet 5.5` for this session only</local-command-stdout>"
        }
    }));
    plans.poll();
    assert_eq!(
        plans.deps().window_asked.last().unwrap(),
        &(s.path_str(), Some("claude-sonnet-5-5".to_owned()))
    );
}

const CLAUDE_REWIND_FORK_LINES: &[&str] = &[
    r#"{"parentUuid":null,"isSidechain":false,"type":"user","message":{"role":"user","content":"apple"},"uuid":"6bd0ae1b-8e17-42fa-8e3a-5a21c6f48a82","timestamp":"2026-10-20T10:00:00.000Z"}"#,
    r#"{"parentUuid":"6bd0ae1b-8e17-42fa-8e3a-5a21c6f48a82","isSidechain":false,"message":{"role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"text","text":"Apple noted."}],"usage":{"input_tokens":3,"output_tokens":2}},"type":"assistant","uuid":"0aae34c9-9701-4b22-83c2-49c642d3989e","timestamp":"2026-10-20T10:00:02.000Z"}"#,
    r#"{"parentUuid":"0aae34c9-9701-4b22-83c2-49c642d3989e","isSidechain":false,"type":"user","message":{"role":"user","content":"banana"},"uuid":"586f872f-ea3b-469f-8fe2-f647b00fdedc","timestamp":"2026-10-20T10:00:10.000Z"}"#,
    r#"{"parentUuid":"586f872f-ea3b-469f-8fe2-f647b00fdedc","isSidechain":false,"message":{"role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"text","text":"Banana noted."}],"usage":{"input_tokens":3,"output_tokens":2}},"type":"assistant","uuid":"ef37de06-3e64-4d57-924e-d5a3aa6a6217","timestamp":"2026-10-20T10:00:12.000Z"}"#,
    r#"{"parentUuid":null,"isSidechain":false,"type":"user","message":{"role":"user","content":"cherry"},"uuid":"d7d53ff5-d61a-4b8d-9a2b-b305f28e7ebc","timestamp":"2026-10-20T13:34:19.739Z"}"#,
    r#"{"parentUuid":"d7d53ff5-d61a-4b8d-9a2b-b305f28e7ebc","isSidechain":false,"type":"assistant","uuid":"235fd77b-61ea-40a5-99b4-a1517f4e23fc","timestamp":"2026-10-20T13:34:19.995Z","message":{"model":"<synthetic>","role":"assistant","usage":{"input_tokens":0,"output_tokens":0},"content":[{"type":"text","text":"Invalid API key"}]}}"#,
];

#[test]
fn claude_rewind_fork_clears_abandoned_figure() {
    let f = JsonlFile::new("rewind.jsonl");
    let fork = CLAUDE_REWIND_FORK_LINES
        .iter()
        .position(|l| l.contains("\"content\":\"cherry\""))
        .unwrap();
    f.append_raw(&format!(
        "{}\n",
        CLAUDE_REWIND_FORK_LINES[..fork].join("\n")
    ));

    let mut plans = SessionPlans::new(MockDeps {
        claude: Some(f.path_str()),
        window: Some(200_000),
        ..MockDeps::default()
    });
    plans.refresh(&[pane("p1", "claude", "s1")]);
    plans.poll();
    assert_eq!(
        plans.context_of("p1"),
        Some(PaneContext {
            used: 3,
            window: Some(200_000),
        })
    );

    f.append_raw(&format!(
        "{}\n",
        CLAUDE_REWIND_FORK_LINES[fork..].join("\n")
    ));
    plans.poll();
    assert_eq!(plans.context_of("p1"), None);
    assert_eq!(plans.deps().contexts.last().unwrap().1, None);
}

#[test]
fn claude_rewind_reverts_to_ancestor_figure_and_updates_on_next_answer() {
    let f = JsonlFile::new("rewind2.jsonl");
    let user = |uuid: &str, parent: Option<&str>, content: &str| {
        f.add(json!({
            "type": "user", "uuid": uuid, "parentUuid": parent, "isSidechain": false,
            "message": { "role": "user", "content": content }
        }));
    };
    let answer = |uuid: &str, parent: &str, input: u64| {
        f.add(json!({
            "type": "assistant", "uuid": uuid, "parentUuid": parent, "isSidechain": false,
            "message": { "role": "assistant", "model": "claude-opus-5-5", "content": [{ "type": "text", "text": "ok" }], "usage": { "input_tokens": input } }
        }));
    };
    user("u1", None, "one");
    answer("a1", "u1", 10_000);
    user("u2", Some("a1"), "two");
    answer("a2", "u2", 50_000);
    f.add(json!({ "type": "system", "subtype": "turn_duration", "uuid": "s2", "parentUuid": "a2", "isSidechain": false }));

    let mut plans = SessionPlans::new(MockDeps {
        claude: Some(f.path_str()),
        window: Some(200_000),
        ..MockDeps::default()
    });
    plans.refresh(&[pane("p1", "claude", "s1")]);
    plans.poll();
    assert_eq!(plans.context_of("p1").unwrap().used, 50_000);

    user("u3", Some("s2"), "three");
    plans.poll();
    assert_eq!(plans.context_of("p1").unwrap().used, 50_000);

    user("u4", Some("a1"), "two again");
    plans.poll();
    assert_eq!(
        plans.context_of("p1"),
        Some(PaneContext {
            used: 10_000,
            window: Some(200_000),
        })
    );

    answer("a4", "u4", 12_000);
    plans.poll();
    assert_eq!(
        plans.context_of("p1"),
        Some(PaneContext {
            used: 12_000,
            window: Some(200_000),
        })
    );
}

#[test]
fn claude_command_echo_fork_and_1m_window_retention() {
    let f = JsonlFile::new("echo.jsonl");
    let echo = |uuid: &str, parent: &str, content: &str| {
        f.add(json!({ "type": "system", "subtype": "local_command", "uuid": uuid, "parentUuid": parent, "isSidechain": false, "content": content }));
    };
    f.add(json!({ "type": "user", "uuid": "u1", "parentUuid": null, "message": { "role": "user", "content": "one" } }));
    f.add(json!({ "type": "assistant", "uuid": "a1", "parentUuid": "u1", "message": { "role": "assistant", "model": "claude-opus-5-5", "content": [], "usage": { "input_tokens": 30_000 } } }));
    echo(
        "c1",
        "u1",
        "<command-name>/context</command-name>\n<command-message>context</command-message>\n<command-args></command-args>",
    );
    echo(
        "o1",
        "c1",
        "<local-command-stdout>ok</local-command-stdout>",
    );

    let mut plans = SessionPlans::new(MockDeps {
        claude: Some(f.path_str()),
        window: Some(200_000),
        ..MockDeps::default()
    });
    plans.refresh(&[pane("p1", "claude", "s1")]);
    plans.poll();
    assert_eq!(plans.context_of("p1"), None);

    f.add(json!({ "type": "user", "uuid": "u2", "parentUuid": "a1", "message": { "role": "user", "content": "two" } }));
    plans.poll();
    assert_eq!(
        plans.context_of("p1"),
        Some(PaneContext {
            used: 30_000,
            window: Some(200_000),
        })
    );

    echo("c2", "u1", "<command-name>/context</command-name>");
    echo(
        "o2",
        "c2",
        "<local-command-stdout>ok</local-command-stdout>",
    );
    f.add(json!({ "type": "system", "subtype": "turn_duration", "uuid": "s2", "parentUuid": "a1", "isSidechain": false }));
    f.add(json!({ "type": "user", "uuid": "u3", "parentUuid": "o2", "message": { "role": "user", "content": "three" } }));
    plans.poll();
    assert_eq!(plans.context_of("p1"), None);

    // 1M window does not carry across a rewind to root
    let f2 = JsonlFile::new("rewind1m.jsonl");
    f2.add(json!({ "type": "user", "uuid": "u1", "parentUuid": null, "message": { "role": "user", "content": "one" } }));
    f2.add(json!({ "type": "assistant", "uuid": "a1", "parentUuid": "u1", "message": { "role": "assistant", "model": "claude-opus-5-5", "content": [], "usage": { "input_tokens": 250_000 } } }));
    f2.add(json!({ "type": "user", "uuid": "u2", "parentUuid": null, "message": { "role": "user", "content": "again" } }));
    f2.add(json!({ "type": "assistant", "uuid": "a2", "parentUuid": "u2", "message": { "role": "assistant", "model": "claude-opus-5-5", "content": [], "usage": { "input_tokens": 10_000 } } }));
    let mut plans2 = SessionPlans::new(MockDeps {
        claude: Some(f2.path_str()),
        ..MockDeps::default()
    });
    plans2.refresh(&[pane("p1", "claude", "s1")]);
    plans2.poll();
    assert_eq!(
        plans2.context_of("p1"),
        Some(PaneContext {
            used: 10_000,
            window: None,
        })
    );
}

#[test]
fn codex_context_and_served_status_override() {
    let thread = "01a210a7-62bd-79a2-9c7b-0c09d625d336";
    let f = JsonlFile::new(&format!(
        "rollout-2026-11-25T12-00-00-{thread}_01a210a7-a189-7bb0-9115-c46322038d80.jsonl"
    ));
    assert_eq!(rollout_thread(&f.path_str()).as_deref(), Some(thread));
    f.add(json!({
        "timestamp": at(1),
        "type": "event_msg",
        "payload": {
            "type": "token_count",
            "info": { "model_context_window": 475_000, "last_token_usage": { "total_tokens": 12_000 } }
        }
    }));

    let mut plans = SessionPlans::new(MockDeps {
        codex: Some(f.path_str()),
        ..MockDeps::default()
    });
    plans.refresh(&[pane("p2", "codex", "t1")]);
    plans.poll();
    assert_eq!(
        plans.context_of("p2"),
        Some(PaneContext {
            used: 12_000,
            window: Some(475_000),
        })
    );

    plans.deps_mut().served = Some(ServedStatus {
        thread_id: thread.to_owned(),
        context: Some(ExtPaneContext {
            used: 12_955.0,
            window: Some(475_000.0),
        }),
        model: None,
        settings: None,
    });
    plans.served_changed("p2");
    assert_eq!(
        plans.context_of("p2"),
        Some(PaneContext {
            used: 12_955,
            window: Some(475_000),
        })
    );

    // Mismatched thread falls back to rollout
    plans.deps_mut().served = Some(ServedStatus {
        thread_id: "01a210a7-aa30-7f42-9a96-97d456dfe544".to_owned(),
        context: Some(ExtPaneContext {
            used: 99.0,
            window: Some(475_000.0),
        }),
        model: None,
        settings: None,
    });
    plans.served_changed("p2");
    assert_eq!(plans.context_of("p2").unwrap().used, 12_000);

    // Clearing served status falls back to rollout
    plans.deps_mut().served = None;
    plans.served_changed("p2");
    assert_eq!(plans.context_of("p2").unwrap().used, 12_000);
}

#[test]
fn summary_progress_session_changes_ensure_and_stop() {
    let mut s = ClaudeFixture::new();
    let a = s.create("One", 1, Some("Doing one"));
    s.create("Two", 1, None);
    let mut plans = SessionPlans::new(MockDeps {
        claude: Some(s.path_str()),
        claude_pane: Some("p1".to_owned()),
        ..MockDeps::default()
    });

    plans.refresh(&[
        pane("p1", "claude", "s1"),
        pane("p2", "codex", "t1"),
        pane("p3", "shell", "s1"),
    ]);
    assert!(plans.deps().changes.is_empty());
    assert_eq!(plans.plan_of(Some(&pane("p1", "claude", "s1"))), None);

    plans.poll();
    assert_eq!(
        plans.deps().changes,
        vec![(
            "p1".to_owned(),
            Some(PlanSummary {
                done: 0,
                total: 2,
                current: None,
            })
        )]
    );
    assert_eq!(plans.deps().codex_lookups, vec!["t1"]);

    s.update(&a, "in_progress", 2);
    // plan_of reads nothing before poll
    assert_eq!(
        plans.plan_of(Some(&pane("p1", "claude", "s1"))).unwrap()[0].status,
        "pending"
    );
    plans.poll();
    plans.poll();
    assert_eq!(plans.deps().changes.len(), 2);
    assert_eq!(
        plans.deps().changes.last().unwrap().1,
        Some(PlanSummary {
            done: 0,
            total: 2,
            current: Some("Doing one".to_owned()),
        })
    );
    assert_eq!(plans.plan_of(None), None);
    assert_eq!(plans.plan_of(Some(&pane("p1", "claude", "s2"))), None);

    // Refresh with same session does not re-lookup codex
    plans.refresh(&[pane("p1", "claude", "s1"), pane("p2", "codex", "t1")]);
    assert_eq!(plans.deps().codex_lookups, vec!["t1"]);

    // Session change re-looks up codex
    plans.refresh(&[pane("p1", "shell", "s1"), pane("p2", "codex", "t2")]);
    assert_eq!(plans.deps().codex_lookups, vec!["t1", "t2"]);
    assert_eq!(plans.summary_of("p1"), None);

    // ensure(asked=true) keeps lookup for unseen pane
    let f = JsonlFile::new("rollout.jsonl");
    plans.deps_mut().codex = Some(f.path_str());
    plans.refresh(&[]);
    let p3 = pane("p3", "codex", "t3");
    plans.ensure(&p3, true);
    assert!(plans.known(&p3));
    assert!(!plans.known(&pane("p3", "codex", "t4")));

    // stop prevents further codex lookups
    let before = plans.deps().codex_lookups.len();
    plans.stop();
    plans.refresh(&[pane("p4", "codex", "t5")]);
    assert_eq!(plans.deps().codex_lookups.len(), before);
}

#[test]
fn read_plan_partial_line_and_code_mode_exclusions() {
    forget_plans();
    let mut s = ClaudeFixture::new();
    s.create("One", 1, None);
    s.file.append_raw(r#"{"type":"assistant","timestamp":"2026-10-07T00:09:00.000Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_z","name":"TaskCreate","input":{"subject":"Two"}}]}}"#);
    let mut budget = PlanBudget::default();
    let first: Vec<String> = read_plan(PlanSource::ClaudeTranscript, s.path(), &mut budget)
        .unwrap()
        .into_iter()
        .map(|st| format!("{}:{}:{}", st.id, st.status, st.blocked_by.join(",")))
        .collect();
    assert_eq!(first, vec!["1:pending:"]);

    s.file.append_raw(&format!(
        "\n{}\n",
        json!({
            "type": "user",
            "timestamp": at(9),
            "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_z", "content": "Task #2 created successfully: Two" }] },
            "toolUseResult": { "task": { "id": "2", "subject": "Two" } }
        })
    ));
    let mut budget2 = PlanBudget::default();
    let second: Vec<String> = read_plan(PlanSource::ClaudeTranscript, s.path(), &mut budget2)
        .unwrap()
        .into_iter()
        .map(|st| format!("{}:{}:{}", st.id, st.status, st.blocked_by.join(",")))
        .collect();
    assert_eq!(second, vec!["1:pending:", "2:pending:"]);

    // Codex code-mode output and patches mentioning update_plan are ignored
    let f = JsonlFile::new("rollout.jsonl");
    f.add(json!({ "timestamp": at(1), "type": "response_item", "payload": { "type": "custom_tool_call", "status": "completed", "call_id": "c1", "name": "apply_patch", "input": "+ tools.update_plan({plan:[{step:'fixture',status:'completed'}]})" } }));
    f.add(json!({ "timestamp": at(1), "type": "response_item", "payload": { "type": "custom_tool_call", "status": "completed", "call_id": "c2", "name": "exec", "input": "await tools.update_plan({plan:[{step:'real',status:'pending'}]});" } }));
    f.add(json!({ "timestamp": at(2), "type": "response_item", "payload": { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "tools.update_plan({plan:[{step:'output',status:'pending'}]})" }] } }));
    let mut b3 = PlanBudget::default();
    assert_eq!(
        read_plan(PlanSource::CodexTranscript, &f.path, &mut b3),
        None
    );
}
