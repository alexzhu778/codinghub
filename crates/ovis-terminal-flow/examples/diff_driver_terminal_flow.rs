use std::io::{self, BufRead, Write};

use ovis_terminal_flow::attach_batch::AttachBatch;
use ovis_terminal_flow::attach_output::{
    is_takeover_exit, AttachOutputTail, AttachReverseVideo, AttachStartupProbes,
};
use ovis_terminal_flow::attach_session::{take_replies, AttachAction, CoreAttachSession, Display};
use ovis_terminal_flow::output_window::{wire_bytes, OutputWindow, ReplayBuffer};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    OwNew {
        id: String,
    },
    OwWrite {
        bytes: u64,
        wire: u64,
    },
    OwJoin {
        replay: String,
        ahead: u64,
        now: u64,
        large: u64,
    },
    OwAck {
        id: String,
        offset: f64,
    },
    OwCheck {
        buffered: u64,
        now: u64,
        large: u64,
        alone: bool,
    },
    RbNew {
        limit: usize,
    },
    RbAppend {
        data: String,
    },
    WireBytes {
        text: String,
    },
    AoNew,
    AoReversePush {
        data: String,
    },
    AoReverseFlush,
    AoProbesTake {
        data: String,
        max_startup_len: usize,
    },
    AoProbesFlush,
    AoTailPush {
        data: String,
    },
    AoTailFlush {
        taken: bool,
    },
    AoIsTakeover {
        output: String,
    },
    AbNew,
    AbPush {
        data: String,
        now: u64,
    },
    AbEnd,
    AbTick {
        now: u64,
    },
    AbFlush,
    AbCancel,
    AsNew {
        terminal: String,
        cols: u16,
        rows: u16,
        automatic_input: bool,
    },
    AsOpen,
    AsData {
        data: String,
    },
    AsWrite {
        data: String,
        automatic: bool,
    },
    AsResize {
        cols: u16,
        rows: u16,
    },
    AsPause,
    AsResume,
    AsKill,
    AsTakeReplies {
        input: String,
        display: Display,
    },
}

#[derive(Default, Serialize)]
struct SessionStepOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode_current: Option<bool>,
    data: Vec<String>,
    paint_ends: usize,
    exits: Vec<Option<i32>>,
    writes: Vec<String>,
    auto_writes: Vec<String>,
    resizes: Vec<[u16; 2]>,
    focuses: Vec<bool>,
    facts: Vec<Display>,
    credits: Vec<usize>,
    closes: usize,
}

