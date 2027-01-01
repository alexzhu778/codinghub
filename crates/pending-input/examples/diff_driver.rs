//! Differential test driver for `pending-input`.
//! Reads NDJSON seed batches from stdin, executes every operation against `PendingInputs`,
//! and writes per-step `{ ret, notifications, state }` NDJSON lines to stdout.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{self, BufRead, BufWriter, Write};
use std::rc::Rc;

use pending_input::{
    same_pending_identity, same_process_birth, submit_not_typed, AgentStatus, Fault, HeldCopyReply,
    PendingIdentity, PendingInputs, PendingMessage, PendingRecord, PendingWaiting, Removed,
    ResendHandle, ResendStart, TurnReceipt, TurnWait, UncertainMode,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Debug, Deserialize)]
struct SeedBatch {
    owners: Vec<String>,
    panes: Vec<String>,
    start_timeout_ms: i64,
    ops: Vec<Op>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    AdvanceTime {
        delta_now: i64,
        delta_elapsed: i64,
    },
    Enqueue {
        owner: String,
        pane: String,
        request_id: i64,
        text: String,
        held: bool,
        agent_only: bool,
        fault: Option<Fault>,
    },
    Claim {
        rec_idx: usize,
        automatic: bool,
    },
    Committing {
        rec_idx: usize,
        steering: bool,
        restarting: bool,
        read_mark: Option<u64>,
    },
    TypedAtOnce {
        pane: String,
        steering: bool,
    },
    AwaitTurn {
        pane: String,
    },
    TurnOver {
        pane: String,
        wait_idx: usize,
        told: bool,
    },
    Settle {
        rec_idx: usize,
        fault: Option<Fault>,
        uncertain: String,
        retry_when_ready: bool,
        with_turn: bool,
    },
    ConfirmRecorded {
        rec_idx: usize,
        remember: bool,
    },
    Discard {
        rec_idx: usize,
        withdrawal_only: bool,
    },
    Status {
        pane: String,
        status: String,
    },
    Baseline {
        pane: String,
        status: String,
        asked_at: i64,
    },
    Observe {
        pane: String,
        status: String,
        mark: u64,
    },
    Forget {
        pane: String,
    },
    Hold {
        owner: String,
        pane: Option<String>,
        fault: Option<Fault>,
    },
    HoldItem {
        rec_idx: usize,
        fault: Fault,
    },
    Rehold {
        rec_idx: usize,
        fault: Fault,
    },
    HoldPane {
        pane: String,
        fault: Fault,
    },
    HoldQueued {
        pane: String,
        fault: Fault,
    },
    WaitingFor {
        pane: String,
        waiting: Option<PendingWaiting>,
    },
    SendingWaitsFor {
        rec_idx: usize,
        waiting: Option<PendingWaiting>,
    },
    MovePane {
        from: String,
        to: String,
        fault: Fault,
    },
    Close {
        owner: String,
    },
    Expire,
    BeginResend {
        pane: String,
        id: String,
        fingerprint: String,
        generation: u64,
    },
    CompleteResend {
        handle_idx: usize,
        reply: HeldCopyReply,
    },
    FailResend {
        handle_idx: usize,
    },
    ResendReply {
        handle_idx: usize,
    },
    GetRecord {
        owner: String,
        pane: String,
        id: String,
    },
    CheckIdentity {
        before: Box<PendingIdentity>,
        after: Box<PendingIdentity>,
        platform: String,
    },
    CheckBirth {
        before: i64,
        after: i64,
        platform: String,
    },
    CheckSubmitNotTyped {
        code: String,
    },
}

#[derive(Debug, Clone, Serialize)]
struct Notification {
    owner: String,
    pane: String,
    messages: Vec<PendingMessage>,
    removed: Option<Vec<Removed>>,
}

#[derive(Debug, Serialize)]
struct StepOutput {
    ret: Value,
    notifications: Vec<Notification>,
    state: Value,
}

