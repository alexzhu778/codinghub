#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use ovis_conv_aux::command_data_send::{CommandDataRoute, codex_disagrees, command_data_route};
use ovis_conv_aux::completion::{CompletionTracker, SnapshotReadTicket};
use ovis_conv_aux::conversation_metadata::{
    MetadataFold, PiAgentDir, claude_setting, parse_conversation_metadata,
};
use ovis_conv_aux::conversation_search::{
    SearchConversationOptions, search_conversation_pages, search_pattern,
};
use ovis_conv_aux::finishes::{Finishes, finish_herdr_identity, herdr_lifetime};
use ovis_conv_aux::skill_invocations::{
    agy_invoked_skills, claude_command_echo, grok_prompt_skill,
};
use ovis_conversation_and_ledgers::conversation_shared::{
    ConversationPage, RecognizedConversation,
};
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, ConversationTurn};
use ovis_herdr_core_proto::pipe::Platform;
use ovis_outcome::outcome::{CommandInvocation, CommandSend};
use ovis_pane_state::{AgentSessionInfo, AgentStatus, HerdrPane, SessionSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Reset {
        herdr_id: String,
        #[serde(default)]
        reported_only: bool,
    },
    Observe {
        pane_id: String,
        status: String,
        agent: Option<String>,
    },
    Forget {
        pane_id: String,
    },
    MovePane {
        from: String,
        to: String,
    },
    BeginSnapshot,
    Reconcile {
        ticket: Option<u64>,
        panes: Vec<PaneSpec>,
    },
    HerdrIdentity {
        path: Option<String>,
        platform: String,
    },
    ParseMetadata {
        text: String,
        source: String,
        before: Option<ConversationMetadata>,
        pi_provider: Option<String>,
    },
    ClaudeSetting {
        value: Value,
    },
    SearchPages {
        query: String,
        pages: Vec<PageSpec>,
        before: Option<String>,
        history_id: Option<String>,
    },
    CommandRoute {
        agent: String,
        command_name: String,
        text: String,
    },
    CodexDisagrees {
        session_agent: Option<String>,
        session_kind: Option<String>,
        session_value: Option<String>,
        thread_id: String,
    },
    SkillClaude {
        text: String,
    },
    SkillGrok {
        content: Value,
    },
    SkillAgy {
        request: String,
        metadata: String,
    },
}

