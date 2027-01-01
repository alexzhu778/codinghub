#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use ovis_claude_subagents::{
    AgentSessionRef, BusySource, ClaudeSubagentDeps, ClaudeSubagentStatus, DetailEvent, HerdrPane,
    HistoryEvidence, ResolvedSession, background_agent_detail, background_command,
    claude_subagent_state, claude_subagents, command_terminals, fit_detail, forget_subagents,
    line_notifications, subagent_details, subagents_signature, task_notification, valid_detail_id,
    whole_claude_subagents,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Forget,
    TaskNotification {
        content: String,
    },
    LineNotifications {
        line: String,
    },
    CommandTerminals {
        line: String,
        session: String,
    },
    ValidDetailId {
        id: String,
    },
    FitDetail {
        prompt: Option<String>,
        events: Vec<DetailEvent>,
        truncated: bool,
    },
    SubagentsSignature {
        #[serde(rename = "parentPath")]
        parent_path: String,
        watch: Vec<String>,
        now: i64,
    },
    SubagentDetails {
        #[serde(rename = "parentPath")]
        parent_path: String,
        ids: Vec<String>,
    },
    BackgroundAgentDetail {
        #[serde(rename = "parentPath")]
        parent_path: String,
        #[serde(rename = "agentId")]
        agent_id: String,
    },
    BackgroundCommand {
        #[serde(rename = "parentPath")]
        parent_path: String,
        id: String,
    },
    ClaudeSubagentState {
        #[serde(rename = "parentPath")]
        parent_path: String,
        live: bool,
        now: i64,
        since: Option<i64>,
        #[serde(default)]
        has_history: bool,
        history: Option<HistoryEvidence>,
    },
    ClaudeSubagents {
        #[serde(rename = "parentPath")]
        parent_path: String,
        live: bool,
        now: i64,
        since: Option<i64>,
    },
    WholeClaudeSubagents {
        #[serde(rename = "parentPath")]
        parent_path: String,
        live: bool,
        now: i64,
        since: Option<i64>,
    },
    StatusNew {
        #[serde(rename = "refreshMs")]
        refresh_ms: i64,
        now: i64,
    },
    StatusSetNow {
        now: i64,
    },
    StatusRefresh {
        panes: Vec<PaneInput>,
        resolved: HashMap<String, Option<ResolvedSession>>,
        #[serde(default)]
        pids: HashMap<String, Option<u32>>,
        #[serde(rename = "paneIds")]
        pane_ids: Vec<String>,
    },
    StatusPoll {
        only: Option<String>,
        #[serde(rename = "paneIds")]
        pane_ids: Vec<String>,
    },
    StatusBusy {
        #[serde(rename = "paneId")]
        pane_id: String,
        source: BusySource,
        #[serde(rename = "sentAt")]
        sent_at: Option<i64>,
        #[serde(rename = "paneIds")]
        pane_ids: Vec<String>,
    },
    StatusQuiet {
        #[serde(rename = "paneId")]
        pane_id: String,
        event: bool,
        #[serde(rename = "paneIds")]
        pane_ids: Vec<String>,
    },
    StatusRestsOnNow {
        #[serde(rename = "paneId")]
        pane_id: String,
        #[serde(rename = "paneIds")]
        pane_ids: Vec<String>,
    },
    StatusLoopHoldsNow {
        #[serde(rename = "paneId")]
        pane_id: String,
        #[serde(rename = "paneIds")]
        pane_ids: Vec<String>,
    },
    StatusStop,
}

#[derive(Debug, Deserialize)]
struct PaneInput {
    pane_id: String,
    agent: Option<String>,
    cwd: Option<String>,
    agent_session: Option<AgentSessionRef>,
}

