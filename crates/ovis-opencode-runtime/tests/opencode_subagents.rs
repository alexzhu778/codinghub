//! 1:1 port of Ovis `server/opencode-subagents.test.ts` plus coverage for
//! `opencode_agent_detail` and the 9-engine pruning invariant.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ovis_opencode_runtime::{
    DETAIL_LIMITS, DetailEventKind, DetailKind, InMemoryMessageRow, InMemoryOpenCodeStore,
    InMemorySessionRow, InMemoryStoreRegistry, OpenCodeAgentSession, OpenCodePane,
    OpencodeAgentDetailRefusal, OpencodeAgentDetailResult, OpencodeSubagentDeps,
    OpencodeSubagentState, OpencodeSubagentStatus, PaneSessionBinding, RUNNING_LIMIT,
    SUBAGENT_PAGE, TaskStatus, format_iso_timestamp, is_supported_engine, opencode_agent_detail,
    opencode_subagent_state, paged_state, read_subagents,
};
use serde_json::{Value, json};

const NOW: i64 = 1_792_843_200_000; // 2026-10-24T12:00:00Z
const MIN: i64 = 60_000;

struct FixtureStore {
    path: String,
    parent: String,
    opencode_ids: bool,
    registry: InMemoryStoreRegistry,
    store: Arc<Mutex<InMemoryOpenCodeStore>>,
    seqs: HashMap<String, i64>,
    rows: u64,
}

#[derive(Default)]
struct SessionExtra<'a> {
    parent: Option<Option<&'a str>>,
    title: Option<Option<&'a str>>,
    agent: Option<&'a str>,
    model: Option<&'a str>,
    archived: Option<i64>,
}

impl FixtureStore {
    fn new(parent: &str, opencode_ids: bool) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let idx = COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
        let path = format!("mem://opencode-{idx}.db");
        let store = Arc::new(Mutex::new(InMemoryOpenCodeStore::new()));
        let registry = InMemoryStoreRegistry::new();
        registry.register(path.clone(), Arc::clone(&store));

        let mut f = Self {
            path,
            parent: parent.to_string(),
            opencode_ids,
            registry,
            store,
            seqs: HashMap::new(),
            rows: 0,
        };
        f.session(
            parent,
            NOW - 60 * MIN,
            SessionExtra {
                parent: Some(None),
                title: Some(Some("Parent")),
                agent: Some("build"),
                ..Default::default()
            },
        );
        f
    }

    fn opencode_id(&mut self, ms: i64) -> String {
        self.rows += 1;
        let v = ((ms as u64).wrapping_mul(0x1000).wrapping_add(self.rows)) & 0xffff_ffff_ffff;
        format!("msg_{v:012x}AbCdEfGhIjKlMn")
    }

    fn plain_id(&mut self) -> String {
        self.rows += 1;
        format!("msg_{:06}", self.rows)
    }

    fn session(&mut self, id: &str, at: i64, extra: SessionExtra<'_>) {
        let parent_id = match extra.parent {
            Some(p) => p.map(ToString::to_string),
            None => Some(self.parent.clone()),
        };
        let title = match extra.title {
            Some(t) => t.map(ToString::to_string),
            None => Some(format!("task {id}")),
        };
        let agent = Some(extra.agent.unwrap_or("explore").to_string());
        let model = Some(
            extra
                .model
                .unwrap_or(r#"{"id":"session-model","providerID":"p"}"#)
                .to_string(),
        );
        self.store
            .lock()
            .unwrap()
            .insert_session(InMemorySessionRow {
                rowid: 0,
                id: id.to_string(),
                parent_id,
                title,
                agent,
                model,
                revert: None,
                time_created: at,
                time_updated: at,
                time_archived: extra.archived,
            });
    }

    fn add(&mut self, session_id: &str, msg_type: &str, at: i64, data: Value) -> String {
        self.add_named(session_id, msg_type, at, data, at)
    }

    fn add_named(
        &mut self,
        session_id: &str,
        msg_type: &str,
        at: i64,
        data: Value,
        named_at: i64,
    ) -> String {
        let seq = self.seqs.get(session_id).copied().unwrap_or(0) + 2;
        self.seqs.insert(session_id.to_string(), seq);
        let id = if self.opencode_ids {
            self.opencode_id(named_at)
        } else {
            self.plain_id()
        };
        self.store
            .lock()
            .unwrap()
            .insert_message(InMemoryMessageRow {
                id: id.clone(),
                session_id: session_id.to_string(),
                msg_type: msg_type.to_string(),
                seq,
                time_created: at,
                time_updated: at,
                data: data.to_string(),
            });
        id
    }

    fn prompt(&mut self, session_id: &str, at: i64) -> String {
        self.add(
            session_id,
            "user",
            at,
            json!({ "time": { "created": at }, "text": "do it" }),
        )
    }

    fn step(&mut self, session_id: &str, at: i64, extra: Value) -> String {
        let mut base = json!({
            "time": { "created": at, "completed": at + 1000 },
            "model": { "id": "child-model", "providerID": "p" },
            "finish": "tool-calls",
            "content": [
                { "type": "text", "text": "working" },
                { "type": "tool", "name": "read", "state": { "status": "completed", "input": {}, "content": [] } }
            ],
            "tokens": { "input": 100, "output": 20, "reasoning": 5, "cache": { "read": 1000, "write": 0 } }
        });
        if let (Some(base_obj), Some(ext_obj)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in ext_obj {
                if v.is_null() && k == "finish" {
                    base_obj.remove(k);
                } else {
                    base_obj.insert(k.clone(), v.clone());
                }
            }
        }
        self.add(session_id, "assistant", at, base)
    }

    fn idle(&mut self, session_id: &str, at: i64, outcome: &str) -> String {
        self.add(
            session_id,
            "idle",
            at,
            json!({ "time": { "created": at }, "outcome": outcome }),
        )
    }

    fn call_data(child: &str, at: i64, state: &str, extra_input: Value) -> Value {
        let done = state != "running";
        let mut input = json!({ "agent": "explore" });
        if state == "background" {
            input
                .as_object_mut()
                .unwrap()
                .insert("background".into(), json!(true));
        }
        if let (Some(inp), Some(ext)) = (input.as_object_mut(), extra_input.as_object()) {
            for (k, v) in ext {
                inp.insert(k.clone(), v.clone());
            }
        }
        let tool_state = match state {
            "running" => json!({
                "status": "running",
                "input": input,
                "metadata": { "sessionID": child, "status": "running" }
            }),
            "completed" => json!({
                "status": "completed",
                "input": input,
                "content": [{ "type": "text", "text": "done" }],
                "metadata": { "sessionID": child, "status": "completed" }
            }),
            "background" => json!({
                "status": "completed",
                "input": input,
                "content": [{ "type": "text", "text": "working" }],
                "metadata": { "sessionID": child, "status": "running" }
            }),
            "aborted" => json!({
                "status": "error",
                "input": input,
                "metadata": { "sessionID": child, "status": "running" },
                "error": { "type": "aborted", "message": "Aborted" }
            }),
            "cancelled" => json!({
                "status": "error",
                "input": input,
                "metadata": { "sessionID": child, "status": "running" },
                "error": { "type": "unknown", "message": format!("Subagent cancelled (sessionID: {child})") }
            }),
            _ => json!({
                "status": "error",
                "input": input,
                "metadata": { "sessionID": child, "status": "running" },
                "error": { "type": "unknown", "message": format!("Subagent failed (sessionID: {child})") }
            }),
        };
        let time = if done {
            json!({ "created": at, "ran": at, "completed": at + 500 })
        } else {
            json!({ "created": at, "ran": at })
        };
        let mut msg = json!({
            "time": if done { json!({ "created": at, "completed": at + 1000 }) } else { json!({ "created": at }) },
            "content": [
                { "type": "text", "text": "calling" },
                { "type": "tool", "id": format!("call_{child}_{at}"), "name": "subagent", "time": time, "state": tool_state }
            ]
        });
        if done {
            msg.as_object_mut()
                .unwrap()
                .insert("finish".into(), json!("tool-calls"));
        }
        msg
    }

    fn call(&mut self, child: &str, at: i64, state: &str, extra_input: Value) -> String {
        let data = Self::call_data(child, at, state, extra_input);
        let parent = self.parent.clone();
        self.add(&parent, "assistant", at, data)
    }

    fn answer(&mut self, updated: i64, child: &str, at: i64, state: &str, extra_input: Value) {
        let data = Self::call_data(child, at, state, extra_input).to_string();
        let mut guard = self.store.lock().unwrap();
        let target_id = guard
            .messages
            .iter()
            .filter(|m| m.session_id == self.parent && m.msg_type == "assistant")
            .max_by_key(|m| m.seq)
            .map(|m| m.id.clone())
            .expect("assistant message");
        guard.update_message_data(&target_id, data, updated);
    }

    fn notice(&mut self, child: &str, at: i64, state: &str, named_at: i64) -> String {
        let parent = self.parent.clone();
        self.add_named(
            &parent,
            "synthetic",
            at,
            json!({
                "time": { "created": at },
                "description": "task",
                "metadata": { "source": "subagent", "childID": child, "agent": "explore", "state": state },
                "text": format!("<subagent sessionID=\"{child}\" state=\"{state}\" description=\"task\">\ndone\n</subagent>")
            }),
            named_at,
        )
    }

    fn state(
        &self,
        live: bool,
        now: i64,
        service_start: Option<i64>,
        detail: bool,
        parent_ends: bool,
    ) -> Option<OpencodeSubagentState> {
        opencode_subagent_state(
            &self.registry,
            &self.path,
            &self.parent,
            live,
            now,
            service_start,
            detail,
            parent_ends,
        )
    }
}