fn collect_actions(
    actions: Vec<AttachAction>,
    automatic_input: bool,
    session: &mut CoreAttachSession,
) -> SessionStepOut {
    let mut out = SessionStepOut::default();
    let mut queue = actions;
    while !queue.is_empty() {
        let batch = std::mem::take(&mut queue);
        for action in batch {
            match action {
                AttachAction::Open { .. } => {}
                AttachAction::Data { data, .. } => out.data.push(data),
                AttachAction::PaintEnd => out.paint_ends += 1,
                AttachAction::Exit { code } => out.exits.push(code),
                AttachAction::ChannelWrite { data } => out.writes.push(data),
                AttachAction::ChannelWriteAutomatic { data } => {
                    if automatic_input {
                        out.auto_writes.push(data);
                    } else {
                        out.writes.push(data);
                    }
                }
                AttachAction::ChannelResize { cols, rows } => out.resizes.push([cols, rows]),
                AttachAction::ChannelFocus { focused } => out.focuses.push(focused),
                AttachAction::ChannelFacts { display } => out.facts.push(display),
                AttachAction::ChannelCredit { bytes } => out.credits.push(bytes),
                AttachAction::ChannelClose => {
                    out.closes += 1;
                    queue.extend(session.on_channel_close_settled());
                }
            }
        }
    }
    out
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    let mut ow = OutputWindow::new("init");
    let mut rb = ReplayBuffer::new(64);
    let mut rev = AttachReverseVideo::new();
    let mut probes = AttachStartupProbes::new();
    let mut tail = AttachOutputTail::new();
    let mut ab = AttachBatch::new();
    let (mut session, _) = CoreAttachSession::new("t0", 80, 24);
    let mut session_auto = false;

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let op: Op = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                writeln!(
                    out,
                    "{{\"error\":{}}}",
                    serde_json::to_string(&e.to_string())
                        .unwrap_or_else(|_| "\"parse\"".to_string())
                )?;
                out.flush()?;
                continue;
            }
        };

        let resp = match op {
            Op::OwNew { id } => {
                ow = OutputWindow::new(id);
                serde_json::json!({ "ok": true })
            }
            Op::OwWrite { bytes, wire } => {
                let sent = ow.write(bytes, wire);
                serde_json::json!({
                    "sent": sent,
                    "pending": ow.pending(),
                    "blocked": ow.blocked(),
                })
            }
            Op::OwJoin {
                replay,
                ahead,
                now,
                large,
            } => {
                ow.join(&replay, ahead, now, large);
                serde_json::json!({ "join_until": ow.join_until() })
            }
            Op::OwAck { id, offset } => {
                let ok = ow.acknowledge_f64(&id, offset);
                serde_json::json!({
                    "ok": ok,
                    "pending": ow.pending(),
                    "blocked": ow.blocked(),
                    "join_until": ow.join_until(),
                })
            }
            Op::OwCheck {
                buffered,
                now,
                large,
                alone,
            } => {
                let verdict = ow.check(buffered, now, large, alone);
                serde_json::json!({
                    "verdict": verdict,
                    "join_until": ow.join_until(),
                })
            }
            Op::RbNew { limit } => {
                rb = ReplayBuffer::new(limit);
                serde_json::json!({ "ok": true })
            }
            Op::RbAppend { data } => {
                rb.append(&data);
                serde_json::json!({
                    "text": rb.text(),
                    "recent": rb.recent(),
                    "truncated": rb.truncated(),
                    "alternate_screen": rb.alternate_screen(),
                })
            }
            Op::WireBytes { text } => {
                serde_json::json!({ "bytes": wire_bytes(&text) })
            }
            Op::AoNew => {
                rev = AttachReverseVideo::new();
                probes = AttachStartupProbes::new();
                tail = AttachOutputTail::new();
                serde_json::json!({ "ok": true })
            }
            Op::AoReversePush { data } => {
                serde_json::json!({ "out": rev.push(&data) })
            }
            Op::AoReverseFlush => {
                serde_json::json!({ "out": rev.flush() })
            }
            Op::AoProbesTake {
                data,
                max_startup_len,
            } => {
                let res = probes.take(&data, |s| s.chars().count() <= max_startup_len);
                serde_json::json!({ "output": res.output, "replies": res.replies })
            }
            Op::AoProbesFlush => {
                serde_json::json!({ "out": probes.flush() })
            }
            Op::AoTailPush { data } => {
                let emitted = tail.push(&data);
                serde_json::json!({
                    "out": emitted,
                    "pending": tail.pending(),
                    "complete": tail.complete(),
                })
            }
            Op::AoTailFlush { taken } => {
                let emitted = tail.flush(taken);
                serde_json::json!({
                    "out": emitted,
                    "pending": tail.pending(),
                    "complete": tail.complete(),
                })
            }
            Op::AoIsTakeover { output } => {
                serde_json::json!({ "takeover": is_takeover_exit(&output) })
            }
            Op::AbNew => {
                ab = AttachBatch::new();
                serde_json::json!({ "ok": true })
            }
            Op::AbPush { data, now } => {
                let frames = ab.push(&data, now);
                serde_json::json!({ "frames": frames })
            }
            Op::AbEnd => {
                let frames = ab.end();
                serde_json::json!({ "frames": frames })
            }
            Op::AbTick { now } => {
                let frames = ab.tick(now);
                serde_json::json!({ "frames": frames })
            }
            Op::AbFlush => {
                let frames: Vec<String> = ab.flush().into_iter().collect();
                serde_json::json!({ "frames": frames })
            }
            Op::AbCancel => {
                ab.cancel();
                serde_json::json!({ "ok": true })
            }
            Op::AsNew {
                terminal,
                cols,
                rows,
                automatic_input,
            } => {
                let (s, _) = CoreAttachSession::new(terminal, cols, rows);
                session = s;
                session_auto = automatic_input;
                serde_json::json!({ "ok": true })
            }
            Op::AsOpen => {
                let acts = session.on_channel_opened();
                let res = collect_actions(acts, session_auto, &mut session);
                serde_json::to_value(res).unwrap_or(serde_json::Value::Null)
            }
            Op::AsData { data } => {
                let acts = session.on_channel_data(data.as_bytes());
                let res = collect_actions(acts, session_auto, &mut session);
                serde_json::to_value(res).unwrap_or(serde_json::Value::Null)
            }
            Op::AsWrite { data, automatic } => {
                let (ok, acts) = session.write(&data, automatic);
                let mut res = collect_actions(acts, session_auto, &mut session);
                res.ok = Some(ok);
                serde_json::to_value(res).unwrap_or(serde_json::Value::Null)
            }
            Op::AsResize { cols, rows } => {
                let acts = session.resize(cols, rows);
                let res = collect_actions(acts, session_auto, &mut session);
                serde_json::to_value(res).unwrap_or(serde_json::Value::Null)
            }
            Op::AsPause => {
                session.pause();
                serde_json::json!({ "mode_current": session.mode_current() })
            }
            Op::AsResume => {
                let acts = session.resume();
                let mut res = collect_actions(acts, session_auto, &mut session);
                res.mode_current = Some(session.mode_current());
                serde_json::to_value(res).unwrap_or(serde_json::Value::Null)
            }
            Op::AsKill => {
                let acts = session.kill();
                let res = collect_actions(acts, session_auto, &mut session);
                serde_json::to_value(res).unwrap_or(serde_json::Value::Null)
            }
            Op::AsTakeReplies { input, mut display } => {
                let res = take_replies(&input, &mut display);
                serde_json::json!({
                    "rest": res.rest,
                    "focus": res.focus,
                    "display": display,
                })
            }
        };

        writeln!(out, "{resp}")?;
        out.flush()?;
    }
    Ok(())
}
