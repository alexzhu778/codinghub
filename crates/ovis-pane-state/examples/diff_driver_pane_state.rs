use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::rc::Rc;

use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use ovis_pane_state::background_wait::BackgroundWait;
use ovis_pane_state::card_waits::{
    changed_hands, CardRead, CardWaits, FoundCard, Roster, WaitingKind,
};
use ovis_pane_state::input_guard::{
    is_mouse_report, is_terminal_reply, same_origin, sighting_facts, typing_guards, AttachmentKind,
    CurrentSighting, SeenAttachment, SeenSighting,
};
use ovis_pane_state::mirror_input::{mirror_input, needs_mirror_paste};
use ovis_pane_state::own_status::{own_statuses, OwnStatus, OwnStatusKind, OwnStatuses};
use ovis_pane_state::start_screen::{
    agy_start_screen_unused, codex_start_screen_unused, opencode_start_screen_unused,
    reads_start_screen, start_screen_metadata,
};
use ovis_pane_state::{AgentInfo, AgentStatus, HerdrPane, SessionSnapshot};

#[derive(Deserialize)]
struct CardReadInput {
    kind: String, // "found" | "none" | "unknown"
    #[serde(default)]
    card_kind: Option<WaitingKind>,
    #[serde(default)]
    id: String,
    #[serde(default)]
    asking: Option<String>,
}

impl CardReadInput {
    fn to_card_read(&self) -> CardRead {
        match self.kind.as_str() {
            "found" => CardRead::Found(FoundCard {
                kind: self.card_kind,
                id: self.id.clone(),
                asking: self.asking.clone(),
            }),
            "none" => CardRead::None,
            _ => CardRead::Unknown,
        }
    }
}

#[derive(Deserialize)]
struct AttachmentInput {
    id: u64,
    clients: Vec<String>,
    ready: bool,
    held: bool,
    process: u64,
    kind: AttachmentKind,
    cols: u32,
}

impl AttachmentInput {
    fn to_seen(&self) -> SeenAttachment<String> {
        SeenAttachment {
            id: self.id,
            clients: self.clients.iter().cloned().collect::<HashSet<_>>(),
            ready: self.ready,
            held: self.held,
            process: self.process,
            kind: self.kind,
            cols: self.cols,
        }
    }
}

#[derive(Deserialize)]
struct OwnReaderSpec {
    agent: String,
    wraps: bool,
    found: Vec<String>,
    read: Vec<String>,
}

struct MockOwnReader {
    agent: String,
    found: Vec<String>,
    read: Vec<String>,
    log: Rc<RefCell<Vec<String>>>,
}

impl OwnStatus for MockOwnReader {
    fn runs(&self, pane_id: &str) -> bool {
        self.found.iter().any(|id| id == pane_id)
    }

    fn tracks(&self, pane_id: &str) -> bool {
        self.read.iter().any(|id| id == pane_id)
    }

    fn apply(&self, mut snapshot: SessionSnapshot) -> SessionSnapshot {
        for entry in &mut snapshot.panes {
            if self.found.iter().any(|id| id == &entry.pane_id) {
                entry.agent = Some(self.agent.clone());
                if self.read.iter().any(|id| id == &entry.pane_id) {
                    entry.agent_status = AgentStatus::Idle;
                }
            }
        }
        snapshot
    }

    fn ended(&mut self, pane_id: &str) {
        self.log
            .borrow_mut()
            .push(format!("{} ended {pane_id}", self.agent));
    }

    fn start(&mut self) {
        self.log.borrow_mut().push(format!("{} start", self.agent));
    }

    fn background_of(&self, pane_id: &str) -> usize {
        if self.found.iter().any(|id| id == pane_id) {
            self.agent.len()
        } else {
            0
        }
    }
}

struct MapRoster {
    panes: Vec<HerdrPane>,
    lifetimes: HashMap<String, u64>,
}

impl Roster for MapRoster {
    fn all(&self) -> Vec<HerdrPane> {
        self.panes.clone()
    }

    fn pane(&self, pane_id: &str) -> Option<HerdrPane> {
        self.panes.iter().find(|p| p.pane_id == pane_id).cloned()
    }