fn pane(session: Option<&str>, agent: Option<&str>) -> OpenCodePane {
    OpenCodePane {
        pane_id: "w1:p1".to_string(),
        agent: agent.map(ToString::to_string),
        agent_status: Some("idle".to_string()),
        agent_session: session.map(|s| OpenCodeAgentSession {
            agent: "opencode".to_string(),
            source: "herdr:opencode".to_string(),
            kind: "id".to_string(),
            value: s.to_string(),
        }),
    }
}

type ChangeLog = Arc<Mutex<Vec<(String, usize, usize, Option<i64>, bool)>>>;
type ResetLog = Arc<Mutex<Vec<(String, bool)>>>;

fn make_tracker(
    registry: InMemoryStoreRegistry,
    path: Arc<Mutex<Option<String>>>,
    parent_ends: Arc<AtomicBool>,
) -> (
    OpencodeSubagentStatus<InMemoryStoreRegistry>,
    ChangeLog,
    ResetLog,
) {
    let changes: ChangeLog = Arc::new(Mutex::new(Vec::new()));
    let resets: ResetLog = Arc::new(Mutex::new(Vec::new()));
    let changes_c = Arc::clone(&changes);
    let resets_c = Arc::clone(&resets);
    let tracker = OpencodeSubagentStatus::new(OpencodeSubagentDeps {
        opener: registry,
        store: Box::new(move || path.lock().unwrap().clone()),
        parent_ends: Box::new(move || parent_ends.load(Ordering::Relaxed)),
        service_start: Box::new(|| None),
        on_reset: Some(Box::new(move |pane_id, first| {
            resets_c.lock().unwrap().push((pane_id.to_string(), first));
        })),
        on_change: Box::new(move |pane_id, running, turn_running, prompt_at, toggled| {
            changes_c.lock().unwrap().push((
                pane_id.to_string(),
                running,
                turn_running,
                prompt_at,
                toggled,
            ));
        }),
        now: Box::new(|| NOW),
        poll_ms: 2000,
    });
    (tracker, changes, resets)
}

// Original test: "lists running ones first, oldest first, then the newest that ended, with what each did"
#[test]
fn lists_running_ones_first_oldest_first_then_newest_that_ended_with_what_each_did() {
    let mut s = FixtureStore::new("ses_parent", false);
    s.prompt(&s.parent.clone(), NOW - 30 * MIN);
    s.session(
        "ses_working",
        NOW - 20 * MIN,
        SessionExtra {
            title: Some(Some("index the repo")),
            ..Default::default()
        },
    );
    s.prompt("ses_working", NOW - 20 * MIN);
    s.step("ses_working", NOW - 19 * MIN, json!({}));

    s.session(
        "ses_continued",
        NOW - 50 * MIN,
        SessionExtra {
            title: Some(Some("review")),
            agent: Some("general"),
            ..Default::default()
        },
    );
    s.prompt("ses_continued", NOW - 50 * MIN);
    s.step("ses_continued", NOW - 49 * MIN, json!({ "finish": "stop" }));
    s.idle("ses_continued", NOW - 48 * MIN, "succeeded");
    s.prompt("ses_continued", NOW - 10 * MIN);

    s.session(
        "ses_done",
        NOW - 40 * MIN,
        SessionExtra {
            title: Some(Some("find the bug")),
            ..Default::default()
        },
    );
    s.prompt("ses_done", NOW - 40 * MIN);
    s.step("ses_done", NOW - 39 * MIN, json!({}));
    s.step(
        "ses_done",
        NOW - 38 * MIN,
        json!({ "finish": "stop", "content": [{ "type": "text", "text": "found it" }] }),
    );
    s.idle("ses_done", NOW - 37 * MIN, "succeeded");

    s.session("ses_failed", NOW - 35 * MIN, SessionExtra::default());
    s.prompt("ses_failed", NOW - 35 * MIN);
    s.idle("ses_failed", NOW - 34 * MIN, "failed");

    s.session("ses_stopped", NOW - 33 * MIN, SessionExtra::default());
    s.prompt("ses_stopped", NOW - 33 * MIN);
    s.idle("ses_stopped", NOW - 32 * MIN, "interrupted");

    s.session("ses_unprompted", NOW - 5 * MIN, SessionExtra::default());
    s.session("ses_old", NOW - 30 * 60 * MIN, SessionExtra::default());
    s.prompt("ses_old", NOW - 30 * 60 * MIN);
    s.idle("ses_old", NOW - 26 * 60 * MIN, "succeeded");

    s.session(
        "ses_archived",
        NOW - 15 * MIN,
        SessionExtra {
            archived: Some(NOW - MIN),
            ..Default::default()
        },
    );
    s.prompt("ses_archived", NOW - 15 * MIN);
    s.session(
        "ses_elsewhere",
        NOW - 15 * MIN,
        SessionExtra {
            parent: Some(Some("ses_other")),
            ..Default::default()
        },
    );
    s.prompt("ses_elsewhere", NOW - 15 * MIN);

    let state = s.state(true, NOW, None, true, false).unwrap();
    let pairs: Vec<_> = state
        .tasks
        .iter()
        .map(|t| (t.id.as_str(), t.status))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("ses_continued", TaskStatus::Running),
            ("ses_working", TaskStatus::Running),
            ("ses_stopped", TaskStatus::Cancelled),
            ("ses_failed", TaskStatus::Failed),
            ("ses_done", TaskStatus::Completed),
        ]
    );
    assert_eq!(state.running, 2);
    assert_eq!(state.prompt_at, Some(NOW - 30 * MIN));
    assert_eq!(state.turn_running, 2);

    let done = state.tasks.iter().find(|t| t.id == "ses_done").unwrap();
    assert_eq!(done.title, "find the bug");
    assert_eq!(done.category.as_deref(), Some("explore"));
    assert_eq!(done.model.as_deref(), Some("child-model"));
    assert_eq!(done.status, TaskStatus::Completed);
    assert_eq!(done.started_at, Some(format_iso_timestamp(NOW - 40 * MIN)));
    assert_eq!(done.ended_at, Some(format_iso_timestamp(NOW - 37 * MIN)));
    assert_eq!(done.turns, Some(2));
    assert_eq!(done.tool_calls, Some(1));
    assert_eq!(done.tokens, Some(1125));
    assert_eq!(done.detail_kind, Some(DetailKind::OpencodeSubagent));

    assert_eq!(
        state
            .tasks
            .iter()
            .find(|t| t.id == "ses_failed")
            .unwrap()
            .model
            .as_deref(),
        Some("session-model")
    );
    assert_eq!(
        state
            .tasks
            .iter()
            .find(|t| t.id == "ses_continued")
            .unwrap()
            .ended_at,
        None
    );
}

// Original test: "lists the session's background commands with its subagents, as Claude's are listed"
#[test]
fn lists_the_sessions_background_commands_with_its_subagents() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 30 * MIN);
    s.session(
        "ses_working",
        NOW - 20 * MIN,
        SessionExtra {
            title: Some(Some("index the repo")),
            ..Default::default()
        },
    );
    s.prompt("ses_working", NOW - 20 * MIN);
    s.step("ses_working", NOW - 19 * MIN, json!({}));

    s.session(
        "ses_done",
        NOW - 40 * MIN,
        SessionExtra {
            title: Some(Some("find the bug")),
            ..Default::default()
        },
    );
    s.prompt("ses_done", NOW - 40 * MIN);
    s.step("ses_done", NOW - 39 * MIN, json!({}));
    s.step(
        "ses_done",
        NOW - 38 * MIN,
        json!({ "finish": "stop", "content": [{ "type": "text", "text": "found it" }] }),
    );
    s.idle("ses_done", NOW - 37 * MIN, "succeeded");

    s.add(&parent, "shell", NOW - 6 * MIN, json!({ "metadata": { "background": true }, "shellID": "sh_run", "command": "sleep 60", "status": "running", "exit": null, "output": null, "time": { "created": NOW - 6 * MIN } }));
    s.add(&parent, "shell", NOW - 8 * MIN, json!({ "metadata": { "background": true }, "shellID": "sh_ok", "command": "make build", "status": "exited", "exit": 0, "output": { "output": "done", "size": 4, "truncated": false }, "time": { "created": NOW - 9 * MIN } }));
    s.add(&parent, "shell", NOW - 10 * MIN, json!({ "metadata": { "background": true }, "shellID": "sh_bad", "command": "make test", "status": "exited", "exit": 2, "output": null, "time": { "created": NOW - 12 * MIN } }));
    s.add(&parent, "shell", NOW - 4 * MIN, json!({ "command": "ls", "status": "exited", "exit": 0, "time": { "created": NOW - 4 * MIN } }));
    s.add(&parent, "shell", NOW - 3 * MIN, json!({ "metadata": { "background": false }, "shellID": "sh_fg", "command": "echo hi", "status": "exited", "exit": 0, "output": null, "time": { "created": NOW - 3 * MIN } }));

    let state = s.state(true, NOW, None, true, false).unwrap();
    let pairs: Vec<_> = state
        .tasks
        .iter()
        .map(|t| (t.id.as_str(), t.status))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("ses_working", TaskStatus::Running),
            ("sh_run", TaskStatus::Running),
            ("sh_ok", TaskStatus::Completed),
            ("sh_bad", TaskStatus::Failed),
            ("ses_done", TaskStatus::Completed),
        ]
    );
    assert_eq!(state.running, 2);
    assert_eq!(state.turn_running, 1);

    let sh_run = state.tasks.iter().find(|t| t.id == "sh_run").unwrap();
    assert_eq!(sh_run.title, "sleep 60");
    assert_eq!(sh_run.category.as_deref(), Some("shell"));
    assert_eq!(sh_run.detail_kind, None);
    assert_eq!(
        state
            .tasks
            .iter()
            .find(|t| t.id == "sh_ok")
            .unwrap()
            .ended_at,
        Some(format_iso_timestamp(NOW - 8 * MIN))
    );
}

