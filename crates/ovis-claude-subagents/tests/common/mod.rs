#![allow(dead_code)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ovis_claude_subagents::{
    AgentSessionRef, HerdrPane, NoopCommandHistoryProvider, OmoTask, claude_subagents,
    forget_subagents, format_iso_timestamp, parse_iso_timestamp, set_detail_io_hooks,
    set_global_history_provider,
};
use serde_json::{Value, json};
use std::sync::Arc;

pub const SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";

pub fn now_const() -> i64 {
    parse_iso_timestamp("2026-10-06T12:00:00.000Z").unwrap()
}

pub fn at(minutes: i64) -> String {
    format_iso_timestamp(now_const() - 60 * 60 * 1000 + minutes * 60 * 1000)
}

pub fn at_ms(minutes: i64) -> i64 {
    now_const() - 60 * 60 * 1000 + minutes * 60 * 1000
}

pub fn json_line(v: &Value) -> String {
    format!("{}\n", serde_json::to_string(v).unwrap())
}

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
static GLOBAL_LOCK: Mutex<()> = Mutex::new(());

pub fn lock_test() -> MutexGuard<'static, ()> {
    let guard = GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_detail_io_hooks(None);
    set_global_history_provider(Arc::new(NoopCommandHistoryProvider));
    forget_subagents();
    guard
}

pub struct TempSession {
    pub root: PathBuf,
    pub path: PathBuf,
    pub dir: PathBuf,
}

impl Drop for TempSession {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl TempSession {
    pub fn new() -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("os-{}-{seq}", std::process::id()));
        let project = root.join("p");
        let path = project.join(format!("{SESSION_ID}.jsonl"));
        let dir = project.join(SESSION_ID).join("subagents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &path,
            json_line(&json!({
                "type": "user",
                "timestamp": at(0),
                "message": { "role": "user", "content": "go" }
            })),
        )
        .unwrap();
        Self { root, path, dir }
    }

    pub fn parent(&self, entry: &Value) {
        append_str(&self.path, &json_line(entry));
    }

    pub fn agent(&self, id: &str) -> PathBuf {
        self.agent_opts(id, None, None, None, Some(&[(1, 10), (2, 20)]))
    }

    pub fn agent_opts(
        &self,
        id: &str,
        description: Option<&str>,
        agent_type: Option<&str>,
        tool_use_id: Option<&str>,
        steps: Option<&[(i64, u64)]>,
    ) -> PathBuf {
        let meta = json!({
            "agentType": agent_type.unwrap_or("reviewer"),
            "description": description.unwrap_or(&format!("task {id}")),
            "toolUseId": tool_use_id.unwrap_or(&format!("toolu_{id}")),
            "spawnDepth": 1,
            "requestShape": "background"
        });
        fs::write(
            self.dir.join(format!("agent-{id}.meta.json")),
            serde_json::to_string(&meta).unwrap(),
        )
        .unwrap();
        let file = self.dir.join(format!("agent-{id}.jsonl"));
        fs::write(&file, "").unwrap();
        if let Some(st) = steps {
            for &(minute, output) in st {
                self.work(id, minute, output, 1);
            }
        }
        file
    }

    pub fn work(&self, id: &str, minute: i64, output: u64, tools: usize) {
        let file = self.dir.join(format!("agent-{id}.jsonl"));
        append_str(
            &file,
            &json_line(&json!({
                "isSidechain": true,
                "sessionId": SESSION_ID,
                "agentId": id,
                "type": "user",
                "timestamp": at(minute),
                "message": { "role": "user", "content": "x" }
            })),
        );
        let content: Vec<Value> = (0..tools)
            .map(|_| json!({ "type": "tool_use", "id": "t", "name": "Read", "input": {} }))
            .collect();
        append_str(
            &file,
            &json_line(&json!({
                "isSidechain": true,
                "sessionId": SESSION_ID,
                "agentId": id,
                "type": "assistant",
                "timestamp": at(minute),
                "message": {
                    "id": format!("m{minute}"),
                    "model": "claude-opus-5",
                    "usage": {
                        "input_tokens": 2,
                        "cache_read_input_tokens": 100,
                        "cache_creation_input_tokens": 5,
                        "output_tokens": output
                    },
                    "content": content
                }
            })),
        );
    }

    pub fn bash(&self, task_id: &str, minute: i64, description: Option<&str>, file: Option<&Path>) {
        let mut input = serde_json::Map::new();
        input.insert("command".into(), json!("bun test"));
        if let Some(desc) = description {
            input.insert("description".into(), json!(desc));
        }
        input.insert("run_in_background".into(), json!(true));
        let e1 = json!({
            "type": "assistant",
            "timestamp": at(minute),
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": format!("toolu_{task_id}"),
                    "name": "Bash",
                    "input": input
                }]
            }
        });
        let e2 = json!({
            "type": "user",
            "timestamp": at(minute),
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": format!("toolu_{task_id}"),
                    "content": format!("Command running in background with ID: {task_id}.")
                }]
            },
            "toolUseResult": {
                "stdout": "",
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "backgroundTaskId": task_id
            }
        });
        if let Some(f) = file {
            let mut m1 = e1.as_object().unwrap().clone();
            m1.insert("isSidechain".into(), json!(true));
            let mut m2 = e2.as_object().unwrap().clone();
            m2.insert("isSidechain".into(), json!(true));
            append_str(f, &json_line(&Value::Object(m1)));
            append_str(f, &json_line(&Value::Object(m2)));
        } else {
            self.parent(&e1);
            self.parent(&e2);
        }
    }

    pub fn prompt(&self, minute: i64, origin: Option<&str>) {
        let mut obj = serde_json::Map::new();
        obj.insert("type".into(), json!("user"));
        obj.insert("timestamp".into(), json!(at(minute)));
        obj.insert("permissionMode".into(), json!("default"));
        if let Some(orig) = origin {
            obj.insert("origin".into(), json!({ "kind": orig }));
        }
        obj.insert(
            "message".into(),
            json!({ "role": "user", "content": "next" }),
        );
        self.parent(&Value::Object(obj));
    }

    pub fn notify(
        &self,
        id: &str,
        minute: i64,
        status: Option<&str>,
        tool_use_id: Option<&str>,
        summary: Option<&str>,
        carriers: Option<&[&str]>,
    ) {
        let st = status.unwrap_or("completed");
        let default_tid = format!("toolu_{id}");
        let tid = tool_use_id.unwrap_or(&default_tid);
        let default_sum = format!("Agent \"task {id}\" finished");
        let sum = summary.unwrap_or(&default_sum);
        let block = format!(
            "<task-notification>\n<task-id>{id}</task-id>\n<tool-use-id>{tid}</tool-use-id>\n<status>{st}</status>\n<summary>{sum}</summary>\n<result>the answer</result>\n</task-notification>"
        );
        let ts = at(minute);
        let list = carriers.unwrap_or(&["queue", "user", "attachment"]);
        for &c in list {
            match c {
                "queue" => self.parent(&json!({
                    "type": "queue-operation",
                    "operation": "enqueue",
                    "timestamp": ts,
                    "content": block
                })),
                "user" => self.parent(&json!({
                    "type": "user",
                    "timestamp": ts,
                    "message": { "role": "user", "content": block }
                })),
                _ => self.parent(&json!({
                    "type": "attachment",
                    "timestamp": ts,
                    "attachment": {
                        "type": "queued_command",
                        "commandMode": "task-notification",
                        "prompt": block
                    }
                })),
            }
        }
    }
}