fn capture_state(
    queue: &PendingInputs<String, String>,
    owners: &[String],
    panes: &[String],
    known_ids: &[String],
) -> Value {
    let mut lists = Map::new();
    for owner in owners {
        let mut by_pane = Map::new();
        for pane in panes {
            let v = serde_json::to_value(queue.list(owner, pane)).unwrap_or(Value::Null);
            by_pane.insert(pane.clone(), v);
        }
        lists.insert(owner.clone(), Value::Object(by_pane));
    }

    let mut pane_state = Map::new();
    for pane in panes {
        let next_id = queue.next(pane).map(|r| r.message.id.clone());
        let cur = queue.current(pane).map(|s| s.as_str().to_owned());
        pane_state.insert(
            pane.clone(),
            json!({
                "next": next_id,
                "waiting": queue.waiting(pane),
                "holds": queue.holds(pane),
                "current": cur,
                "mark": queue.mark(pane),
            }),
        );
    }

    let mut id_state = Map::new();
    for id in known_ids {
        let mut outcomes = Map::new();
        let mut retains = Map::new();
        for owner in owners {
            retains.insert(owner.clone(), Value::Bool(queue.retains(owner, id)));
            let mut o_by_pane = Map::new();
            for pane in panes {
                let ov = queue
                    .outcome(owner, pane, id)
                    .and_then(|o| serde_json::to_value(o).ok())
                    .unwrap_or(Value::Null);
                o_by_pane.insert(pane.clone(), ov);
            }
            outcomes.insert(owner.clone(), Value::Object(o_by_pane));
        }
        let mut agent_only = Map::new();
        for pane in panes {
            agent_only.insert(pane.clone(), Value::Bool(queue.agent_only(pane, id)));
        }
        id_state.insert(
            id.clone(),
            json!({
                "outcomes": outcomes,
                "retains": retains,
                "agent_only": agent_only,
            }),
        );
    }

    json!({
        "lists": lists,
        "panes": pane_state,
        "ids": id_state,
    })
}

