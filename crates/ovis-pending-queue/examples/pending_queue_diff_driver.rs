use std::cell::Cell;
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::rc::Rc;

use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_pending_queue::{
    AgentStatus, Fault, HerdrBlockState, PendingIdentity, PendingInputs, PendingOwner, PiSession,
    TurnWait, UncertainMode, agent_runs, codex_screen_refusal, launch_gone, learn_identity,
    process_name, runs_agent_program, runs_other_program, same_pending_identity, target_changed,
    without_escapes,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    Reset {
        now: i64,
    },
    Tick {
        now: i64,
    },
    AgentProgram {
        pid: u64,
        name: String,
        argv: Option<Vec<String>>,
        agent: Option<String>,
        recognized: bool,
    },
    WithoutEscapes {
        text: String,
    },
    CodexScreenRefusal {
        screen: String,
        card_title: Option<String>,
        waits: bool,
        herdr_state: String,
    },
    IdentityCheck {
        a: WireIdentity,
        b: WireIdentity,
        shell_pid: Option<i64>,
        procs: Vec<WireProc>,
        launched_name: Option<String>,
        platform: String,
    },
    QueueStatus {
        pane_id: String,
        status: String,
    },
    QueueEnqueue {
        owner: u64,
        pane_id: String,
        request_id: i64,
        text: String,
        identity: WireIdentity,
        held: bool,
        agent_only: bool,
    },
    QueueNext {
        pane_id: String,
    },
    QueueClaimCommitSettle {
        pane_id: String,
        automatic: bool,
        working: bool,
        restarting: bool,
        fault_code: Option<String>,
        uncertain: bool,
    },
    QueueAwaitTurn {
        pane_id: String,
        token_key: String,
    },
    QueueTurnOver {
        pane_id: String,
        token_key: String,
        told: bool,
    },
    QueueConfirmRecorded {
        pane_id: String,
        item_id: String,
    },
    QueueInspect {
        owner: u64,
        pane_id: String,
    },
}

#[derive(Deserialize, Serialize, Clone)]
struct WireProc {
    pid: u64,
    name: String,
    argv: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize, Clone)]
struct WireIdentity {
    agent: Option<String>,
    terminal_id: String,
    session: Option<String>,
    process_pid: Option<i64>,
    process_birth: Option<i64>,
    claude_session: Option<String>,
    pi_path: Option<String>,
    pi_file: Option<String>,
}

impl WireIdentity {
    fn into_pending(self) -> PendingIdentity {
        let mut id = PendingIdentity::new(self.agent, self.terminal_id, self.session);
        id.process_pid = self.process_pid;
        id.process_birth = self.process_birth;
        id.claude_session = self.claude_session;
        id.pi_session = self.pi_path.map(|path| PiSession {
            path,
            file_identity: self.pi_file,
        });
        id
    }

    fn from_pending(id: &PendingIdentity) -> Self {
        Self {
            agent: id.agent.clone(),
            terminal_id: id.terminal_id.clone(),
            session: id.session.clone(),
            process_pid: id.process_pid,
            process_birth: id.process_birth,
            claude_session: id.claude_session.clone(),
            pi_path: id.pi_session.as_ref().map(|p| p.path.clone()),
            pi_file: id.pi_session.as_ref().and_then(|p| p.file_identity.clone()),
        }
    }
}

fn parse_status(s: &str) -> AgentStatus {
    match s {
        "working" => AgentStatus::Working,
        "idle" => AgentStatus::Idle,
        "done" => AgentStatus::Done,
        "blocked" => AgentStatus::Blocked,
        "unknown" => AgentStatus::Unknown,
        other => AgentStatus::Other(other.to_owned()),
    }
}

fn parse_herdr_state(s: &str) -> HerdrBlockState {
    match s {
        "blocked" => HerdrBlockState::Blocked,
        "rest" => HerdrBlockState::Rest,
        _ => HerdrBlockState::Unknown,
    }
}