// Original test: "counts an older background command behind more than a thousand ended commands"
#[test]
fn counts_an_older_background_command_behind_more_than_a_thousand_ended_commands() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.add(
        &parent,
        "shell",
        NOW - 50 * MIN,
        json!({ "metadata": { "background": true }, "shellID": "sh_early", "status": "running" }),
    );
    for n in 0..1010_i64 {
        s.add(&parent, "shell", NOW - 30 * MIN + n, json!({ "metadata": { "background": true }, "shellID": format!("sh_done{n}"), "status": "exited", "exit": 0 }));
    }
    let state = s.state(true, NOW, None, true, false).unwrap();
    assert_eq!(state.running, 1);
    assert_eq!(state.unlisted, 0);
    let mut expected = vec!["sh_early".to_string()];
    for n in 0..10 {
        expected.push(format!("sh_done{}", 1009 - n));
    }
    let actual: Vec<_> = state.tasks.into_iter().map(|t| t.id).collect();
    assert_eq!(actual, expected);
}

// Original test: "counts every running background command beyond the display limit"
#[test]
fn counts_every_running_background_command_beyond_the_display_limit() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    for n in 0..1015_i64 {
        s.add(&parent, "shell", NOW - 30 * MIN + n, json!({ "metadata": { "background": true }, "shellID": format!("sh_run{n}"), "status": "running" }));
    }
    let state = s.state(true, NOW, None, true, false).unwrap();
    assert_eq!(state.running, 1015);
    assert_eq!(state.unlisted, 15);
    assert_eq!(state.turn_running, 0);
    assert_eq!(state.tasks.len(), 1000);
    let expected: Vec<_> = (0..1000).map(|n| format!("sh_run{}", n + 15)).collect();
    let actual: Vec<_> = state.tasks.into_iter().map(|t| t.id).collect();
    assert_eq!(actual, expected);
}

// Original test: it.each([true, false])("bounds materialized running shell rows with detail %s while counting every command")
#[test]
fn bounds_materialized_running_shell_rows_with_detail_true_and_false() {
    for detail in [true, false] {
        let mut s = FixtureStore::new("ses_parent", false);
        let parent = s.parent.clone();
        for n in 0..1015_i64 {
            s.add(&parent, "shell", NOW - MIN + n, json!({ "metadata": { "background": true }, "shellID": format!("sh_run{n}"), "status": "running" }));
        }
        let guard = s.store.lock().unwrap();
        *guard.running_shell_rows_read.lock().unwrap() = 0;
        let state = read_subagents(&*guard, &parent, true, NOW, None, detail, false).unwrap();
        assert_eq!(state.running, 1015);
        assert_eq!(state.unlisted, 15);
        assert_eq!(state.tasks.len(), RUNNING_LIMIT);
        assert_eq!(
            *guard.running_shell_rows_read.lock().unwrap(),
            RUNNING_LIMIT
        );
    }
}

// Original test: it.each([null, NOW])("keeps an overflow of stale running commands bounded with service start %s")
#[test]
fn keeps_overflow_of_stale_running_commands_bounded() {
    for service_start in [None, Some(NOW)] {
        let mut s = FixtureStore::new("ses_parent", false);
        let parent = s.parent.clone();
        for n in 0..1015_i64 {
            s.add(&parent, "shell", NOW - MIN + n, json!({ "metadata": { "background": true }, "shellID": format!("sh_lost{n}"), "status": "running" }));
        }
        let guard = s.store.lock().unwrap();
        let state = read_subagents(
            &*guard,
            &parent,
            service_start.is_some(),
            NOW,
            service_start,
            false,
            false,
        )
        .unwrap();
        assert_eq!(state.running, 0);
        assert_eq!(state.unlisted, 0);
        let expected: Vec<_> = (0..10)
            .map(|n| (format!("sh_lost{}", 1014 - n), TaskStatus::Lost))
            .collect();
        let actual: Vec<_> = state.tasks.into_iter().map(|t| (t.id, t.status)).collect();
        assert_eq!(actual, expected);
    }
}

// Original test: it.each([null, undefined])("marks an exited background command with exit %s as failed")
#[test]
fn marks_exited_background_command_with_null_or_missing_exit_as_failed() {
    for data in [
        json!({ "metadata": { "background": true }, "shellID": "sh_unknown", "status": "exited", "exit": null }),
        json!({ "metadata": { "background": true }, "shellID": "sh_unknown", "status": "exited" }),
    ] {
        let mut s = FixtureStore::new("ses_parent", false);
        let parent = s.parent.clone();
        s.add(&parent, "shell", NOW - MIN, data);
        let state = s.state(true, NOW, None, true, false).unwrap();
        let pairs: Vec<_> = state
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect();
        assert_eq!(pairs, vec![("sh_unknown", TaskStatus::Failed)]);
    }
}

// Original test: "leaves a running background command lost once its session is left, and lists only the recently ended"
#[test]
fn leaves_running_background_command_lost_once_session_is_left() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.add(&parent, "shell", NOW - 6 * MIN, json!({ "metadata": { "background": true }, "shellID": "sh_run", "command": "sleep 60", "status": "running", "exit": null, "time": { "created": NOW - 6 * MIN } }));
    s.add(&parent, "shell", NOW - 2 * MIN, json!({ "metadata": { "background": true }, "shellID": "sh_new", "command": "make build", "status": "exited", "exit": 0, "time": { "created": NOW - 5 * MIN } }));
    s.add(&parent, "shell", NOW - 26 * 60 * MIN, json!({ "metadata": { "background": true }, "shellID": "sh_old", "command": "make old", "status": "exited", "exit": 0, "time": { "created": NOW - 30 * 60 * MIN } }));

    let live = s.state(true, NOW, None, true, false).unwrap();
    assert_eq!(
        live.tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![
            ("sh_run", TaskStatus::Running),
            ("sh_new", TaskStatus::Completed)
        ]
    );
    assert_eq!(live.running, 1);

    let gone = s.state(false, NOW, None, true, false).unwrap();
    assert_eq!(
        gone.tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![
            ("sh_new", TaskStatus::Completed),
            ("sh_run", TaskStatus::Lost)
        ]
    );
    assert_eq!(gone.running, 0);
}

// Original test: "counts for the turn only what that turn started, and reads nothing for the list when only counting"
#[test]
fn counts_for_the_turn_only_what_that_turn_started() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.session("ses_before", NOW - 20 * MIN, SessionExtra::default());
    s.prompt("ses_before", NOW - 20 * MIN);
    s.prompt(&parent, NOW - 10 * MIN);
    s.session("ses_after", NOW - 5 * MIN, SessionExtra::default());
    s.prompt("ses_after", NOW - 5 * MIN);

    let state = s.state(true, NOW, None, false, false).unwrap();
    assert_eq!(
        (state.running, state.turn_running, state.prompt_at),
        (2, 1, Some(NOW - 10 * MIN))
    );
    let work: Vec<_> = state
        .tasks
        .iter()
        .map(|t| (t.turns, t.tool_calls, t.tokens))
        .collect();
    assert_eq!(work, vec![(None, None, None), (None, None, None)]);
}

// Original test: "leaves what ran as lost once the pane no longer runs the session, ended when last heard of"
#[test]
fn leaves_what_ran_as_lost_once_pane_no_longer_runs_session() {
    let mut s = FixtureStore::new("ses_parent", false);
    s.session("ses_working", NOW - 20 * MIN, SessionExtra::default());
    s.prompt("ses_working", NOW - 20 * MIN);
    s.step("ses_working", NOW - 19 * MIN, json!({}));
    s.session("ses_done", NOW - 30 * MIN, SessionExtra::default());
    s.prompt("ses_done", NOW - 30 * MIN);
    s.idle("ses_done", NOW - 29 * MIN, "succeeded");

    let state = s.state(false, NOW, None, true, false).unwrap();
    let rows: Vec<_> = state
        .tasks
        .iter()
        .map(|t| (t.id.as_str(), t.status, t.ended_at.clone()))
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                "ses_working",
                TaskStatus::Lost,
                Some(format_iso_timestamp(NOW - 19 * MIN + 1000))
            ),
            (
                "ses_done",
                TaskStatus::Completed,
                Some(format_iso_timestamp(NOW - 29 * MIN))
            ),
        ]
    );
    assert_eq!(state.running, 0);
}

