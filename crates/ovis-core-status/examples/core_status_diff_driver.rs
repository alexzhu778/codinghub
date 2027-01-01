//! Differential test driver for `ovis-core-status` against TypeScript `server/core/status.ts`.
//!
//! Reads JSONL sequence commands from stdin and writes JSONL step observations to stdout.

use std::io::{self, BufRead, Write};

use indexmap::IndexMap;
use ovis_core_status::{
    AgentStatus, PushEvent, StatusHub, StatusHubConfig, StatusHubHost, StatusServerMessage,
    TurnEvent, TurnPhase,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    Reset {
        now: i64,
    },
    Advance {
        ms: i64,
    },
    OnStatus {
        pane_id: String,
        status: String,
        agent: Option<String>,
    },
    OnFocus {
        pane_id: String,
        passing: bool,
    },
    OnPaneEnded {
        pane_id: String,
    },
    OnPaneClosed {
        pane_id: String,
    },
    OnPaneMoved {
        from: String,
        to: String,
        status: String,
    },
    OnStructureChange,
    OnHolderLost,
    HookTurn {
        pane_id: String,
        kind: String,
        turn: String,
        prompt: Option<String>,
        failed: bool,
    },
}

#[derive(Debug, Default)]
struct DriverHost {
    now: i64,
    frames: Vec<FrameObs>,
    pushes: Vec<PushObs>,
    pending_status: IndexMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
struct FrameObs {
    #[serde(rename = "type")]
    msg_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_failed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PushObs {
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
}

#[derive(Debug, Serialize)]
struct StepOutput {
    frames: Vec<FrameObs>,
    pushes: Vec<PushObs>,
    current: IndexMap<String, String>,
    queue_held: IndexMap<String, bool>,
}

impl StatusHubHost for DriverHost {
    fn now_ms(&self) -> i64 {
        self.now
    }

    fn broadcast(&mut self, msg: StatusServerMessage) {
        let obs = match msg {
            StatusServerMessage::PaneStatus {
                pane_id,
                agent_status,
                turn_failed,
                ..
            } => FrameObs {
                msg_type: "pane-status".to_owned(),
                pane_id: Some(pane_id),
                agent_status: Some(agent_status.as_str().to_owned()),
                turn_failed,
                from: None,
                to: None,
            },
            StatusServerMessage::PaneExited { pane_id } => FrameObs {
                msg_type: "pane-exited".to_owned(),
                pane_id: Some(pane_id),
                agent_status: None,
                turn_failed: None,
                from: None,
                to: None,
            },
            StatusServerMessage::PaneFocused { pane_id } => FrameObs {
                msg_type: "pane-focused".to_owned(),
                pane_id: Some(pane_id),
                agent_status: None,
                turn_failed: None,
                from: None,
                to: None,
            },
            StatusServerMessage::PaneMoved { from, to } => FrameObs {
                msg_type: "pane-moved".to_owned(),
                pane_id: None,
                agent_status: None,
                turn_failed: None,
                from: Some(from),
                to: Some(to),
            },
            StatusServerMessage::SessionChanged => FrameObs {
                msg_type: "session-changed".to_owned(),
                pane_id: None,
                agent_status: None,
                turn_failed: None,
                from: None,
                to: None,
            },
            StatusServerMessage::TerminalsLost => FrameObs {
                msg_type: "terminals-lost".to_owned(),
                pane_id: None,
                agent_status: None,
                turn_failed: None,
                from: None,
                to: None,
            },
        };
        self.frames.push(obs);
    }