#[derive(Debug, Deserialize)]
struct PaneSpec {
    pane_id: String,
    status: String,
    agent: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PageSpec {
    history_id: String,
    cursor: Option<String>,
    turns: Vec<ConversationTurn>,
}

#[derive(Debug, Serialize)]
struct Response {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn parse_status(s: &str) -> AgentStatus {
    match s {
        "working" => AgentStatus::Working,
        "done" => AgentStatus::Done,
        "idle" => AgentStatus::Idle,
        "blocked" => AgentStatus::Blocked,
        "unknown" => AgentStatus::Unknown,
        other => AgentStatus::Other(other.to_string()),
    }
}

fn status_str(status: &AgentStatus) -> &str {
    match status {
        AgentStatus::Working => "working",
        AgentStatus::Done => "done",
        AgentStatus::Idle => "idle",
        AgentStatus::Blocked => "blocked",
        AgentStatus::Unknown => "unknown",
        AgentStatus::Other(s) => s.as_str(),
    }
}

fn make_pane(
    pane_id: &str,
    agent: Option<String>,
    status: AgentStatus,
    session: Option<AgentSessionInfo>,
) -> HerdrPane {
    HerdrPane {
        pane_id: pane_id.to_string(),
        workspace_id: "w1".to_string(),
        tab_id: "t1".to_string(),
        focused: false,
        cwd: None,
        foreground_cwd: None,
        agent,
        agent_status: status,
        agent_session: session,
        agent_kind: None,
        agent_message: None,
    }
}

fn route_to_json(route: Option<CommandDataRoute>) -> Value {
    match route {
        None => Value::Null,
        Some(CommandDataRoute::CodexPlan) => json!({ "agent": "codex", "kind": "plan" }),
        Some(CommandDataRoute::OpenCodeCompact) => {
            json!({ "agent": "opencode", "kind": "compact" })
        }
        Some(CommandDataRoute::OpenCodeCommand { name, text }) => {
            json!({ "agent": "opencode", "kind": "command", "name": name, "text": text })
        }
    }
}

fn finishes_snapshot_json(
    finishes: &mut Finishes,
    tracker: &CompletionTracker,
    pane_specs: &[HerdrPane],
) -> Value {
    let session = SessionSnapshot {
        panes: pane_specs.to_vec(),
        ..SessionSnapshot::default()
    };
    let snap = finishes.snapshot(&session, tracker);
    let panes: Vec<Value> = snap
        .panes
        .into_iter()
        .map(|p| {
            json!({
                "paneId": p.pane.pane_id,
                "finishId": p.finish_id,
            })
        })
        .collect();
    json!({
        "epoch": snap.finish_epoch,
        "panes": panes,
    })
}

fn handle(
    req: Request,
    tracker: &mut CompletionTracker,
    finishes: &mut Finishes,
    tickets: &mut HashMap<u64, SnapshotReadTicket>,
    next_ticket_key: &mut u64,
    last_panes: &mut Vec<HerdrPane>,
) -> Response {
    match req {
        Request::Reset {
            herdr_id,
            reported_only,
        } => {
            let id_for_tracker = herdr_id.clone();
            *tracker = CompletionTracker::with_options(
                None,
                Box::new(move || Some(id_for_tracker.clone())),
                Box::new(move || reported_only),
            );
            *finishes = Finishes::new(Box::new(move || Some(herdr_id.clone())));
            tickets.clear();
            *next_ticket_key = 1;
            last_panes.clear();
            Response {
                ok: true,
                result: Some(finishes_snapshot_json(finishes, tracker, last_panes)),
                error: None,
            }
        }
        Request::Observe {
            pane_id,
            status,
            agent,
        } => {
            let displayed =
                tracker.observe(&pane_id, parse_status(&status), agent.as_deref(), None);
            let finish_status = finishes.status(&pane_id, displayed.clone());
            if let Some(existing) = last_panes.iter_mut().find(|p| p.pane_id == pane_id) {
                existing.agent = agent;
                existing.agent_status = displayed.clone();
            } else {
                last_panes.push(make_pane(&pane_id, agent, displayed.clone(), None));
            }
            Response {
                ok: true,
                result: Some(json!({
                    "displayed": status_str(&displayed),
                    "finishId": finish_status.finish_id,
                    "epoch": finish_status.finish_epoch,
                })),
                error: None,
            }
        }
        Request::Forget { pane_id } => {
            tracker.forget(&pane_id);
            finishes.ended(&pane_id);
            last_panes.retain(|p| p.pane_id != pane_id);
            Response {
                ok: true,
                result: Some(finishes_snapshot_json(finishes, tracker, last_panes)),
                error: None,
            }
        }
        Request::MovePane { from, to } => {
            let renumber = finishes.moved(&from, &to);
            if let Some(p) = last_panes.iter_mut().find(|p| p.pane_id == from) {
                p.pane_id = to.clone();
            }
            Response {
                ok: true,
                result: Some(json!({
                    "renumber0": renumber.apply(0),
                    "renumber1": renumber.apply(1),
                    "renumber2": renumber.apply(2),
                    "snapshot": finishes_snapshot_json(finishes, tracker, last_panes),
                })),
                error: None,
            }
        }
        Request::BeginSnapshot => {
            let raw = tracker.begin_snapshot_read();
            let key = *next_ticket_key;
            *next_ticket_key = next_ticket_key.saturating_add(1);
            tickets.insert(key, raw);
            Response {
                ok: true,
                result: Some(json!({ "ticket": key })),
                error: None,
            }
        }
        Request::Reconcile { ticket, panes } => {
            let herdr_panes: Vec<HerdrPane> = panes
                .iter()
                .map(|s| make_pane(&s.pane_id, s.agent.clone(), parse_status(&s.status), None))
                .collect();
            let snapshot = SessionSnapshot {
                panes: herdr_panes,
                ..SessionSnapshot::default()
            };
            let synced_snap = if let Some(raw_ticket) = ticket.and_then(|k| tickets.remove(&k)) {
                tracker.finish_snapshot_read(raw_ticket, &snapshot, None)
            } else {
                tracker.present(&snapshot)
            };
            *last_panes = synced_snap.panes.clone();
            let finished = finishes.snapshot(&synced_snap, tracker);
            let statuses: Vec<Value> = finished
                .panes
                .iter()
                .map(|p| {
                    json!({
                        "paneId": p.pane.pane_id,
                        "status": status_str(&p.pane.agent_status),
                        "finishId": p.finish_id,
                    })
                })
                .collect();
            Response {
                ok: true,
                result: Some(json!({
                    "epoch": finished.finish_epoch,
                    "statuses": statuses,
                })),
                error: None,
            }
        }
        Request::HerdrIdentity { path, platform } => {
            let plat = match platform.as_str() {
                "win32" => Platform::Win32,
                "darwin" => Platform::Darwin,
                _ => Platform::Linux,
            };
            let identity = finish_herdr_identity(path.as_deref(), plat, None);
            let lifetime = identity.as_deref().map(herdr_lifetime);
            Response {
                ok: true,
                result: Some(json!({
                    "identity": identity,
                    "lifetime": lifetime,
                })),
                error: None,
            }
        }
        Request::ParseMetadata {
            text,
            source,
            before,
            pi_provider,
        } => {
            let mut fold = MetadataFold { pi_provider };
            let meta = parse_conversation_metadata(
                &text,
                &source,
                before.as_ref(),
                PiAgentDir::Disabled,
                Some(&mut fold),
            );
            let val = serde_json::to_value(&meta).unwrap_or(Value::Null);
            Response {
                ok: true,
                result: Some(json!({
                    "metadata": val,
                    "piProvider": fold.pi_provider,
                })),
                error: None,
            }
        }
        Request::ClaudeSetting { value } => {
            let setting = claude_setting(&value);
            Response {
                ok: true,
                result: Some(json!({
                    "model": setting.model,
                    "effort": setting.effort,
                })),
                error: None,
            }
        }
        Request::SearchPages {
            query,
            pages,
            before,
            history_id,
        } => {
            let Some(pattern) = search_pattern(&query) else {
                return Response {
                    ok: true,
                    result: Some(json!({ "invalidQuery": true })),
                    error: None,
                };
            };
            let mut idx: usize = 0;
            let opts = SearchConversationOptions { before, history_id };
            let mut now_ms: u64 = 1000;
            let res = search_conversation_pages(
                |_page: ConversationPage| {
                    if idx < pages.len() {
                        let p = &pages[idx];
                        idx += 1;
                        Ok(RecognizedConversation {
                            source: "codex-transcript".to_string(),
                            history_id: p.history_id.clone(),
                            turns: p.turns.clone(),
                            activity: None,
                            screen: None,
                            cursor: p.cursor.clone(),
                            abandoned: None,
                            transcript_bytes: None,
                            version: String::new(),
                            metadata: ConversationMetadata::default(),
                        })
                    } else {
                        Ok(RecognizedConversation {
                            source: "codex-transcript".to_string(),
                            history_id: pages
                                .last()
                                .map(|p| p.history_id.clone())
                                .unwrap_or_default(),
                            turns: Vec::new(),
                            activity: None,
                            screen: None,
                            cursor: None,
                            abandoned: None,
                            transcript_bytes: None,
                            version: String::new(),
                            metadata: ConversationMetadata::default(),
                        })
                    }
                },
                &pattern,
                &opts,
                || {
                    now_ms += 1;
                    now_ms
                },
            );
            match res {
                Ok(out) => Response {
                    ok: true,
                    result: Some(serde_json::to_value(&out).unwrap_or(Value::Null)),
                    error: None,
                },
                Err(err) => Response {
                    ok: true,
                    result: Some(json!({ "error": err.to_string() })),
                    error: None,
                },
            }
        }
        Request::CommandRoute {
            agent,
            command_name,
            text,
        } => {
            let cmd = CommandSend {
                id: "cmd-1".to_string(),
                text: text.clone(),
                at: 100,
                agent,
                identity: "id-1".to_string(),
                screen: String::new(),
                top: None,
                form: None,
                invocations: vec![CommandInvocation {
                    name: command_name,
                    argument: String::new(),
                    form: None,
                }],
                result_echoes: None,
                result_echo_limit: None,
                outcome: None,
                note: None,
                unattached: None,
                counted_cut: None,
                dialog_id: None,
                dialog_observed: None,
                closed_at: None,
                transcript_closed_at: None,
                transcript_store: None,
                transcript_echo: None,
                transcript_evidence: None,
                transcript_ambiguous: None,
                waiting_since: None,
                settled: None,
            };
            let route = command_data_route(&cmd, &text);
            Response {
                ok: true,
                result: Some(route_to_json(route)),
                error: None,
            }
        }
        Request::CodexDisagrees {
            session_agent,
            session_kind,
            session_value,
            thread_id,
        } => {
            let agent_session = match (session_agent, session_kind, session_value) {
                (Some(agent), Some(kind), Some(value)) => Some(AgentSessionInfo {
                    agent,
                    kind,
                    source: "herdr".to_string(),
                    value,
                }),
                _ => None,
            };
            let pane = make_pane(
                "p1",
                Some("codex".to_string()),
                AgentStatus::Idle,
                agent_session,
            );
            Response {
                ok: true,
                result: Some(json!({ "disagrees": codex_disagrees(&pane, &thread_id) })),
                error: None,
            }
        }
        Request::SkillClaude { text } => {
            let out = claude_command_echo(&text).map(|echo| {
                json!({
                    "text": echo.text,
                    "skill": echo.skill,
                })
            });
            Response {
                ok: true,
                result: Some(out.unwrap_or(Value::Null)),
                error: None,
            }
        }
        Request::SkillGrok { content } => {
            let out = grok_prompt_skill(&content);
            Response {
                ok: true,
                result: Some(serde_json::to_value(&out).unwrap_or(Value::Null)),
                error: None,
            }
        }
        Request::SkillAgy { request, metadata } => {
            let out = agy_invoked_skills(&request, &metadata);
            Response {
                ok: true,
                result: Some(serde_json::to_value(&out).unwrap_or(Value::Null)),
                error: None,
            }
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    let mut tracker = CompletionTracker::new();
    let mut finishes = Finishes::new(Box::new(|| Some("daemon-0".to_string())));
    let mut tickets: HashMap<u64, SnapshotReadTicket> = HashMap::new();
    let mut next_ticket_key: u64 = 1;
    let mut last_panes: Vec<HerdrPane> = Vec::new();

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(
                req,
                &mut tracker,
                &mut finishes,
                &mut tickets,
                &mut next_ticket_key,
                &mut last_panes,
            ),
            Err(err) => Response {
                ok: false,
                result: None,
                error: Some(err.to_string()),
            },
        };
        if let Ok(serialized) = serde_json::to_string(&resp) {
            let _ = writeln!(out, "{serialized}");
            let _ = out.flush();
        }
    }
}