// Original test: "ends a run OpenCode 1.x recorded, which has no idle row, at its answered, failed or stopped step"
#[test]
fn ends_a_run_opencode_1x_recorded_without_idle_row() {
    let mut s = FixtureStore::new("ses_parent", false);
    for (id, extra) in [
        ("ses_answered", json!({ "finish": "stop" })),
        (
            "ses_errored",
            json!({ "finish": null, "error": { "name": "APIError", "message": "boom" } }),
        ),
        (
            "ses_aborted",
            json!({ "finish": null, "error": { "type": "aborted", "message": "Aborted" } }),
        ),
        ("ses_calling", json!({})),
    ] {
        s.session(id, NOW - 10 * MIN, SessionExtra::default());
        s.prompt(id, NOW - 10 * MIN);
        s.step(id, NOW - 9 * MIN, extra);
    }
    let state = s.state(true, NOW, None, true, false).unwrap();
    let pairs: Vec<_> = state
        .tasks
        .iter()
        .map(|t| (t.id.as_str(), t.status))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("ses_calling", TaskStatus::Running),
            ("ses_answered", TaskStatus::Completed),
            ("ses_errored", TaskStatus::Failed),
            ("ses_aborted", TaskStatus::Cancelled),
        ]
    );
}

// Original test: "leaves a run from before OpenCode's service started as lost: that service took it along"
#[test]
fn leaves_a_run_from_before_service_started_as_lost() {
    let mut s = FixtureStore::new("ses_parent", false);
    s.session("ses_orphan", NOW - 20 * MIN, SessionExtra::default());
    s.prompt("ses_orphan", NOW - 20 * MIN);
    s.step("ses_orphan", NOW - 19 * MIN, json!({}));
    s.session("ses_fresh", NOW - 2 * MIN, SessionExtra::default());
    s.prompt("ses_fresh", NOW - 2 * MIN);

    let state = s
        .state(true, NOW, Some(NOW - 5 * MIN), true, false)
        .unwrap();
    assert_eq!(
        state
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![
            ("ses_fresh", TaskStatus::Running),
            ("ses_orphan", TaskStatus::Lost)
        ]
    );
    assert_eq!(state.running, 1);
    assert_eq!(
        s.state(true, NOW, Some(NOW - 19 * MIN + 1000 + 3000), true, false)
            .unwrap()
            .running,
        2
    );
}

// Original test: "counts a run however many newer children ended since, and lists only the newest ten that did"
#[test]
fn counts_a_run_however_many_newer_children_ended_since() {
    let mut s = FixtureStore::new("ses_parent", false);
    s.session("ses_early", NOW - 50 * MIN, SessionExtra::default());
    s.prompt("ses_early", NOW - 50 * MIN);
    let ended = 1030_i64;
    for n in 0..ended {
        let id = format!("ses_done{n}");
        s.session(&id, NOW - 40 * MIN + n * 1000, SessionExtra::default());
        s.prompt(&id, NOW - 40 * MIN + n * 1000);
        s.idle(&id, NOW - 30 * MIN + n * 1000, "succeeded");
    }
    let state = s.state(true, NOW, None, false, false).unwrap();
    assert_eq!(state.running, 1);
    let mut expected = vec!["ses_early".to_string()];
    for n in 0..10 {
        expected.push(format!("ses_done{}", ended - 1 - n));
    }
    assert_eq!(
        state.tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
        expected
    );

    s.idle("ses_early", NOW - MIN, "succeeded");
    let after = s.state(true, NOW, None, false, false).unwrap();
    assert_eq!(after.running, 0);
    assert_eq!(
        after
            .tasks
            .iter()
            .take(2)
            .map(|t| (t.id.clone(), t.status))
            .collect::<Vec<_>>(),
        vec![
            ("ses_early".to_string(), TaskStatus::Completed),
            (format!("ses_done{}", ended - 1), TaskStatus::Completed),
        ]
    );
}

// Original test: "reads a session with more children than a page a page at a time, and tells a poll's count once its last page is in"
#[test]
fn reads_a_session_with_more_children_than_a_page_a_page_at_a_time() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    for n in 0..(SUBAGENT_PAGE as i64 + 5) {
        let id = format!("ses_done{n}");
        s.session(&id, NOW - 40 * MIN + n, SessionExtra::default());
        s.prompt(&id, NOW - 40 * MIN + n);
        s.idle(&id, NOW - 30 * MIN + n, "succeeded");
    }
    s.prompt(&parent, NOW - 10 * MIN);
    s.session("ses_last", NOW - 5 * MIN, SessionExtra::default());
    s.prompt("ses_last", NOW - 5 * MIN);

    assert_eq!(
        paged_state(&s.registry, &s.path, &parent, true, NOW, None, false, None)
            .unwrap()
            .running,
        1
    );

    let (mut tracker, changes, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(false)),
    );
    let pending = tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    assert!(pending);
    assert_eq!(tracker.count_of("w1:p1"), 0);
    tracker.finish_pending_reads();
    assert_eq!(
        *changes.lock().unwrap(),
        vec![("w1:p1".to_string(), 1, 1, Some(NOW - 10 * MIN), false)]
    );
}

// Original test: "reads every other child when one's newest row is not JSON"
#[test]
fn reads_every_other_child_when_ones_newest_row_is_not_json() {
    let mut s = FixtureStore::new("ses_parent", false);
    s.session("ses_broken", NOW - 10 * MIN, SessionExtra::default());
    let broken_id = s.add("ses_broken", "user", NOW - 10 * MIN, json!({}));
    s.store.lock().unwrap().update_message_data(
        &broken_id,
        "{not json".to_string(),
        NOW - 10 * MIN,
    );
    s.session("ses_working", NOW - 5 * MIN, SessionExtra::default());
    s.prompt("ses_working", NOW - 5 * MIN);

    let state = s.state(true, NOW, None, false, false).unwrap();
    assert_eq!(
        state
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![
            ("ses_broken", TaskStatus::Running),
            ("ses_working", TaskStatus::Running)
        ]
    );
}

// Original test: "keeps a subagent running while its parent waits on it, though the child went idle (anomalyco/opencode#57418)"
#[test]
fn keeps_subagent_running_while_parent_waits_on_it_though_child_went_idle() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 30 * MIN);
    s.session("ses_fg", NOW - 20 * MIN, SessionExtra::default());
    s.call("ses_fg", NOW - 20 * MIN, "running", json!({}));
    s.prompt("ses_fg", NOW - 20 * MIN);
    s.step("ses_fg", NOW - 19 * MIN, json!({ "finish": "stop" }));
    s.idle("ses_fg", NOW - 18 * MIN, "succeeded");
    s.session("ses_bg", NOW - 15 * MIN, SessionExtra::default());
    s.call("ses_bg", NOW - 15 * MIN, "background", json!({}));
    s.prompt("ses_bg", NOW - 15 * MIN);
    s.idle("ses_bg", NOW - 14 * MIN, "succeeded");

    let state = s.state(true, NOW, None, true, true).unwrap();
    assert_eq!(
        state
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![
            ("ses_fg", TaskStatus::Running),
            ("ses_bg", TaskStatus::Running)
        ]
    );
    assert_eq!((state.running, state.turn_running), (2, 2));
    assert_eq!(s.state(true, NOW, None, true, false).unwrap().running, 0);
}

// Original test: "ends a subagent where its parent's record says it ended, however its child's rows read"
#[test]
fn ends_a_subagent_where_its_parents_record_says_it_ended() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 60 * MIN);
    for (id, st, at) in [
        ("ses_done", "completed", 40),
        ("ses_failed", "error", 38),
        ("ses_stopped", "aborted", 36),
        ("ses_job_cancelled", "cancelled", 34),
    ] {
        s.session(id, NOW - 50 * MIN, SessionExtra::default());
        s.call(id, NOW - 50 * MIN, "running", json!({}));
        s.prompt(id, NOW - 50 * MIN);
        s.idle(id, NOW - 45 * MIN, "succeeded");
        s.call(id, NOW - at * MIN, st, json!({}));
    }
    for (id, st, at) in [
        ("ses_bg_done", "completed", 30),
        ("ses_bg_failed", "error", 28),
        ("ses_bg_cancelled", "cancelled", 26),
    ] {
        s.session(id, NOW - 50 * MIN, SessionExtra::default());
        s.call(id, NOW - 50 * MIN, "background", json!({}));
        s.prompt(id, NOW - 50 * MIN);
        s.step(id, NOW - 49 * MIN, json!({}));
        s.notice(id, NOW - at * MIN, st, NOW - at * MIN);
    }

    let state = s.state(true, NOW, None, true, true).unwrap();
    let rows: Vec<_> = state
        .tasks
        .iter()
        .map(|t| (t.id.as_str(), t.status, t.ended_at.clone()))
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                "ses_bg_cancelled",
                TaskStatus::Cancelled,
                Some(format_iso_timestamp(NOW - 26 * MIN))
            ),
            (
                "ses_bg_failed",
                TaskStatus::Failed,
                Some(format_iso_timestamp(NOW - 28 * MIN))
            ),
            (
                "ses_bg_done",
                TaskStatus::Completed,
                Some(format_iso_timestamp(NOW - 30 * MIN))
            ),
            (
                "ses_job_cancelled",
                TaskStatus::Cancelled,
                Some(format_iso_timestamp(NOW - 34 * MIN + 500))
            ),
            (
                "ses_stopped",
                TaskStatus::Cancelled,
                Some(format_iso_timestamp(NOW - 36 * MIN + 500))
            ),
            (
                "ses_failed",
                TaskStatus::Failed,
                Some(format_iso_timestamp(NOW - 38 * MIN + 500))
            ),
            (
                "ses_done",
                TaskStatus::Completed,
                Some(format_iso_timestamp(NOW - 40 * MIN + 500))
            ),
        ]
    );
    assert_eq!(state.running, 0);
}