    fn lifetime(&self, pane_id: &str) -> u64 {
        self.lifetimes.get(pane_id).copied().unwrap_or(0)
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Command {
    Reset,
    CwTick {
        panes: Vec<HerdrPane>,
        lifetimes: HashMap<String, u64>,
        reads_ids: Vec<String>,
        owned_ids: Vec<String>,
        only: Option<Vec<String>>,
        card_reads: HashMap<String, CardReadInput>,
        probe_panes: Vec<String>,
    },
    CwAnswer {
        pane_id: String,
        generation: Option<u64>,
        asking: Option<String>,
        lifetime: Option<u64>,
        began_asking: Option<String>,
        probe_panes: Vec<String>,
    },
    CwForget {
        pane_id: String,
        probe_panes: Vec<String>,
    },
    CwChangedHands {
        before: Box<HerdrPane>,
        now: Box<HerdrPane>,
    },
    BwStatus {
        pane_id: String,
        status: AgentStatus,
        now: i64,
    },
    BwSeed {
        pane_id: String,
        status: AgentStatus,
        now: i64,
    },
    BwRunning {
        pane_id: String,
        turn_running: usize,
        prompt_at: Option<i64>,
        capped: bool,
        settled: bool,
        now: i64,
    },
    BwRestedUnseen {
        pane_id: String,
        turn_running: usize,
        prompt_at: Option<i64>,
        now: i64,
    },
    BwTick {
        now: i64,
        probe_panes: Vec<String>,
    },
    BwReset {
        pane_id: String,
    },
    BwResetBefore {
        pane_id: String,
        since: i64,
    },
    BwForget {
        pane_id: String,
    },
    SsMetadata {
        source: String,
        screen: String,
    },
    SsUnused {
        kind: String,
        screen: String,
    },
    IgSighting {
        seen_attachment: Option<AttachmentInput>,
        seen_process: Option<u64>,
        seen_claim: Option<u64>,
        seen_member: bool,
        now_attachment: Option<AttachmentInput>,
        now_claim: Option<u64>,
        client: String,
    },
    IgClassify {
        text: String,
    },
    MiTransform {
        text: String,
        agent_result: String, // "some" | "none" | "empty" | "err"
        agent_name: Option<String>,
    },
    OsInit {
        readers: Vec<OwnReaderSpec>,
    },
    OsQuery {
        pane_id: String,
    },
    OsApply {
        snapshot: SessionSnapshot,
    },
    OsLifecycle {
        action: String,
        pane_id: Option<String>,
    },
}

#[derive(Serialize)]
struct CwProbeState {
    waiting: bool,
    kind: Value,
    generation: Option<u64>,
    asking: Option<String>,
    status_working: AgentStatus,
    status_blocked: AgentStatus,
}

fn cw_state(cw: &CardWaits, probe_panes: &[String]) -> HashMap<String, CwProbeState> {
    let mut map = HashMap::new();
    for id in probe_panes {
        let kind = match cw.kind_of(id) {
            None => Value::String("undefined".to_string()),
            Some(None) => Value::Null,
            Some(Some(k)) => Value::String(k.as_str().to_string()),
        };
        map.insert(
            id.clone(),
            CwProbeState {
                waiting: cw.waiting(id),
                kind,
                generation: cw.generation(id),
                asking: cw.asking_of(id).map(str::to_string),
                status_working: cw.status(id, &AgentStatus::Working),
                status_blocked: cw.status(id, &AgentStatus::Blocked),
            },
        );
    }
    map
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    let mut cw = CardWaits::new();
    let mut bw = BackgroundWait::new();
    let mut os_log = Rc::new(RefCell::new(Vec::<String>::new()));
    let mut os: OwnStatuses<MockOwnReader> = own_statuses(Vec::new());

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cmd: Command = match serde_json::from_str(trimmed) {
            Ok(c) => c,
            Err(err) => {
                let _ = writeln!(out, "{}", json!({ "error": format!("parse error: {err}") }));
                let _ = out.flush();
                continue;
            }
        };

        let response: Value = match cmd {
            Command::Reset => {
                cw = CardWaits::new();
                bw = BackgroundWait::new();
                os_log = Rc::new(RefCell::new(Vec::new()));
                os = own_statuses(Vec::new());
                json!({ "ok": true })
            }
            Command::CwTick {
                panes,
                lifetimes,
                reads_ids,
                owned_ids,
                only,
                card_reads,
                probe_panes,
            } => {
                let reads_set: HashSet<String> = reads_ids.into_iter().collect();
                let owned_set: HashSet<String> = owned_ids.into_iter().collect();
                let only_set: Option<IndexSet<String>> = only.map(|v| v.into_iter().collect());
                let roster = MapRoster {
                    panes: panes.clone(),
                    lifetimes,
                };
                let mut changed: Vec<(String, bool)> = Vec::new();
                let mut read_order: Vec<String> = Vec::new();
                cw.tick(
                    &roster,
                    |p| reads_set.contains(&p.pane_id),
                    |id| owned_set.contains(id),
                    only_set.as_ref(),
                    |seen, _| {
                        read_order.push(seen.pane_id.clone());
                        card_reads
                            .get(&seen.pane_id)
                            .map_or(CardRead::Unknown, CardReadInput::to_card_read)
                    },
                    |id, w| changed.push((id.to_string(), w)),
                );
                let snap = SessionSnapshot {
                    agents: panes
                        .iter()
                        .map(|p| AgentInfo {
                            pane_id: p.pane_id.clone(),
                            agent: p.agent.clone(),
                            agent_status: p.agent_status.clone(),
                        })
                        .collect(),
                    panes,
                };
                let applied = cw.apply(&snap);
                json!({
                    "changed": changed,
                    "read_order": read_order,
                    "state": cw_state(&cw, &probe_panes),
                    "applied_panes": applied.panes.iter().map(|p| json!({
                        "pane_id": p.pane_id,
                        "agent_status": p.agent_status,
                        "agent_kind": p.agent_kind,
                    })).collect::<Vec<_>>(),
                    "applied_agents": applied.agents.iter().map(|a| json!({
                        "pane_id": a.pane_id,
                        "agent_status": a.agent_status,
                    })).collect::<Vec<_>>(),
                })
            }
            Command::CwAnswer {
                pane_id,
                generation,
                asking,
                lifetime,
                began_asking,
                probe_panes,
            } => {
                cw.answer(
                    &pane_id,
                    generation,
                    asking.as_deref(),
                    lifetime,
                    began_asking.as_deref(),
                );
                json!({ "state": cw_state(&cw, &probe_panes) })
            }
            Command::CwForget {
                pane_id,
                probe_panes,
            } => {
                cw.forget(&pane_id);
                json!({ "state": cw_state(&cw, &probe_panes) })
            }
            Command::CwChangedHands { before, now } => {
                json!({ "result": changed_hands(&before, &now) })
            }
            Command::BwStatus {
                pane_id,
                status,
                now,
            } => {
                let changed = bw.status(&pane_id, &status, now);
                json!({
                    "changed": changed,
                    "waiting": bw.waiting(&pane_id),
                    "prompt_at": bw.prompt_at(&pane_id),
                })
            }
            Command::BwSeed {
                pane_id,
                status,
                now,
            } => {
                bw.seed(&pane_id, &status, now);
                json!({
                    "waiting": bw.waiting(&pane_id),
                    "prompt_at": bw.prompt_at(&pane_id),
                })
            }
            Command::BwRunning {
                pane_id,
                turn_running,
                prompt_at,
                capped,
                settled,
                now,
            } => {
                let changed = bw.running(&pane_id, turn_running, prompt_at, capped, settled, now);
                json!({
                    "changed": changed,
                    "waiting": bw.waiting(&pane_id),
                    "prompt_at": bw.prompt_at(&pane_id),
                })
            }
            Command::BwRestedUnseen {
                pane_id,
                turn_running,
                prompt_at,
                now,
            } => {
                bw.rested_unseen(&pane_id, turn_running, prompt_at, now);
                json!({
                    "waiting": bw.waiting(&pane_id),
                    "prompt_at": bw.prompt_at(&pane_id),
                })
            }
            Command::BwTick { now, probe_panes } => {
                let changed = bw.tick(now);
                let mut waiting_map = HashMap::new();
                for id in probe_panes {
                    waiting_map.insert(id.clone(), bw.waiting(&id));
                }
                json!({
                    "changed": changed,
                    "waiting_map": waiting_map,
                })
            }
            Command::BwReset { pane_id } => {
                bw.reset(&pane_id);
                json!({
                    "waiting": bw.waiting(&pane_id),
                    "prompt_at": bw.prompt_at(&pane_id),
                })
            }
            Command::BwResetBefore { pane_id, since } => {
                bw.reset_before(&pane_id, since);
                json!({
                    "waiting": bw.waiting(&pane_id),
                    "prompt_at": bw.prompt_at(&pane_id),
                })
            }
            Command::BwForget { pane_id } => {
                bw.forget(&pane_id);
                json!({
                    "waiting": bw.waiting(&pane_id),
                    "prompt_at": bw.prompt_at(&pane_id),
                })
            }
            Command::SsMetadata { source, screen } => {
                json!({
                    "reads": reads_start_screen(&source),
                    "metadata": start_screen_metadata(&source, &screen),
                })
            }
            Command::SsUnused { kind, screen } => {
                let unused = match kind.as_str() {
                    "codex" => codex_start_screen_unused(&screen),
                    "agy" => agy_start_screen_unused(&screen),
                    "opencode" => opencode_start_screen_unused(&screen),
                    _ => false,
                };
                json!({ "unused": unused })
            }
            Command::IgSighting {
                seen_attachment,
                seen_process,
                seen_claim,
                seen_member,
                now_attachment,
                now_claim,
                client,
            } => {
                let seen_att = seen_attachment.as_ref().map(AttachmentInput::to_seen);
                let now_att = now_attachment.as_ref().map(AttachmentInput::to_seen);
                let facts = sighting_facts(
                    &SeenSighting {
                        attachment: seen_att.as_ref(),
                        process: seen_process,
                        claim: seen_claim,
                        member: seen_member,
                    },
                    &CurrentSighting {
                        attachment: now_att.as_ref(),
                        claim: now_claim,
                    },
                    &client,
                );
                json!({
                    "facts": facts,
                    "same_origin": same_origin(&facts),
                    "herdr_typing": typing_guards::herdr_typing(&facts),
                    "queued_typing": typing_guards::queued_typing(&facts),
                    "keys": typing_guards::keys(&facts),
                    "mirror_secret": typing_guards::mirror_secret(&facts),
                    "pending_lease": typing_guards::pending_lease(&facts),
                })
            }
            Command::IgClassify { text } => {
                json!({
                    "is_mouse_report": is_mouse_report(&text),
                    "is_terminal_reply": is_terminal_reply(&text),
                })
            }
            Command::MiTransform {
                text,
                agent_result,
                agent_name,
            } => {
                let needs = needs_mirror_paste(&text);
                let mut asked = false;
                let output = mirror_input(&text, || -> Result<Option<String>, &'static str> {
                    asked = true;
                    match agent_result.as_str() {
                        "some" => Ok(Some(
                            agent_name.clone().unwrap_or_else(|| "gjc".to_string()),
                        )),
                        "empty" => Ok(Some(String::new())),
                        "none" => Ok(None),
                        _ => Err("herdr error"),
                    }
                });
                json!({
                    "needs_mirror_paste": needs,
                    "output": output,
                    "asked": asked,
                })
            }
            Command::OsInit { readers } => {
                os_log = Rc::new(RefCell::new(Vec::new()));
                let kinds = readers
                    .into_iter()
                    .map(|r| OwnStatusKind {
                        agent: r.agent.clone(),
                        status: MockOwnReader {
                            agent: r.agent,
                            found: r.found,
                            read: r.read,
                            log: Rc::clone(&os_log),
                        },
                        wraps: r.wraps,
                    })
                    .collect();
                os = own_statuses(kinds);
                json!({ "ok": true })
            }
            Command::OsQuery { pane_id } => {
                let wrapper = os.wrapper(&pane_id);
                json!({
                    "wrapper_agent": wrapper.map(|w| w.agent.clone()),
                    "wraps": os.wraps(&pane_id),
                    "tracks": os.tracks(&pane_id),
                    "wrapper_bg": wrapper.map(|w| w.status.background_of(&pane_id)),
                })
            }
            Command::OsApply { snapshot } => {
                let applied = os.apply(snapshot);
                json!({
                    "panes": applied.panes.iter().map(|p| json!({
                        "pane_id": p.pane_id,
                        "agent": p.agent,
                        "agent_status": p.agent_status,
                    })).collect::<Vec<_>>(),
                })
            }
            Command::OsLifecycle { action, pane_id } => {
                if action == "start" {
                    os.start();
                } else if let Some(id) = pane_id {
                    os.ended(&id);
                }
                json!({ "log": *os_log.borrow() })
            }
        };

        let _ = writeln!(out, "{response}");
        let _ = out.flush();
    }
}