fn make_proc(p: WireProc) -> PaneProcessInfoProcess {
    let argv0 = p.argv.as_ref().and_then(|v| v.first().cloned());
    PaneProcessInfoProcess {
        pid: p.pid,
        name: p.name,
        argv0,
        argv: p.argv,
        cmdline: None,
        cwd: None,
    }
}

fn make_queue(clock: Rc<Cell<i64>>) -> PendingInputs<PendingOwner, ()> {
    let id_seq = Cell::new(0_u64);
    PendingInputs::new(|_, _, _, _| {}, move || clock.get()).with_new_id(move || {
        let next = id_seq.get() + 1;
        id_seq.set(next);
        format!("m-{next}")
    })
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    let clock = Rc::new(Cell::new(1_000_i64));
    let mut queue = make_queue(Rc::clone(&clock));
    let mut turns: HashMap<String, TurnWait> = HashMap::new();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let cmd: Command = match serde_json::from_str(&line) {
            Ok(c) => c,
            Err(err) => {
                writeln!(out, "{}", json!({ "error": err.to_string() }))?;
                out.flush()?;
                continue;
            }
        };

        let resp: Value = match cmd {
            Command::Reset { now } => {
                clock.set(now);
                queue = make_queue(Rc::clone(&clock));
                turns.clear();
                json!({ "ok": true })
            }
            Command::Tick { now } => {
                clock.set(now);
                json!({ "ok": true })
            }
            Command::AgentProgram {
                pid,
                name,
                argv,
                agent,
                recognized,
            } => {
                let proc_entry = make_proc(WireProc { pid, name, argv });
                let info = PaneProcessInfo {
                    pane_id: "p1".to_owned(),
                    tty: None,
                    shell_pid: Some(1),
                    foreground_process_group_id: Some(pid),
                    foreground_processes: vec![proc_entry.clone()],
                };
                let mut id = PendingIdentity::new(agent.clone(), "t1", None);
                id.process_pid = i64::try_from(pid).ok();
                json!({
                    "runs_agent": runs_agent_program(&proc_entry, agent.as_deref()),
                    "runs_other": runs_other_program(&proc_entry, agent.as_deref()),
                    "agent_runs": agent_runs(&id, recognized),
                    "process_name": process_name(Some(&info), id.process_pid),
                })
            }
            Command::WithoutEscapes { text } => {
                json!({ "text": without_escapes(&text) })
            }
            Command::CodexScreenRefusal {
                screen,
                card_title,
                waits,
                herdr_state,
            } => {
                let res = codex_screen_refusal(
                    &screen,
                    card_title.as_deref(),
                    waits,
                    parse_herdr_state(&herdr_state),
                );
                match res {
                    Some(err) => json!({
                        "blocked": true,
                        "code": err.code(),
                        "unannounced": err.is_unannounced(),
                    }),
                    None => json!({
                        "blocked": false,
                        "code": null,
                        "unannounced": false,
                    }),
                }
            }
            Command::IdentityCheck {
                a,
                b,
                shell_pid,
                procs,
                launched_name,
                platform,
            } => {
                let mut id_a = a.into_pending();
                let id_b = b.into_pending();
                let proc_info = PaneProcessInfo {
                    pane_id: "p1".to_owned(),
                    tty: None,
                    shell_pid: shell_pid.and_then(|v| u64::try_from(v).ok()),
                    foreground_process_group_id: procs.first().map(|p| p.pid),
                    foreground_processes: procs.into_iter().map(make_proc).collect(),
                };
                let same = same_pending_identity(&id_a, &id_b, Some(platform.as_str()));
                let changed = target_changed(&id_a, &id_b, Some(platform.as_str()));
                let gone = launch_gone(
                    &id_a,
                    &id_b,
                    shell_pid,
                    Some(&proc_info),
                    launched_name.as_deref(),
                    Some(platform.as_str()),
                );
                let learned_name = learn_identity(
                    &mut id_a,
                    &id_b,
                    shell_pid,
                    Some(&proc_info),
                    Some(platform.as_str()),
                );
                json!({
                    "same": same,
                    "target_changed": changed,
                    "launch_gone": gone,
                    "learned_name": learned_name,
                    "after_learn": WireIdentity::from_pending(&id_a),
                })
            }
            Command::QueueStatus { pane_id, status } => {
                queue.status(&pane_id, parse_status(&status));
                json!({ "ok": true, "waiting": queue.waiting(&pane_id) })
            }
            Command::QueueEnqueue {
                owner,
                pane_id,
                request_id,
                text,
                identity,
                held,
                agent_only,
            } => match queue.enqueue(
                PendingOwner::Client(owner),
                pane_id,
                request_id,
                text,
                (),
                identity.into_pending(),
                held,
                agent_only,
                None,
            ) {
                Ok(rec) => json!({
                    "ok": true,
                    "id": rec.message.id,
                    "state": format!("{:?}", rec.message.state).to_lowercase(),
                }),
                Err(err) => json!({
                    "ok": false,
                    "code": err.code,
                }),
            },
            Command::QueueNext { pane_id } => {
                let id = queue.next(&pane_id).map(|r| r.message.id.clone());
                json!({ "id": id, "waiting": queue.waiting(&pane_id) })
            }
            Command::QueueClaimCommitSettle {
                pane_id,
                automatic,
                working,
                restarting,
                fault_code,
                uncertain,
            } => {
                let maybe_item = queue.next(&pane_id).cloned();
                if let Some(item) = maybe_item {
                    let claimed = queue.claim(&item, automatic);
                    if claimed {
                        let mark = queue.mark(&pane_id);
                        queue.committing(&item, working, restarting, Some(mark));
                        let fault = fault_code.map(|c| Fault::new(c, "fault"));
                        let mode = if uncertain {
                            UncertainMode::Uncertain
                        } else {
                            UncertainMode::None
                        };
                        queue.settle(&item, fault, mode, false, None);
                    }
                    json!({
                        "claimed": claimed,
                        "id": item.message.id,
                        "waiting": queue.waiting(&pane_id),
                    })
                } else {
                    json!({
                        "claimed": false,
                        "id": null,
                        "waiting": queue.waiting(&pane_id),
                    })
                }
            }
            Command::QueueAwaitTurn { pane_id, token_key } => {
                let w = queue.await_turn(&pane_id);
                turns.insert(token_key, w);
                json!({ "ok": true, "waiting": queue.waiting(&pane_id) })
            }
            Command::QueueTurnOver {
                pane_id,
                token_key,
                told,
            } => {
                if let Some(w) = turns.remove(&token_key) {
                    queue.turn_over(&pane_id, w, told);
                }
                json!({ "ok": true, "waiting": queue.waiting(&pane_id) })
            }
            Command::QueueConfirmRecorded { pane_id, item_id } => {
                let rec = queue.record(&item_id).cloned();
                let confirmed = rec
                    .as_ref()
                    .is_some_and(|item| queue.confirm_recorded(item, || true));
                json!({
                    "confirmed": confirmed,
                    "waiting": queue.waiting(&pane_id),
                })
            }
            Command::QueueInspect { owner, pane_id } => {
                let items: Vec<Value> = queue
                    .list(&PendingOwner::Client(owner), &pane_id)
                    .into_iter()
                    .map(|m| {
                        json!({
                            "id": m.id,
                            "state": format!("{:?}", m.state).to_lowercase(),
                        })
                    })
                    .collect();
                json!({
                    "items": items,
                    "waiting": queue.waiting(&pane_id),
                    "next": queue.next(&pane_id).map(|r| r.message.id.clone()),
                })
            }
        };

        writeln!(out, "{resp}")?;
        out.flush()?;
    }

    Ok(())
}