// Original test: "runs a subagent again for a newer call that resumes it, or by its own rows once woken after its end"
#[test]
fn runs_a_subagent_again_for_newer_call_or_once_woken_after_its_end() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 60 * MIN);

    s.session("ses_resumed", NOW - 50 * MIN, SessionExtra::default());
    s.call("ses_resumed", NOW - 50 * MIN, "background", json!({}));
    s.prompt("ses_resumed", NOW - 50 * MIN);
    s.idle("ses_resumed", NOW - 45 * MIN, "succeeded");
    s.notice("ses_resumed", NOW - 44 * MIN, "completed", NOW - 44 * MIN);
    s.call(
        "ses_resumed",
        NOW - 10 * MIN,
        "running",
        json!({ "sessionID": "ses_resumed" }),
    );
    s.prompt("ses_resumed", NOW - 10 * MIN);
    s.idle("ses_resumed", NOW - 9 * MIN, "succeeded");

    s.session("ses_woken", NOW - 50 * MIN, SessionExtra::default());
    s.call("ses_woken", NOW - 50 * MIN, "running", json!({}));
    s.prompt("ses_woken", NOW - 50 * MIN);
    s.idle("ses_woken", NOW - 45 * MIN, "succeeded");
    s.call("ses_woken", NOW - 44 * MIN, "completed", json!({}));
    s.add("ses_woken", "synthetic", NOW - 5 * MIN, json!({ "time": { "created": NOW - 5 * MIN }, "metadata": { "source": "shell", "jobID": "job_1" }, "text": "finished" }));

    s.session("ses_unnamed", NOW - 30 * MIN, SessionExtra::default());
    s.prompt("ses_unnamed", NOW - 30 * MIN);
    s.idle("ses_unnamed", NOW - 29 * MIN, "succeeded");

    let state = s.state(true, NOW, None, true, true).unwrap();
    assert_eq!(
        state
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![
            ("ses_resumed", TaskStatus::Running),
            ("ses_woken", TaskStatus::Running),
            ("ses_unnamed", TaskStatus::Completed),
        ]
    );

    s.idle("ses_woken", NOW - 4 * MIN, "succeeded");
    s.call("ses_resumed", NOW - 3 * MIN, "completed", json!({}));
    let after = s.state(true, NOW, None, true, true).unwrap();
    assert_eq!(
        after
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status, t.ended_at.clone()))
            .collect::<Vec<_>>(),
        vec![
            (
                "ses_resumed",
                TaskStatus::Completed,
                Some(format_iso_timestamp(NOW - 3 * MIN + 500))
            ),
            (
                "ses_woken",
                TaskStatus::Completed,
                Some(format_iso_timestamp(NOW - 4 * MIN))
            ),
            (
                "ses_unnamed",
                TaskStatus::Completed,
                Some(format_iso_timestamp(NOW - 29 * MIN))
            ),
        ]
    );
}

// Original test: "lets a child's own rows tell once its parent's run left a foreground call unanswered (a crash, a stop)"
#[test]
fn lets_childs_own_rows_tell_once_parents_run_left_foreground_call_unanswered() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 30 * MIN);
    s.session("ses_left", NOW - 20 * MIN, SessionExtra::default());
    s.call("ses_left", NOW - 20 * MIN, "running", json!({}));
    s.prompt("ses_left", NOW - 20 * MIN);
    s.idle("ses_left", NOW - 19 * MIN, "succeeded");
    s.idle(&parent, NOW - 18 * MIN, "interrupted");

    let state = s.state(true, NOW, None, true, true).unwrap();
    assert_eq!(
        state
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_left", TaskStatus::Completed)]
    );
}

// Original test: it.each(["running", "background"])("lets a child's own rows tell once the service that ran its %s call is gone")
#[test]
fn lets_childs_own_rows_tell_once_service_that_ran_call_is_gone() {
    for call_kind in ["running", "background"] {
        let mut s = FixtureStore::new("ses_parent", false);
        let parent = s.parent.clone();
        s.prompt(&parent, NOW - 90_000);
        s.session("ses_child", NOW - 80_000, SessionExtra::default());
        s.call("ses_child", NOW - 80_000, call_kind, json!({}));
        s.prompt("ses_child", NOW - 79_000);
        s.idle("ses_child", NOW - 70_000, "succeeded");
        s.add(
            "ses_child",
            "synthetic",
            NOW - 20_000,
            json!({ "time": { "created": NOW - 20_000 }, "metadata": { "source": "shell" } }),
        );
        s.idle("ses_child", NOW - 10_000, "succeeded");

        let state = s.state(true, NOW, Some(NOW - 30_000), true, true).unwrap();
        assert_eq!(
            state
                .tasks
                .iter()
                .map(|t| (t.id.as_str(), t.status))
                .collect::<Vec<_>>(),
            vec![("ses_child", TaskStatus::Completed)]
        );
    }
}

// Original test: "takes nothing from a call a staged /undo hides, as the chat shows nothing of it"
#[test]
fn takes_nothing_from_a_call_a_staged_undo_hides() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 30 * MIN);
    s.session("ses_hidden", NOW - 20 * MIN, SessionExtra::default());
    let call_id = s.call("ses_hidden", NOW - 20 * MIN, "background", json!({}));
    s.prompt("ses_hidden", NOW - 20 * MIN);
    s.idle("ses_hidden", NOW - 19 * MIN, "succeeded");
    assert_eq!(
        s.state(true, NOW, None, true, true)
            .unwrap()
            .tasks
            .iter()
            .map(|t| t.status)
            .collect::<Vec<_>>(),
        vec![TaskStatus::Running]
    );
    s.store
        .lock()
        .unwrap()
        .set_revert(&parent, Some(json!({ "messageID": call_id }).to_string()));
    assert_eq!(
        s.state(true, NOW, None, true, true)
            .unwrap()
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_hidden", TaskStatus::Completed)]
    );
}

// Original test: "ends no newer call to a child with a background notice that answers an older one, landed late"
#[test]
fn ends_no_newer_call_with_late_background_notice_for_older_one() {
    let mut s = FixtureStore::new("ses_parent", true);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 30 * MIN);
    s.session("ses_child", NOW - 20 * MIN, SessionExtra::default());
    s.call("ses_child", NOW - 20 * MIN, "background", json!({}));
    s.prompt("ses_child", NOW - 20 * MIN);
    s.idle("ses_child", NOW - 15 * MIN, "succeeded");
    s.call(
        "ses_child",
        NOW - 10 * MIN,
        "running",
        json!({ "sessionID": "ses_child" }),
    );
    s.prompt("ses_child", NOW - 10 * MIN);
    s.idle("ses_child", NOW - 9 * MIN, "succeeded");
    s.notice("ses_child", NOW - 8 * MIN, "completed", NOW - 20 * MIN);

    assert_eq!(
        s.state(true, NOW, None, true, true)
            .unwrap()
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_child", TaskStatus::Running)]
    );
    s.call("ses_child", NOW - 5 * MIN, "completed", json!({}));
    assert_eq!(
        s.state(true, NOW, None, true, true)
            .unwrap()
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_child", TaskStatus::Completed)]
    );
}

// Original test: "ends a newer call that joined a child's background job with that job's notice, named before it"
#[test]
fn ends_newer_call_that_joined_background_job_with_that_jobs_notice() {
    let mut s = FixtureStore::new("ses_parent", true);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 30 * MIN);
    s.session("ses_child", NOW - 20 * MIN, SessionExtra::default());
    s.call("ses_child", NOW - 20 * MIN, "background", json!({}));
    s.prompt("ses_child", NOW - 20 * MIN);
    s.call(
        "ses_child",
        NOW - 10 * MIN,
        "background",
        json!({ "sessionID": "ses_child" }),
    );
    s.prompt("ses_child", NOW - 10 * MIN);
    s.idle("ses_child", NOW - 9 * MIN, "succeeded");
    s.notice("ses_child", NOW - 8 * MIN, "completed", NOW - 20 * MIN);

    assert_eq!(
        s.state(true, NOW, None, true, true)
            .unwrap()
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_child", TaskStatus::Completed)]
    );
}

// Original test: "lets an older call tell once a staged /undo hides a newer one to the same child"
#[test]
fn lets_an_older_call_tell_once_staged_undo_hides_newer_one() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 30 * MIN);
    s.session("ses_child", NOW - 20 * MIN, SessionExtra::default());
    s.call("ses_child", NOW - 20 * MIN, "background", json!({}));
    s.prompt("ses_child", NOW - 20 * MIN);
    s.idle("ses_child", NOW - 19 * MIN, "succeeded");
    let hidden = s.call(
        "ses_child",
        NOW - 10 * MIN,
        "completed",
        json!({ "sessionID": "ses_child" }),
    );
    s.store
        .lock()
        .unwrap()
        .set_revert(&parent, Some(json!({ "messageID": hidden }).to_string()));

    assert_eq!(
        s.state(true, NOW, None, true, true)
            .unwrap()
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_child", TaskStatus::Running)]
    );
}