    fn push_event(&mut self, event: PushEvent) {
        let obs = match event {
            PushEvent::Status {
                pane_id, status, ..
            } => Some(PushObs {
                kind: "status".to_owned(),
                pane_id: Some(pane_id),
                status: Some(status.as_str().to_owned()),
                from: None,
                to: None,
            }),
            PushEvent::Failed { pane_id, .. } => Some(PushObs {
                kind: "failed".to_owned(),
                pane_id: Some(pane_id),
                status: None,
                from: None,
                to: None,
            }),
            PushEvent::Ended { pane_id } => Some(PushObs {
                kind: "ended".to_owned(),
                pane_id: Some(pane_id),
                status: None,
                from: None,
                to: None,
            }),
            PushEvent::Closed { pane_id } => Some(PushObs {
                kind: "closed".to_owned(),
                pane_id: Some(pane_id),
                status: None,
                from: None,
                to: None,
            }),
            PushEvent::TerminalsLost => Some(PushObs {
                kind: "terminals_lost".to_owned(),
                pane_id: None,
                status: None,
                from: None,
                to: None,
            }),
            PushEvent::Moved { from, to, status } => Some(PushObs {
                kind: "moved".to_owned(),
                pane_id: None,
                status: Some(status.as_str().to_owned()),
                from: Some(from),
                to: Some(to),
            }),
            _ => None,
        };
        if let Some(o) = obs {
            self.pushes.push(o);
        }
    }

    fn pending_status(&mut self, pane_id: &str, status: AgentStatus) {
        self.pending_status
            .insert(pane_id.to_owned(), status.as_str().to_owned());
    }

    fn pending_forget(&mut self, pane_id: &str) {
        self.pending_status.shift_remove(pane_id);
    }
}

const PANES: [&str; 3] = ["w1:p1", "w1:p2", "w1:p3"];

fn make_hub() -> StatusHub {
    StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| Some("diff-herdr".to_owned())),
        Box::new(|| false),
    )
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    let mut host = DriverHost::default();
    let mut hub = make_hub();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(cmd) = serde_json::from_str::<Command>(&line) else {
            continue;
        };
        host.frames.clear();
        host.pushes.clear();

        match cmd {
            Command::Reset { now } => {
                host = DriverHost {
                    now,
                    ..DriverHost::default()
                };
                hub = make_hub();
            }
            Command::Advance { ms } => {
                host.now = host.now.saturating_add(ms);
            }
            Command::OnStatus {
                pane_id,
                status,
                agent,
            } => {
                let _ = hub.on_status(
                    &mut host,
                    &pane_id,
                    AgentStatus::from_str_lossy(&status),
                    agent.as_deref(),
                    None,
                    None,
                );
            }
            Command::OnFocus { pane_id, passing } => {
                hub.on_focus(&mut host, &pane_id, passing);
            }
            Command::OnPaneEnded { pane_id } => {
                hub.on_pane_ended(&mut host, &pane_id);
            }
            Command::OnPaneClosed { pane_id } => {
                hub.on_pane_closed(&mut host, &pane_id);
            }
            Command::OnPaneMoved { from, to, status } => {
                hub.on_pane_moved(&mut host, &from, &to, AgentStatus::from_str_lossy(&status));
            }
            Command::OnStructureChange => {
                hub.on_structure_change(&mut host);
            }
            Command::OnHolderLost => {
                hub.on_holder_lost(&mut host);
            }
            Command::HookTurn {
                pane_id,
                kind,
                turn,
                prompt,
                failed,
            } => {
                let phase = if turn == "began" {
                    TurnPhase::Began
                } else {
                    TurnPhase::Ended
                };
                hub.hook_turn(
                    &mut host,
                    &pane_id,
                    &kind,
                    TurnEvent {
                        turn: phase,
                        prompt,
                        failed,
                        transcript: None,
                    },
                );
            }
        }

        let mut current = IndexMap::new();
        let mut queue_held = IndexMap::new();
        for p in PANES {
            if let Some(st) = hub.completions().current(p) {
                current.insert(p.to_owned(), st.as_str().to_owned());
            }
            queue_held.insert(p.to_owned(), hub.queue_held(&host, p, false));
        }

        let step = StepOutput {
            frames: host.frames.clone(),
            pushes: host.pushes.clone(),
            current,
            queue_held,
        };
        if let Ok(encoded) = serde_json::to_string(&step) {
            let _ = writeln!(out, "{encoded}");
            let _ = out.flush();
        }
    }
}