pub fn append_str(path: &Path, text: &str) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(text.as_bytes()).unwrap();
}

pub fn set_mtime_ms(path: &Path, ms: i64) {
    let f = fs::File::open(path).unwrap();
    let t = if ms >= 0 {
        UNIX_EPOCH + Duration::from_millis(ms as u64)
    } else {
        UNIX_EPOCH
    };
    let times = fs::FileTimes::new().set_modified(t).set_accessed(t);
    f.set_times(times).unwrap();
}

pub fn ids(path: &Path, live: bool) -> Vec<String> {
    claude_subagents(path, live, now_const(), None)
        .into_iter()
        .map(|t| format!("{}:{}", t.id, status_str(t.status)))
        .collect()
}

pub fn status_str(s: ovis_claude_subagents::TaskStatus) -> &'static str {
    match s {
        ovis_claude_subagents::TaskStatus::Running => "running",
        ovis_claude_subagents::TaskStatus::Completed => "completed",
        ovis_claude_subagents::TaskStatus::Failed => "failed",
        ovis_claude_subagents::TaskStatus::Cancelled => "cancelled",
        ovis_claude_subagents::TaskStatus::Lost => "lost",
    }
}

pub fn make_pane(id: &str, agent: Option<&str>, session: &str) -> HerdrPane {
    HerdrPane {
        pane_id: id.to_string(),
        agent: agent.map(ToString::to_string),
        cwd: Some("/work".to_string()),
        agent_session: Some(AgentSessionRef {
            value: session.to_string(),
        }),
    }
}

pub fn make_temp_dir(prefix: &str) -> PathBuf {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
    fs::create_dir_all(&p).unwrap();
    p
}

pub fn task_summary(tasks: &[OmoTask]) -> Vec<String> {
    tasks
        .iter()
        .map(|t| format!("{}:{}", t.id, status_str(t.status)))
        .collect()
}

pub fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