impl From<PaneInput> for HerdrPane {
    fn from(p: PaneInput) -> Self {
        HerdrPane {
            pane_id: p.pane_id,
            agent: p.agent,
            cwd: p.cwd,
            agent_session: p.agent_session,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ChangeRecord {
    pane_id: String,
    running: usize,
    turn_running: usize,
    prompt_at: Option<i64>,
    resting: bool,
}

#[derive(Debug, Clone, Serialize)]
struct PaneSnapshot {
    count: usize,
    holds_queue: bool,
    loop_holds: bool,
    loop_told: bool,
    rests_on: bool,
    session_id: Option<String>,
    session_path: Option<String>,
    session_live: Option<bool>,
}

struct StatusHarness {
    status: ClaudeSubagentStatus,
    clock: Arc<AtomicI64>,
    resolved: Arc<Mutex<HashMap<String, Option<ResolvedSession>>>>,
    pids: Arc<Mutex<HashMap<String, Option<u32>>>>,
    changes: Arc<Mutex<Vec<ChangeRecord>>>,
    resets: Arc<Mutex<Vec<String>>>,
}

impl StatusHarness {
    fn new(refresh_ms: i64, now: i64) -> Self {
        let clock = Arc::new(AtomicI64::new(now));
        let resolved: Arc<Mutex<HashMap<String, Option<ResolvedSession>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pids: Arc<Mutex<HashMap<String, Option<u32>>>> = Arc::new(Mutex::new(HashMap::new()));
        let changes: Arc<Mutex<Vec<ChangeRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let resets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let res_clone = Arc::clone(&resolved);
        let pid_clone = Arc::clone(&pids);
        let ch_clone = Arc::clone(&changes);
        let rst_clone = Arc::clone(&resets);
        let clk_clone = Arc::clone(&clock);

        let mut deps = ClaudeSubagentDeps::new(
            move |pane| {
                res_clone
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&pane.pane_id).cloned().flatten())
            },
            move |pane_id, running, turn_running, prompt_at, resting| {
                if let Ok(mut g) = ch_clone.lock() {
                    g.push(ChangeRecord {
                        pane_id: pane_id.to_string(),
                        running,
                        turn_running,
                        prompt_at,
                        resting,
                    });
                }
            },
        );
        deps.pid = Some(Box::new(move |pane| {
            pid_clone
                .lock()
                .ok()
                .and_then(|g| g.get(&pane.pane_id).cloned().flatten())
        }));
        deps.on_reset = Some(Box::new(move |pane_id| {
            if let Ok(mut g) = rst_clone.lock() {
                g.push(pane_id.to_string());
            }
        }));
        deps.refresh_ms = refresh_ms;
        deps.now = Box::new(move || clk_clone.load(Ordering::Relaxed));

        Self {
            status: ClaudeSubagentStatus::new(deps),
            clock,
            resolved,
            pids,
            changes,
            resets,
        }
    }

    fn take_events(&self) -> (Vec<ChangeRecord>, Vec<String>) {
        let ch = self
            .changes
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        let rs = self
            .resets
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        (ch, rs)
    }

    fn snapshots(&self, pane_ids: &[String]) -> HashMap<String, PaneSnapshot> {
        let mut out = HashMap::new();
        for id in pane_ids {
            let sess = self.status.session_of(id);
            out.insert(
                id.clone(),
                PaneSnapshot {
                    count: self.status.count_of(id),
                    holds_queue: self.status.holds_queue(id),
                    loop_holds: self.status.loop_holds(id),
                    loop_told: self.status.loop_told(id),
                    rests_on: self.status.rests_on(id),
                    session_id: self.status.session_id_of(id),
                    session_path: sess.as_ref().map(|s| s.path.clone()),
                    session_live: sess.as_ref().map(|s| s.live),
                },
            );
        }
        out
    }
}

fn handle(req: Request, harness: &mut Option<StatusHarness>) -> Value {
    match req {
        Request::Forget => {
            forget_subagents();
            json!(null)
        }
        Request::TaskNotification { content } => json!(task_notification(&content)),
        Request::LineNotifications { line } => json!(line_notifications(&line)),
        Request::CommandTerminals { line, session } => {
            json!(command_terminals(&line, &session))
        }
        Request::ValidDetailId { id } => json!(valid_detail_id(&id)),
        Request::FitDetail {
            prompt,
            events,
            truncated,
        } => json!(fit_detail(prompt, events, truncated)),
        Request::SubagentsSignature {
            parent_path,
            watch,
            now,
        } => json!(subagents_signature(Path::new(&parent_path), &watch, now)),
        Request::SubagentDetails { parent_path, ids } => {
            let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            json!(subagent_details(Path::new(&parent_path), id_refs))
        }
        Request::BackgroundAgentDetail {
            parent_path,
            agent_id,
        } => json!(background_agent_detail(Path::new(&parent_path), &agent_id)),
        Request::BackgroundCommand { parent_path, id } => {
            json!(background_command(Path::new(&parent_path), &id))
        }
        Request::ClaudeSubagentState {
            parent_path,
            live,
            now,
            since,
            has_history,
            history,
        } => {
            let hist_arg = if has_history {
                Some(history.as_ref())
            } else {
                None
            };
            json!(claude_subagent_state(
                Path::new(&parent_path),
                live,
                now,
                since,
                hist_arg
            ))
        }
        Request::ClaudeSubagents {
            parent_path,
            live,
            now,
            since,
        } => json!(claude_subagents(Path::new(&parent_path), live, now, since)),
        Request::WholeClaudeSubagents {
            parent_path,
            live,
            now,
            since,
        } => json!(whole_claude_subagents(
            Path::new(&parent_path),
            live,
            now,
            since,
            None,
            || now,
            None
        )),
        Request::StatusNew { refresh_ms, now } => {
            *harness = Some(StatusHarness::new(refresh_ms, now));
            json!(true)
        }
        Request::StatusSetNow { now } => {
            if let Some(h) = harness.as_ref() {
                h.clock.store(now, Ordering::Relaxed);
            }
            json!(true)
        }
        Request::StatusRefresh {
            panes,
            resolved,
            pids,
            pane_ids,
        } => {
            if let Some(h) = harness.as_mut() {
                if let Ok(mut g) = h.resolved.lock() {
                    *g = resolved;
                }
                if let Ok(mut g) = h.pids.lock() {
                    *g = pids;
                }
                let converted: Vec<HerdrPane> = panes.into_iter().map(Into::into).collect();
                h.status.refresh(&converted);
                let (changes, resets) = h.take_events();
                let states = h.snapshots(&pane_ids);
                json!({ "changes": changes, "resets": resets, "states": states })
            } else {
                json!(null)
            }
        }
        Request::StatusPoll { only, pane_ids } => {
            if let Some(h) = harness.as_mut() {
                h.status.poll(only.as_deref());
                let (changes, resets) = h.take_events();
                let states = h.snapshots(&pane_ids);
                json!({ "changes": changes, "resets": resets, "states": states })
            } else {
                json!(null)
            }
        }
        Request::StatusBusy {
            pane_id,
            source,
            sent_at,
            pane_ids,
        } => {
            if let Some(h) = harness.as_mut() {
                h.status.busy(&pane_id, source, sent_at);
                let (changes, resets) = h.take_events();
                let states = h.snapshots(&pane_ids);
                json!({ "changes": changes, "resets": resets, "states": states })
            } else {
                json!(null)
            }
        }
        Request::StatusQuiet {
            pane_id,
            event,
            pane_ids,
        } => {
            if let Some(h) = harness.as_mut() {
                h.status.quiet(&pane_id, event);
                let (changes, resets) = h.take_events();
                let states = h.snapshots(&pane_ids);
                json!({ "changes": changes, "resets": resets, "states": states })
            } else {
                json!(null)
            }
        }
        Request::StatusRestsOnNow { pane_id, pane_ids } => {
            if let Some(h) = harness.as_mut() {
                let value = h.status.rests_on_now(&pane_id);
                let (changes, resets) = h.take_events();
                let states = h.snapshots(&pane_ids);
                json!({ "value": value, "changes": changes, "resets": resets, "states": states })
            } else {
                json!(null)
            }
        }
        Request::StatusLoopHoldsNow { pane_id, pane_ids } => {
            if let Some(h) = harness.as_mut() {
                let value = h.status.loop_holds_now(&pane_id);
                let (changes, resets) = h.take_events();
                let states = h.snapshots(&pane_ids);
                json!({ "value": value, "changes": changes, "resets": resets, "states": states })
            } else {
                json!(null)
            }
        }
        Request::StatusStop => {
            if let Some(h) = harness.as_mut() {
                h.status.stop();
            }
            json!(true)
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut harness: Option<StatusHarness> = None;

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => {
                let result = handle(req, &mut harness);
                json!({ "ok": true, "result": result })
            }
            Err(err) => json!({ "ok": false, "error": err.to_string() }),
        };
        if serde_json::to_writer(&mut out, &resp).is_err() {
            break;
        }
        if writeln!(out).is_err() || out.flush().is_err() {
            break;
        }
    }
}