fn run_batch(batch: SeedBatch, out: &mut impl Write) -> io::Result<()> {
    let now = Rc::new(Cell::new(10_000_i64));
    let elapsed = Rc::new(Cell::new(10_000_i64));
    let id_counter = Rc::new(Cell::new(0_u64));
    let notifications: Rc<RefCell<Vec<Notification>>> = Rc::new(RefCell::new(Vec::new()));

    let now_cb = Rc::clone(&now);
    let elapsed_cb = Rc::clone(&elapsed);
    let id_cb = Rc::clone(&id_counter);
    let notif_cb = Rc::clone(&notifications);

    let mut queue = PendingInputs::<String, String>::new(
        move |owner, pane, messages, removed| {
            notif_cb.borrow_mut().push(Notification {
                owner: owner.clone(),
                pane: pane.to_owned(),
                messages,
                removed,
            });
        },
        move || now_cb.get(),
    )
    .with_elapsed(move || elapsed_cb.get())
    .with_start_timeout_ms(batch.start_timeout_ms)
    .with_new_id(move || {
        let next = id_cb.get() + 1;
        id_cb.set(next);
        format!("pending-{next}")
    })
    .with_per_pane(|owner| owner == "bridge");

    let mut records: Vec<PendingRecord<String, String>> = Vec::new();
    let mut known_ids: Vec<String> = Vec::new();
    let mut known_id_set: HashMap<String, ()> = HashMap::new();
    let mut waits: Vec<TurnWait> = Vec::new();
    let mut resend_handles: Vec<Option<ResendHandle>> = Vec::new();
    let mut settled_handles: std::collections::HashSet<ResendHandle> =
        std::collections::HashSet::new();

    for op in batch.ops {
        notifications.borrow_mut().clear();

        let ret: Value = match op {
            Op::AdvanceTime {
                delta_now,
                delta_elapsed,
            } => {
                now.set(now.get() + delta_now);
                elapsed.set(elapsed.get() + delta_elapsed);
                json!({ "now": now.get(), "elapsed": elapsed.get() })
            }
            Op::Enqueue {
                owner,
                pane,
                request_id,
                text,
                held,
                agent_only,
                fault,
            } => {
                let identity = PendingIdentity::new(Some("claude".to_owned()), "t1", None);
                match queue.enqueue(
                    owner,
                    pane,
                    request_id,
                    text,
                    "lease".to_owned(),
                    identity,
                    held,
                    agent_only,
                    fault,
                ) {
                    Ok(rec) => {
                        let id = rec.message.id.clone();
                        if known_id_set.insert(id.clone(), ()).is_none() {
                            known_ids.push(id.clone());
                        }
                        records.push(rec.clone());
                        json!({ "ok": true, "id": id, "message": rec.message })
                    }
                    Err(err) => {
                        json!({ "ok": false, "code": err.code, "message": err.message })
                    }
                }
            }
            Op::Claim { rec_idx, automatic } => {
                if let Some(rec) = records.get(rec_idx) {
                    Value::Bool(queue.claim(rec, automatic))
                } else {
                    Value::Null
                }
            }
            Op::Committing {
                rec_idx,
                steering,
                restarting,
                read_mark,
            } => {
                if let Some(rec) = records.get(rec_idx) {
                    queue.committing(rec, steering, restarting, read_mark);
                }
                Value::Null
            }
            Op::TypedAtOnce { pane, steering } => {
                queue.typed_at_once(&pane, steering);
                Value::Null
            }
            Op::AwaitTurn { pane } => {
                let w = queue.await_turn(&pane);
                waits.push(w);
                json!(waits.len() - 1)
            }
            Op::TurnOver {
                pane,
                wait_idx,
                told,
            } => {
                if let Some(&w) = waits.get(wait_idx) {
                    queue.turn_over(&pane, w, told);
                }
                Value::Null
            }
            Op::Settle {
                rec_idx,
                fault,
                uncertain,
                retry_when_ready,
                with_turn,
            } => {
                if let Some(rec) = records.get(rec_idx) {
                    let mode = match uncertain.as_str() {
                        "uncertain" => UncertainMode::Uncertain,
                        "preserve-turn" => UncertainMode::PreserveTurn,
                        _ => UncertainMode::None,
                    };
                    let turn = if with_turn {
                        let mut receipt = Map::new();
                        receipt.insert("k".to_owned(), Value::String("v".to_owned()));
                        Some(TurnReceipt {
                            turn_id: "turn-1".to_owned(),
                            receipt,
                        })
                    } else {
                        None
                    };
                    queue.settle(rec, fault, mode, retry_when_ready, turn);
                }
                Value::Null
            }
            Op::ConfirmRecorded { rec_idx, remember } => {
                if let Some(rec) = records.get(rec_idx) {
                    Value::Bool(queue.confirm_recorded(rec, || remember))
                } else {
                    Value::Null
                }
            }
            Op::Discard {
                rec_idx,
                withdrawal_only,
            } => {
                if let Some(rec) = records.get(rec_idx) {
                    Value::Bool(queue.discard(rec, withdrawal_only))
                } else {
                    Value::Null
                }
            }
            Op::Status { pane, status } => {
                queue.status(&pane, AgentStatus::from(status));
                Value::Null
            }
            Op::Baseline {
                pane,
                status,
                asked_at,
            } => {
                queue.baseline(&pane, AgentStatus::from(status), asked_at);
                Value::Null
            }
            Op::Observe { pane, status, mark } => {
                queue.observe(&pane, AgentStatus::from(status), mark);
                Value::Null
            }
            Op::Forget { pane } => {
                queue.forget(&pane);
                Value::Null
            }
            Op::Hold { owner, pane, fault } => {
                queue.hold(&owner, pane.as_deref(), fault);
                Value::Null
            }
            Op::HoldItem { rec_idx, fault } => {
                if let Some(rec) = records.get(rec_idx) {
                    queue.hold_item(rec, fault);
                }
                Value::Null
            }
            Op::Rehold { rec_idx, fault } => {
                if let Some(rec) = records.get(rec_idx) {
                    queue.rehold(rec, fault);
                }
                Value::Null
            }
            Op::HoldPane { pane, fault } => {
                queue.hold_pane(&pane, fault);
                Value::Null
            }
            Op::HoldQueued { pane, fault } => {
                queue.hold_queued(&pane, fault);
                Value::Null
            }
            Op::WaitingFor { pane, waiting } => {
                queue.waiting_for(&pane, waiting);
                Value::Null
            }
            Op::SendingWaitsFor { rec_idx, waiting } => {
                if let Some(rec) = records.get(rec_idx) {
                    queue.sending_waits_for(rec, waiting);
                }
                Value::Null
            }
            Op::MovePane { from, to, fault } => {
                queue.move_pane(&from, &to, fault);
                Value::Null
            }
            Op::Close { owner } => {
                queue.close(owner);
                Value::Null
            }
            Op::Expire => {
                let released = queue.expire();
                json!(released)
            }
            Op::BeginResend {
                pane,
                id,
                fingerprint,
                generation,
            } => {
                if known_id_set.insert(id.clone(), ()).is_none() {
                    known_ids.push(id.clone());
                }
                match queue.begin_resend(&pane, &id, &fingerprint, generation) {
                    Ok(ResendStart::Immediate(reply)) => {
                        resend_handles.push(None);
                        json!({ "kind": "immediate", "reply": reply })
                    }
                    Ok(ResendStart::Started(h)) => {
                        resend_handles.push(Some(h));
                        json!({ "kind": "started" })
                    }
                    Ok(ResendStart::InFlight(h)) => {
                        resend_handles.push(Some(h));
                        json!({ "kind": "in_flight" })
                    }
                    Ok(ResendStart::Failed) => {
                        resend_handles.push(None);
                        json!({ "kind": "failed" })
                    }
                    Err(err) => {
                        resend_handles.push(None);
                        json!({ "kind": "error", "code": err.code, "message": err.message })
                    }
                }
            }
            Op::CompleteResend { handle_idx, reply } => {
                if let Some(Some(h)) = resend_handles.get(handle_idx).copied() {
                    if settled_handles.insert(h) {
                        let r = queue.complete_resend(&h, reply, |c| !submit_not_typed(c));
                        json!(r)
                    } else {
                        Value::Null
                    }
                } else {
                    Value::Null
                }
            }
            Op::FailResend { handle_idx } => {
                if let Some(Some(h)) = resend_handles.get(handle_idx).copied() {
                    if settled_handles.insert(h) {
                        queue.fail_resend(&h);
                    }
                }
                Value::Null
            }
            Op::ResendReply { handle_idx } => {
                if let Some(Some(h)) = resend_handles.get(handle_idx).copied() {
                    json!(queue.resend_reply(&h))
                } else {
                    Value::Null
                }
            }
            Op::GetRecord { owner, pane, id } => {
                let got = queue.get(&owner, &pane, &id).map(|r| &r.message);
                json!(got)
            }
            Op::CheckIdentity {
                before,
                after,
                platform,
            } => Value::Bool(same_pending_identity(&before, &after, Some(&platform))),
            Op::CheckBirth {
                before,
                after,
                platform,
            } => Value::Bool(same_process_birth(before, after, Some(&platform))),
            Op::CheckSubmitNotTyped { code } => Value::Bool(submit_not_typed(&code)),
        };

        let notifs = std::mem::take(&mut *notifications.borrow_mut());
        let state = capture_state(&queue, &batch.owners, &batch.panes, &known_ids);
        let step_out = StepOutput {
            ret,
            notifications: notifs,
            state,
        };
        serde_json::to_writer(&mut *out, &step_out).map_err(io::Error::other)?;
        out.write_all(b"\n")?;
    }
    out.flush()
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let batch: SeedBatch = serde_json::from_str(&line).map_err(io::Error::other)?;
        run_batch(batch, &mut out)?;
    }
    Ok(())
}