// Original test: "takes a child woken in the same millisecond its parent was told it ended as woken"
#[test]
fn takes_child_woken_in_same_millisecond_as_parent_end_as_woken() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 30 * MIN);
    s.session("ses_child", NOW - 20 * MIN, SessionExtra::default());
    s.call("ses_child", NOW - 20 * MIN, "running", json!({}));
    s.prompt("ses_child", NOW - 20 * MIN);
    s.idle("ses_child", NOW - 19 * MIN, "succeeded");
    s.call("ses_child", NOW - 10 * MIN, "completed", json!({}));
    s.add("ses_child", "synthetic", NOW - 10 * MIN + 500, json!({ "time": { "created": NOW - 10 * MIN + 500 }, "metadata": { "source": "shell" }, "text": "finished" }));

    assert_eq!(
        s.state(true, NOW, None, true, true)
            .unwrap()
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_child", TaskStatus::Running)]
    );
}

// Original test: "finds no subagents in a store without child sessions, and says nothing of one it cannot read"
#[test]
fn finds_no_subagents_in_v1_store_and_none_for_unreadable_store() {
    let reg = InMemoryStoreRegistry::new();
    reg.register(
        "v1.db",
        Arc::new(Mutex::new(InMemoryOpenCodeStore::legacy_v1())),
    );
    assert_eq!(
        opencode_subagent_state(&reg, "v1.db", "ses_parent", true, NOW, None, true, false),
        Some(OpencodeSubagentState::empty())
    );
    assert_eq!(
        opencode_subagent_state(
            &reg,
            "missing.db",
            "ses_parent",
            true,
            NOW,
            None,
            true,
            false
        ),
        None
    );
}

// Original test: "counts a pane's running subagents and tells each change once; a pane that leaves OpenCode counts none"
#[test]
fn counts_panes_running_subagents_and_tells_each_change_once() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    let (mut tracker, changes, resets) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(false)),
    );
    tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    assert!(resets.lock().unwrap().is_empty());
    assert!(changes.lock().unwrap().is_empty());

    s.prompt(&parent, NOW - 10 * MIN);
    s.session("ses_working", NOW - 5 * MIN, SessionExtra::default());
    s.prompt("ses_working", NOW - 5 * MIN);
    tracker.poll(None);
    assert_eq!(
        *changes.lock().unwrap(),
        vec![("w1:p1".to_string(), 1, 1, Some(NOW - 10 * MIN), false)]
    );
    assert_eq!(tracker.count_of("w1:p1"), 1);
    tracker.poll(None);
    assert_eq!(changes.lock().unwrap().len(), 1);

    s.idle("ses_working", NOW - MIN, "succeeded");
    let only: HashSet<String> = ["w1:p1".to_string()].into_iter().collect();
    tracker.poll(Some(&only));
    assert_eq!(
        changes.lock().unwrap().last().cloned(),
        Some(("w1:p1".to_string(), 0, 0, Some(NOW - 10 * MIN), false))
    );

    s.prompt("ses_working", NOW - 30_000);
    tracker.poll(None);
    assert_eq!(tracker.count_of("w1:p1"), 1);

    tracker.refresh(&[pane(None, Some("opencode"))], None);
    assert_eq!(tracker.count_of("w1:p1"), 0);
    assert_eq!(
        changes.lock().unwrap().last().cloned(),
        Some(("w1:p1".to_string(), 0, 0, None, false))
    );
    assert_eq!(
        tracker.session_of("w1:p1"),
        Some(PaneSessionBinding {
            path: s.path.clone(),
            session: parent.clone(),
            live: false,
        })
    );
    assert_eq!(
        tracker
            .tasks_of("w1:p1")
            .unwrap()
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_working", TaskStatus::Lost)]
    );

    tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    assert_eq!(tracker.count_of("w1:p1"), 1);
    assert_eq!(resets.lock().unwrap().len(), 1);

    tracker.refresh(&[pane(None, Some("shell"))], None);
    assert_eq!(tracker.count_of("w1:p1"), 0);
    assert_eq!(resets.lock().unwrap().len(), 1);

    tracker.refresh(&[pane(Some("ses_next"), Some("opencode"))], None);
    assert_eq!(resets.lock().unwrap().len(), 2);
    assert_eq!(
        tracker.session_of("w1:p1").map(|b| b.session).as_deref(),
        Some("ses_next")
    );

    tracker.refresh(&[], None);
    assert!(tracker.session_of("w1:p1").is_none());
}

// Original test: "drops another agent's wait when a pane first runs a session after it, never what the pane's own OpenCode turn was seen do"
#[test]
fn drops_another_agents_wait_when_pane_first_runs_opencode_after_it() {
    let s = FixtureStore::new("ses_parent", false);
    let (mut tracker, _, resets) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(false)),
    );
    tracker.refresh(&[pane(None, None)], None);
    tracker.refresh(&[pane(None, Some("opencode"))], None);
    tracker.refresh(&[pane(Some(&s.parent), Some("opencode"))], None);
    assert!(resets.lock().unwrap().is_empty());

    let mut p2_claude = pane(None, Some("claude"));
    p2_claude.pane_id = "w1:p2".to_string();
    tracker.refresh(&[p2_claude], None);
    let mut p2_oc = pane(Some(&s.parent), Some("opencode"));
    p2_oc.pane_id = "w1:p2".to_string();
    tracker.refresh(&[p2_oc], None);
    assert_eq!(*resets.lock().unwrap(), vec![("w1:p2".to_string(), true)]);

    let mut p2_next = pane(Some("ses_next"), Some("opencode"));
    p2_next.pane_id = "w1:p2".to_string();
    tracker.refresh(&[p2_next], None);
    assert_eq!(
        *resets.lock().unwrap(),
        vec![("w1:p2".to_string(), true), ("w1:p2".to_string(), false)]
    );
}

// Original test: "reads a session of a page of children at once, and counts every one that runs when more than a page do"
#[test]
fn reads_a_session_of_a_page_of_children_at_once_and_counts_all_when_over_page() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.prompt(&parent, NOW - 10 * MIN);
    for n in 0..(SUBAGENT_PAGE as i64 - 1) {
        let id = format!("ses_done{n}");
        s.session(&id, NOW - 40 * MIN + n, SessionExtra::default());
        s.idle(&id, NOW - 30 * MIN + n, "succeeded");
    }
    s.session("ses_working", NOW - 5 * MIN, SessionExtra::default());
    s.prompt("ses_working", NOW - 5 * MIN);

    let (mut tracker, _, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(false)),
    );
    let pending = tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    assert!(!pending);
    assert_eq!(tracker.count_of("w1:p1"), 1);

    let mut busy = FixtureStore::new("ses_parent", false);
    for n in 0..(SUBAGENT_PAGE as i64 + 5) {
        let id = format!("ses_run{n}");
        busy.session(&id, NOW - 5 * MIN + n, SessionExtra::default());
        busy.prompt(&id, NOW - 5 * MIN + n);
    }
    let all = busy.state(true, NOW, None, false, false).unwrap();
    assert_eq!(all.running, SUBAGENT_PAGE + 5);
    assert_eq!(all.unlisted, SUBAGENT_PAGE + 5 - RUNNING_LIMIT);
    assert_eq!(all.tasks.len(), RUNNING_LIMIT);
    assert_eq!(
        all.tasks[0].id,
        format!("ses_run{}", SUBAGENT_PAGE + 5 - RUNNING_LIMIT)
    );

    let (mut many, _, _) = make_tracker(
        busy.registry.clone(),
        Arc::new(Mutex::new(Some(busy.path.clone()))),
        Arc::new(AtomicBool::new(false)),
    );
    many.refresh(&[pane(Some(&busy.parent), Some("opencode"))], None);
    many.finish_pending_reads();
    assert_eq!(many.count_of("w1:p1"), SUBAGENT_PAGE + 5);
}

// Original test: "tells a pane that leaves its session while a read of it goes on at once, and drops what that read finds"
#[test]
fn tells_pane_that_leaves_session_while_read_goes_on_and_drops_stale_read() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    for n in 0..(SUBAGENT_PAGE as i64 + 5) {
        let id = format!("ses_done{n}");
        s.session(&id, NOW - 40 * MIN + n, SessionExtra::default());
        s.idle(&id, NOW - 30 * MIN + n, "succeeded");
    }
    s.session("ses_working", NOW - 5 * MIN, SessionExtra::default());
    s.prompt("ses_working", NOW - 5 * MIN);

    let (mut tracker, changes, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(false)),
    );
    tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    tracker.finish_pending_reads();
    assert_eq!(tracker.count_of("w1:p1"), 1);

    assert!(tracker.poll(None));
    tracker.refresh(&[pane(None, Some("opencode"))], None);
    assert_eq!(tracker.count_of("w1:p1"), 0);
    tracker.finish_pending_reads();
    assert_eq!(tracker.count_of("w1:p1"), 0);
    assert_eq!(
        changes.lock().unwrap().last().cloned(),
        Some(("w1:p1".to_string(), 0, 0, None, false))
    );

    tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    tracker.finish_pending_reads();
    for id in ["ses_other_a", "ses_other_b"] {
        s.session(
            id,
            NOW - 2 * MIN,
            SessionExtra {
                parent: Some(Some("ses_other")),
                ..Default::default()
            },
        );
        s.prompt(id, NOW - 2 * MIN);
    }
    assert!(tracker.poll(None));
    tracker.refresh(&[pane(Some("ses_other"), Some("opencode"))], None);
    assert_eq!(tracker.count_of("w1:p1"), 2);
    tracker.finish_pending_reads();
    assert_eq!(tracker.count_of("w1:p1"), 2);
}

// Original test: "reads a page of rows that failed part way again whole, and counts no child twice"
#[test]
fn reads_a_page_of_rows_that_failed_part_way_again_whole() {
    let mut s = FixtureStore::new("ses_parent", false);
    for id in ["ses_a", "ses_b"] {
        s.session(id, NOW - 5 * MIN, SessionExtra::default());
        s.prompt(id, NOW - 5 * MIN);
    }
    *s.store
        .lock()
        .unwrap()
        .fail_load_kept_run_once_at
        .lock()
        .unwrap() = Some(2);
    let state = paged_state(
        &s.registry,
        &s.path,
        &s.parent,
        true,
        NOW,
        None,
        false,
        None,
    )
    .unwrap();
    assert!(
        s.store
            .lock()
            .unwrap()
            .fail_load_kept_run_once_at
            .lock()
            .unwrap()
            .is_none()
    );
    assert_eq!(state.running, 2);
    assert_eq!(
        state
            .tasks
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        vec!["ses_a", "ses_b"]
    );
}

// Original test: "answers the route for the session the pane runs when the answer is given"
#[test]
fn answers_tasks_of_for_current_session_binding() {
    let mut s = FixtureStore::new("ses_parent", false);
    for n in 0..(SUBAGENT_PAGE as i64 + 5) {
        let id = format!("ses_done{n}");
        s.session(&id, NOW - 40 * MIN + n, SessionExtra::default());
        s.idle(&id, NOW - 30 * MIN + n, "succeeded");
    }
    s.session("ses_working", NOW - 5 * MIN, SessionExtra::default());
    s.prompt("ses_working", NOW - 5 * MIN);
    s.session(
        "ses_other_child",
        NOW - 2 * MIN,
        SessionExtra {
            parent: Some(Some("ses_other")),
            ..Default::default()
        },
    );
    s.prompt("ses_other_child", NOW - 2 * MIN);

    let (mut tracker, _, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(false)),
    );
    tracker.refresh(&[pane(Some(&s.parent), Some("opencode"))], None);
    tracker.finish_pending_reads();
    tracker.refresh(&[pane(Some("ses_other"), Some("opencode"))], None);
    let tasks = tracker.tasks_of("w1:p1").unwrap().tasks;
    assert_eq!(
        tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_other_child", TaskStatus::Running)]
    );
}

// Original test: "never takes a read of a pane begun before one it already took"
#[test]
fn never_takes_a_read_of_a_pane_begun_before_one_it_already_took() {
    let mut s = FixtureStore::new("ses_parent", false);
    s.session("ses_working", NOW - 5 * MIN, SessionExtra::default());
    s.prompt("ses_working", NOW - 5 * MIN);
    let (mut tracker, _, resets) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(false)),
    );
    let stale = tracker.begin_read();
    tracker.ensure(&pane(Some(&s.parent), Some("opencode")), None);
    tracker.poll(None);
    tracker.refresh(&[pane(None, Some("opencode"))], Some(stale));
    tracker.refresh(&[], Some(stale));
    assert_eq!(tracker.session_of("w1:p1").map(|b| b.live), Some(true));
    assert_eq!(tracker.count_of("w1:p1"), 1);
    tracker.refresh(&[pane(Some(&s.parent), Some("opencode"))], None);
    assert!(resets.lock().unwrap().is_empty());
}

// Original test: "holds a pane's count while its parent waits on a child that went idle, and drops it at the parent's answer"
#[test]
fn holds_panes_count_while_parent_waits_on_idle_child_and_drops_at_answer() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    let (mut tracker, changes, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(true)),
    );
    s.prompt(&parent, NOW - 10 * MIN);
    s.session("ses_fg", NOW - 5 * MIN, SessionExtra::default());
    s.call("ses_fg", NOW - 5 * MIN, "running", json!({}));
    s.prompt("ses_fg", NOW - 5 * MIN);
    tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    assert_eq!(tracker.count_of("w1:p1"), 1);
    s.idle("ses_fg", NOW - 4 * MIN, "succeeded");
    tracker.poll(None);
    assert_eq!(tracker.count_of("w1:p1"), 1);
    s.answer(
        NOW - 2 * MIN,
        "ses_fg",
        NOW - 5 * MIN,
        "completed",
        json!({}),
    );
    tracker.poll(None);
    assert_eq!(
        *changes.lock().unwrap(),
        vec![
            ("w1:p1".to_string(), 1, 1, Some(NOW - 10 * MIN), false),
            ("w1:p1".to_string(), 0, 0, Some(NOW - 10 * MIN), false),
        ]
    );
}

// Original test: "reads a parent row taken out and another put at its seq, and does not keep what the old one said"
#[test]
fn reads_parent_row_replaced_at_same_seq_without_keeping_old_state() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    let (mut tracker, _, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(true)),
    );
    s.prompt(&parent, NOW - 10 * MIN);
    s.session("ses_child", NOW - 5 * MIN, SessionExtra::default());
    let old_id = s.call("ses_child", NOW - 5 * MIN, "completed", json!({}));
    s.prompt("ses_child", NOW - 5 * MIN);
    s.step("ses_child", NOW - 4 * MIN, json!({}));
    tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    assert_eq!(tracker.count_of("w1:p1"), 0);

    let old_seq = s
        .store
        .lock()
        .unwrap()
        .messages
        .iter()
        .find(|m| m.id == old_id)
        .unwrap()
        .seq;
    s.store.lock().unwrap().delete_message(&old_id);
    let new_id = s.prompt(&parent, NOW - 6 * MIN);
    {
        let mut guard = s.store.lock().unwrap();
        let m = guard.messages.iter_mut().find(|m| m.id == new_id).unwrap();
        m.seq = old_seq;
    }
    tracker.poll(None);
    assert_eq!(tracker.count_of("w1:p1"), 1);
}

// Original test: "counts a turn's subagent in the frame that ends it however long the parent's history, once read before"
#[test]
fn counts_turns_subagent_immediately_after_long_parent_history_cached() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    for n in 0..(2 * SUBAGENT_PAGE as i64 + 5) {
        s.step(&parent, NOW - 30 * MIN + n, json!({}));
    }
    let (mut tracker, _, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(true)),
    );
    tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    tracker.finish_pending_reads();

    s.prompt(&parent, NOW - 5 * MIN);
    s.session("ses_fg", NOW - 4 * MIN, SessionExtra::default());
    s.call("ses_fg", NOW - 4 * MIN, "running", json!({}));
    s.prompt("ses_fg", NOW - 4 * MIN);
    s.idle("ses_fg", NOW - 3 * MIN, "succeeded");
    let only: HashSet<String> = ["w1:p1".to_string()].into_iter().collect();
    let pending = tracker.poll(Some(&only));
    assert!(!pending);
    assert_eq!(tracker.count_of("w1:p1"), 1);
}

// Original test: "counts a running child in the frame that ends a turn while a long parent history is first read"
#[test]
fn counts_running_child_immediately_while_long_parent_history_first_read() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    for n in 0..(2 * SUBAGENT_PAGE as i64 + 5) {
        s.step(&parent, NOW - 30 * MIN + n, json!({}));
    }
    s.prompt(&parent, NOW - 5 * MIN);
    s.session("ses_working", NOW - 4 * MIN, SessionExtra::default());
    s.prompt("ses_working", NOW - 4 * MIN);
    let (mut tracker, _, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(true)),
    );
    let pending = tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    assert!(pending);
    assert_eq!(tracker.count_of("w1:p1"), 1);
    tracker.finish_pending_reads();
    assert_eq!(tracker.count_of("w1:p1"), 1);
}

// Original test: "reads again a call answered in place at an older time than the read before saw (a clock set back)"
#[test]
fn reads_again_call_answered_in_place_at_older_timestamp() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    let (mut tracker, _, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(true)),
    );
    s.prompt(&parent, NOW - 10 * MIN);
    s.session("ses_fg", NOW - 5 * MIN, SessionExtra::default());
    s.call("ses_fg", NOW - 5 * MIN, "running", json!({}));
    s.prompt("ses_fg", NOW - 5 * MIN);
    s.idle("ses_fg", NOW - 4 * MIN, "succeeded");
    tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    assert_eq!(tracker.count_of("w1:p1"), 1);
    s.answer(
        NOW - 30 * MIN,
        "ses_fg",
        NOW - 5 * MIN,
        "completed",
        json!({}),
    );
    tracker.poll(None);
    assert_eq!(tracker.count_of("w1:p1"), 0);
}

// Original test: "says a count that fell only because Settings -> Read OpenCode subagent ends from their session was turned off ended nothing"
#[test]
fn marks_toggled_true_when_parent_ends_setting_turns_off() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    let parent_ends = Arc::new(AtomicBool::new(true));
    let (mut tracker, changes, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::clone(&parent_ends),
    );
    s.prompt(&parent, NOW - 10 * MIN);
    s.session("ses_fg", NOW - 5 * MIN, SessionExtra::default());
    s.call("ses_fg", NOW - 5 * MIN, "running", json!({}));
    s.prompt("ses_fg", NOW - 5 * MIN);
    s.idle("ses_fg", NOW - 4 * MIN, "succeeded");
    tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    parent_ends.store(false, Ordering::Relaxed);
    tracker.poll(None);
    assert_eq!(
        *changes.lock().unwrap(),
        vec![
            ("w1:p1".to_string(), 1, 1, Some(NOW - 10 * MIN), false),
            ("w1:p1".to_string(), 0, 0, Some(NOW - 10 * MIN), true),
        ]
    );
}

// Original test: "takes a notice set aside for a waited call once that call is answered as having joined the notice's job"
#[test]
fn takes_notice_set_aside_for_waited_call_once_answered_as_joined() {
    let mut s = FixtureStore::new("ses_parent", true);
    let parent = s.parent.clone();
    let (mut tracker, _, _) = make_tracker(
        s.registry.clone(),
        Arc::new(Mutex::new(Some(s.path.clone()))),
        Arc::new(AtomicBool::new(true)),
    );
    s.prompt(&parent, NOW - 30 * MIN);
    s.session("ses_child", NOW - 20 * MIN, SessionExtra::default());
    s.call("ses_child", NOW - 20 * MIN, "background", json!({}));
    s.prompt("ses_child", NOW - 20 * MIN);
    s.call(
        "ses_child",
        NOW - 10 * MIN,
        "running",
        json!({ "sessionID": "ses_child" }),
    );
    s.prompt("ses_child", NOW - 10 * MIN);
    s.idle("ses_child", NOW - 9 * MIN, "succeeded");
    s.notice("ses_child", NOW - 8 * MIN, "completed", NOW - 20 * MIN);
    s.prompt(&parent, NOW - 7 * MIN);

    tracker.refresh(&[pane(Some(&parent), Some("opencode"))], None);
    tracker.finish_pending_reads();
    assert_eq!(tracker.count_of("w1:p1"), 1);

    s.answer(
        NOW - 6 * MIN,
        "ses_child",
        NOW - 10 * MIN,
        "background",
        json!({ "sessionID": "ses_child" }),
    );
    tracker.poll_all(None);
    assert_eq!(tracker.count_of("w1:p1"), 0);
}

// Original test: "keeps the count while the store cannot be read"
#[test]
fn keeps_the_count_while_the_store_cannot_be_read() {
    let mut s = FixtureStore::new("ses_parent", false);
    let path_cell = Arc::new(Mutex::new(Some(s.path.clone())));
    let (mut tracker, changes, _) = make_tracker(
        s.registry.clone(),
        Arc::clone(&path_cell),
        Arc::new(AtomicBool::new(false)),
    );
    s.session("ses_working", NOW - 5 * MIN, SessionExtra::default());
    s.prompt("ses_working", NOW - 5 * MIN);
    tracker.refresh(&[pane(Some(&s.parent), Some("opencode"))], None);
    assert_eq!(tracker.count_of("w1:p1"), 1);

    *path_cell.lock().unwrap() = Some("mem://missing.db".to_string());
    tracker.poll(None);
    assert_eq!(tracker.count_of("w1:p1"), 1);
    assert_eq!(changes.lock().unwrap().len(), 1);
}

// Original test: "answers the background tasks route with the pane's subagents, the live session's before a Claude one gone"
#[test]
fn paged_state_and_tasks_of_reflect_live_vs_lost_and_session_switch() {
    let mut s = FixtureStore::new("ses_parent", false);
    s.session("ses_working", NOW - 5 * MIN, SessionExtra::default());
    s.prompt("ses_working", NOW - 5 * MIN);

    let live = paged_state(&s.registry, &s.path, &s.parent, true, NOW, None, true, None).unwrap();
    assert_eq!(
        live.tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_working", TaskStatus::Running)]
    );
    let lost = paged_state(
        &s.registry,
        &s.path,
        &s.parent,
        false,
        NOW,
        None,
        true,
        None,
    )
    .unwrap();
    assert_eq!(
        lost.tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_working", TaskStatus::Lost)]
    );

    s.session(
        "ses_moved_child",
        NOW - MIN,
        SessionExtra {
            parent: Some(Some("ses_moved")),
            ..Default::default()
        },
    );
    s.prompt("ses_moved_child", NOW - MIN);
    let moved = paged_state(
        &s.registry,
        &s.path,
        "ses_moved",
        true,
        NOW,
        None,
        true,
        None,
    )
    .unwrap();
    assert_eq!(
        moved
            .tasks
            .iter()
            .map(|t| (t.id.as_str(), t.status))
            .collect::<Vec<_>>(),
        vec![("ses_moved_child", TaskStatus::Running)]
    );
}

// --- Additional coverage: opencode_agent_detail & 9-engine check ---

#[test]
fn reads_bounded_opencode_agent_detail_and_handles_refusals_and_revert() {
    let mut s = FixtureStore::new("ses_parent", false);
    let parent = s.parent.clone();
    s.session(
        "ses_child",
        NOW - 10 * MIN,
        SessionExtra {
            title: Some(Some("Inspect code")),
            agent: Some("explore"),
            ..Default::default()
        },
    );
    s.prompt("ses_child", NOW - 10 * MIN);
    s.add(
        "ses_child",
        "assistant",
        NOW - 9 * MIN,
        json!({
            "time": { "created": NOW - 9 * MIN },
            "content": [
                { "type": "text", "text": "Checking files" },
                { "type": "tool", "name": "read", "state": { "input": { "path": "src/lib.rs" } } }
            ]
        }),
    );
    let undone_id = s.add(
        "ses_child",
        "assistant",
        NOW - 8 * MIN,
        json!({
            "time": { "created": NOW - 8 * MIN },
            "content": [{ "type": "text", "text": "Hidden by undo" }]
        }),
    );
    s.add(
        &parent,
        "shell",
        NOW - 5 * MIN,
        json!({
            "metadata": { "background": true },
            "shellID": "sh_bg1",
            "command": "sleep 10",
            "status": "running"
        }),
    );

    // Full detail before revert
    let res = opencode_agent_detail(&s.registry, &s.path, &parent, "ses_child");
    match res {
        OpencodeAgentDetailResult::Detail { detail } => {
            assert_eq!(detail.agent_id, "ses_child");
            assert_eq!(detail.session_id, parent);
            assert_eq!(detail.title.as_deref(), Some("Inspect code"));
            assert_eq!(detail.agent.as_deref(), Some("explore"));
            assert_eq!(detail.prompt.as_deref(), Some("do it"));
            assert_eq!(detail.events.len(), 3);
            assert_eq!(detail.events[0].kind, DetailEventKind::Text);
            assert_eq!(detail.events[1].kind, DetailEventKind::Tool);
            assert_eq!(detail.events[1].text, r#"read {"path":"src/lib.rs"}"#);
            assert_eq!(detail.events[2].text, "Hidden by undo");
            assert!(!detail.truncated);
            assert!(!detail.incomplete);
            assert_eq!(detail.limits, DETAIL_LIMITS);
        }
        other => panic!("expected Detail, got {other:?}"),
    }

    // Staged /undo hides the second assistant message
    s.store.lock().unwrap().set_revert(
        "ses_child",
        Some(json!({ "messageID": undone_id }).to_string()),
    );
    match opencode_agent_detail(&s.registry, &s.path, &parent, "ses_child") {
        OpencodeAgentDetailResult::Detail { detail } => {
            assert_eq!(detail.events.len(), 2);
        }
        other => panic!("expected Detail after revert, got {other:?}"),
    }

    // Background shell ID returns Command refusal
    assert_eq!(
        opencode_agent_detail(&s.registry, &s.path, &parent, "sh_bg1"),
        OpencodeAgentDetailResult::Refusal {
            refusal: OpencodeAgentDetailRefusal::Command
        }
    );

    // Unknown child returns NotFound
    assert_eq!(
        opencode_agent_detail(&s.registry, &s.path, &parent, "ses_other"),
        OpencodeAgentDetailResult::Refusal {
            refusal: OpencodeAgentDetailRefusal::NotFound
        }
    );

    // Missing store returns Unavailable
    assert_eq!(
        opencode_agent_detail(&s.registry, "mem://absent.db", &parent, "ses_child"),
        OpencodeAgentDetailResult::Refusal {
            refusal: OpencodeAgentDetailRefusal::Unavailable
        }
    );
}

#[test]
fn enforces_nine_supported_engines_only() {
    for engine in [
        "agy", "claude", "codex", "grok", "kimi", "omp", "opencode", "pi", "zcode",
    ] {
        assert!(is_supported_engine(engine), "{engine} should be supported");
    }
    for pruned in [
        "hermes", "dsh", "kiro", "letta", "cmd", "devin", "copilot", "muse",
    ] {
        assert!(!is_supported_engine(pruned), "{pruned} should be rejected");
    }
}
