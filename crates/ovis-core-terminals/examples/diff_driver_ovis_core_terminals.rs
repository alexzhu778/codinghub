//! NDJSON stdin/stdout differential testing driver for `ovis-core-terminals`.
//!
//! Covers both `core/terminals` (registry, geometry, attach/resize/release-size/detach/
//! conversation-watch/delta/pane-moved, ReplayBuffer, OutputWindow) and `core/terminal-process`
//! (attachScreenStarted, refusalLineStart, screenGrid, paneGrid, AttachOutputTail,
//! AttachReverseVideo, AttachStartupProbes, isTakeoverExit).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

use ovis_core_terminals::error::TerminalError;
use ovis_core_terminals::output::{
    AttachOutputTail, AttachReverseVideo, AttachStartupProbes, OutputWindow, ReplayBuffer,
    crossing_ms, is_takeover_exit, wire_bytes,
};
use ovis_core_terminals::protocol::{
    AttachRequest, ClientState, ConversationDeltaFrame, ConversationWatchRequest, HerdrPane,
    ResizeRequest, ServerMessage, SessionSnapshot,
};
use ovis_core_terminals::terminal_process::{
    AttachmentKind, PaneAttachment, PtyAttemptState, attach_screen_started, is_preamble, pane_grid,
    refusal_line_start, screen_grid,
};
use ovis_core_terminals::terminals::{TerminalRegistry, TerminalRegistryConfig, valid_geometry};
use ovis_core_terminals::traits::{
    CommandRunner, ConversationMonitorConfig, CoreSpawnSpec, MemoryConversationWatcher,
    MirrorSpawnSpec, ProcessProbe, PtySpawnSpec, RecordingCallbacks, SessionCommand, VirtualClock,
    WindowsControlSpec,
};

struct DiffProbe;
impl ProcessProbe for DiffProbe {
    fn terminal_attach_supported(&mut self) -> Result<bool, TerminalError> {
        Ok(true)
    }
    fn session_snapshot(&mut self, _: Option<u64>) -> Result<SessionSnapshot, TerminalError> {
        Ok(SessionSnapshot::default())
    }
    fn which(&mut self, _: &str, _: &str, _: &str) -> Result<Option<String>, TerminalError> {
        Ok(Some("/fixture/herdr".into()))
    }
    fn native_control(&mut self, _: &str) -> Result<Option<String>, TerminalError> {
        Ok(None)
    }
    fn is_core_runtime(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct DiffRunner {
    next_id: u64,
}
impl CommandRunner for DiffRunner {
    fn spawn_pty(&mut self, _: PtySpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        Ok(self.next_id)
    }
    fn spawn_core(&mut self, _: CoreSpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        Ok(self.next_id)
    }
    fn spawn_mirror(&mut self, _: MirrorSpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        Ok(self.next_id)
    }
    fn spawn_windows_control(&mut self, _: WindowsControlSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        Ok(self.next_id)
    }
    fn control(&mut self, _: u64, _: SessionCommand) -> Result<bool, TerminalError> {
        Ok(true)
    }
    fn pane_read(&mut self, _: &str) -> Result<String, TerminalError> {
        Ok(String::new())
    }
    fn pane_send_text(&mut self, _: &str, _: &str) -> Result<(), TerminalError> {
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op")]
enum DiffOp {
    #[serde(rename = "reset")]
    Reset {
        replay_limit: usize,
        panes: Vec<String>,
    },
    #[serde(rename = "valid_geometry")]
    ValidGeometry { cols: f64, rows: f64 },
    #[serde(rename = "attach_screen_started")]
    AttachScreenStarted { held: String },
    #[serde(rename = "refusal_line_start")]
    RefusalLineStart { text: String },
    #[serde(rename = "screen_grid")]
    ScreenGrid { update: String },
    #[serde(rename = "pane_grid")]
    PaneGrid {
        snapshot: SessionSnapshot,
        pane: HerdrPane,
    },
    #[serde(rename = "is_takeover_exit")]
    IsTakeoverExit { output: String },
    #[serde(rename = "wire_bytes")]
    WireBytes { text: String },
    #[serde(rename = "crossing_ms")]
    CrossingMs { wire: usize },
    #[serde(rename = "replay_append")]
    ReplayAppend { data: String },
    #[serde(rename = "window_write")]
    WindowWrite { bytes: usize, wire: usize },
    #[serde(rename = "window_ack")]
    WindowAck { offset: i64 },
    #[serde(rename = "window_check")]
    WindowCheck {
        buffered: usize,
        now: u64,
        large: usize,
        alone: bool,
    },
    #[serde(rename = "tail_push")]
    TailPush { data: String },
    #[serde(rename = "tail_flush")]
    TailFlush { taken: bool },
    #[serde(rename = "rv_push")]
    RvPush { data: String },
    #[serde(rename = "rv_flush")]
    RvFlush,
    #[serde(rename = "probes_take")]
    ProbesTake { data: String },
    #[serde(rename = "probes_flush")]
    ProbesFlush,
    #[serde(rename = "reg_attach")]
    RegAttach {
        client: String,
        pane_id: String,
        cols: f64,
        rows: f64,
        keep_size: bool,
        flow_control: Option<String>,
        receipt_resume_id: Option<String>,
    },
    #[serde(rename = "reg_resize")]
    RegResize {
        client: String,
        pane_id: String,
        cols: f64,
        rows: f64,
    },
    #[serde(rename = "reg_release_size")]
    RegReleaseSize { client: String, pane_id: String },
    #[serde(rename = "reg_detach")]
    RegDetach { client: String, pane_id: String },
    #[serde(rename = "reg_conversation_watch")]
    RegConversationWatch {
        client: String,
        pane_id: String,
        enabled: bool,
        detached: Option<bool>,
    },
    #[serde(rename = "reg_notify_delta")]
    RegNotifyDelta {
        pane_id: String,
        text: String,
        accept_c1: bool,
        accept_c2: bool,
    },
    #[serde(rename = "reg_drain_output")]
    RegDrainOutput { client: String },
    #[serde(rename = "reg_pane_moved")]
    RegPaneMoved { from: String, to: String },
}

#[derive(Serialize)]
struct FrameSummary {
    #[serde(rename = "type")]
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cols: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replay: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reset: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resync: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delta: Option<String>,
}

fn summarize_frame(msg: &ServerMessage) -> FrameSummary {
    match msg {
        ServerMessage::PtyData {
            pane_id,
            data,
            replay,
            ..
        } => FrameSummary {
            kind: "pty-data".into(),
            pane_id: Some(pane_id.clone()),
            code: None,
            cols: None,
            rows: None,
            data: Some(data.clone()),
            replay: *replay,
            reset: None,
            resync: None,
            delta: None,
        },
        ServerMessage::PtyExit { pane_id, .. } => FrameSummary {
            kind: "pty-exit".into(),
            pane_id: Some(pane_id.clone()),
            code: None,
            cols: None,
            rows: None,
            data: None,
            replay: None,
            reset: None,
            resync: None,
            delta: None,
        },
        ServerMessage::PaneGeometry {
            pane_id,
            cols,
            rows,
            ..
        } => FrameSummary {
            kind: "pane-geometry".into(),
            pane_id: Some(pane_id.clone()),
            code: None,
            cols: Some(*cols),
            rows: Some(*rows),
            data: None,
            replay: None,
            reset: None,
            resync: None,
            delta: None,
        },
        ServerMessage::InputReady { pane_id, .. } => FrameSummary {
            kind: "input-ready".into(),
            pane_id: Some(pane_id.clone()),
            code: None,
            cols: None,
            rows: None,
            data: None,
            replay: None,
            reset: None,
            resync: None,
            delta: None,
        },
        ServerMessage::OutputRecovering { pane_id } => FrameSummary {
            kind: "output-recovering".into(),
            pane_id: Some(pane_id.clone()),
            code: None,
            cols: None,
            rows: None,
            data: None,
            replay: None,
            reset: None,
            resync: None,
            delta: None,
        },
        ServerMessage::AttachResumed { pane_id } => FrameSummary {
            kind: "attach-resumed".into(),
            pane_id: Some(pane_id.clone()),
            code: None,
            cols: None,
            rows: None,
            data: None,
            replay: None,
            reset: None,
            resync: None,
            delta: None,
        },
        ServerMessage::ConversationChanged { pane_id, .. } => FrameSummary {
            kind: "conversation-changed".into(),
            pane_id: Some(pane_id.clone()),
            code: None,
            cols: None,
            rows: None,
            data: None,
            replay: None,
            reset: None,
            resync: None,
            delta: None,
        },
        ServerMessage::ConversationDelta {
            pane_id,
            delta,
            reset,
            resync,
            ..
        } => FrameSummary {
            kind: "conversation-delta".into(),
            pane_id: Some(pane_id.clone()),
            code: None,
            cols: None,
            rows: None,
            data: None,
            replay: None,
            reset: *reset,
            resync: *resync,
            delta: delta.clone(),
        },
        ServerMessage::Error { code, pane_id, .. } => FrameSummary {
            kind: "error".into(),
            pane_id: pane_id.clone(),
            code: Some(code.clone()),
            cols: None,
            rows: None,
            data: None,
            replay: None,
            reset: None,
            resync: None,
            delta: None,
        },
    }
}

type DiffReg =
    TerminalRegistry<DiffProbe, DiffRunner, MemoryConversationWatcher, RecordingCallbacks>;

fn new_registry(panes: &[String]) -> DiffReg {
    let mut reg = TerminalRegistry::new(
        TerminalRegistryConfig {
            hold_for: 0,
            held_retry: 0,
            retry_for: 0,
            relookup_for: 0,
            ..Default::default()
        },
        VirtualClock::new(10_000),
        DiffProbe,
        DiffRunner::default(),
        MemoryConversationWatcher::new(ConversationMonitorConfig::default()),
        RecordingCallbacks::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.add_client(ClientState::new("c2", true));
    reg.add_client(ClientState::new("c3", false));
    for (idx, p) in panes.iter().enumerate() {
        let mut att = PaneAttachment::new(
            (idx + 1) as u64,
            p.clone(),
            format!("term_{idx}"),
            None,
            AttachmentKind::Pty,
            80,
            24,
        );
        att.ready = true;
        att.attempt = Some(PtyAttemptState::new(
            (idx + 100) as u64,
            false,
            None,
            0,
            80,
            24,
        ));
        reg.insert_attachment(att);
    }
    reg
}

fn drain_reg_state(reg: &mut DiffReg) -> Value {
    let mut frames_map = serde_json::Map::new();
    for cid in ["c1", "c2", "c3"] {
        let drained: Vec<FrameSummary> = reg.clients[cid]
            .sent_frames
            .drain(..)
            .map(|f| summarize_frame(&f))
            .collect();
        frames_map.insert(cid.to_string(), json!(drained));
    }
    let mut views = serde_json::Map::new();
    let mut keys: Vec<String> = reg.attachments.keys().cloned().collect();
    keys.sort();
    for k in keys {
        let a = &reg.attachments[&k];
        views.insert(
            k,
            json!({
                "cols": a.cols,
                "rows": a.rows,
                "held": a.held,
                "clients": a.clients.len(),
            }),
        );
    }
    json!({
        "frames": frames_map,
        "views": views,
    })
}

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    let mut replay = ReplayBuffer::new(1024);
    let mut window = OutputWindow::new("win-1", None);
    let mut tail = AttachOutputTail::new();
    let mut rv = AttachReverseVideo::new();
    let mut probes = AttachStartupProbes::new();
    let mut reg = new_registry(&["p0".to_string(), "p1".to_string()]);

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.is_empty() {
            continue;
        }
        let op: DiffOp = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(err) => {
                let _ = writeln!(stdout, "{}", json!({ "error": err.to_string() }));
                let _ = stdout.flush();
                continue;
            }
        };

        let out: Value = match op {
            DiffOp::Reset {
                replay_limit,
                panes,
            } => {
                replay = ReplayBuffer::new(replay_limit);
                window = OutputWindow::new("win-1", None);
                tail = AttachOutputTail::new();
                rv = AttachReverseVideo::new();
                probes = AttachStartupProbes::new();
                reg = new_registry(&panes);
                json!({ "ok": true })
            }
            DiffOp::ValidGeometry { cols, rows } => match valid_geometry(cols, rows) {
                Some(g) => json!({ "cols": g.cols, "rows": g.rows }),
                None => Value::Null,
            },
            DiffOp::AttachScreenStarted { held } => json!(attach_screen_started(&held)),
            DiffOp::RefusalLineStart { text } => match refusal_line_start(&text) {
                Some(idx) => json!(idx as i64),
                None => json!(-1),
            },
            DiffOp::ScreenGrid { update } => match screen_grid(&update) {
                Some(g) => json!({ "cols": g.cols, "rows": g.rows }),
                None => Value::Null,
            },
            DiffOp::PaneGrid { snapshot, pane } => match pane_grid(&snapshot, &pane) {
                Some(d) => json!({ "width": d.width, "height": d.height }),
                None => Value::Null,
            },
            DiffOp::IsTakeoverExit { output } => json!(is_takeover_exit(&output)),
            DiffOp::WireBytes { text } => json!(wire_bytes(&text)),
            DiffOp::CrossingMs { wire } => json!(crossing_ms(wire)),
            DiffOp::ReplayAppend { data } => {
                replay.append(&data);
                json!({
                    "truncated": replay.truncated(),
                    "alternateScreen": replay.alternate_screen(),
                    "text": replay.text(),
                })
            }
            DiffOp::WindowWrite { bytes, wire } => {
                let sent = window.write(bytes, wire);
                json!({
                    "sent": sent,
                    "pending": window.pending(),
                    "blocked": window.blocked,
                })
            }
            DiffOp::WindowAck { offset } => {
                let ok = window.acknowledge("win-1", offset);
                json!({
                    "ok": ok,
                    "pending": window.pending(),
                    "blocked": window.blocked,
                })
            }
            DiffOp::WindowCheck {
                buffered,
                now,
                large,
                alone,
            } => {
                let verdict = window.check(buffered, now, large, alone);
                json!({ "verdict": verdict })
            }
            DiffOp::TailPush { data } => {
                let visible = tail.push(&data);
                json!({
                    "visible": visible,
                    "pending": tail.pending(),
                    "complete": tail.complete(),
                })
            }
            DiffOp::TailFlush { taken } => {
                let flushed = tail.flush(taken);
                json!({
                    "flushed": flushed,
                    "pending": tail.pending(),
                })
            }
            DiffOp::RvPush { data } => json!({ "out": rv.push(&data) }),
            DiffOp::RvFlush => json!({ "out": rv.flush() }),
            DiffOp::ProbesTake { data } => {
                let res = probes.take(&data, is_preamble);
                let (output, replies) = (res.output, res.replies);
                json!({ "output": output, "replies": replies })
            }
            DiffOp::ProbesFlush => json!({ "flushed": probes.flush() }),
            DiffOp::RegAttach {
                client,
                pane_id,
                cols,
                rows,
                keep_size,
                flow_control,
                receipt_resume_id,
            } => {
                if !ovis_core_terminals::js_blank::is_js_blank(&pane_id)
                    && valid_geometry(cols, rows).is_some()
                    && flow_control.as_deref().is_none_or(|f| f == "ack")
                    && !reg.attachments.contains_key(&pane_id)
                {
                    let mut att = PaneAttachment::new(
                        900 + reg.attachments.len() as u64,
                        pane_id.clone(),
                        format!("term_{pane_id}"),
                        None,
                        AttachmentKind::Pty,
                        80,
                        24,
                    );
                    att.ready = true;
                    att.attempt = Some(PtyAttemptState::new(950, false, None, 0, 80, 24));
                    reg.insert_attachment(att);
                }
                let _ = reg.handle_attach(
                    &client,
                    &AttachRequest {
                        pane_id: pane_id.clone(),
                        cols,
                        rows,
                        keep_size,
                        windows_fit: false,
                        flow_control,
                        compress: None,
                        receipt_resume_id,
                    },
                );
                let resume = reg
                    .clients
                    .get(&client)
                    .and_then(|c| c.attached.get(&pane_id))
                    .and_then(|cl| cl.receipt_resume_id.clone());
                let mut state = drain_reg_state(&mut reg);
                if let Some(obj) = state.as_object_mut() {
                    obj.insert("resumeId".into(), json!(resume));
                }
                state
            }
            DiffOp::RegResize {
                client,
                pane_id,
                cols,
                rows,
            } => {
                let _ = reg.handle_resize(
                    &client,
                    &ResizeRequest {
                        pane_id,
                        cols,
                        rows,
                    },
                );
                drain_reg_state(&mut reg)
            }
            DiffOp::RegReleaseSize { client, pane_id } => {
                let _ = reg.handle_release_size(&client, &pane_id);
                drain_reg_state(&mut reg)
            }
            DiffOp::RegDetach { client, pane_id } => {
                let _ = reg.handle_detach(&client, &pane_id);
                drain_reg_state(&mut reg)
            }
            DiffOp::RegConversationWatch {
                client,
                pane_id,
                enabled,
                detached,
            } => {
                let _ = reg.handle_conversation_watch(
                    &client,
                    &ConversationWatchRequest {
                        pane_id,
                        enabled,
                        detached,
                    },
                );
                drain_reg_state(&mut reg)
            }
            DiffOp::RegNotifyDelta {
                pane_id,
                text,
                accept_c1,
                accept_c2,
            } => {
                reg.clients["c1"].accept_send = accept_c1;
                reg.clients["c2"].accept_send = accept_c2;
                reg.notify_conversation_delta(ConversationDeltaFrame {
                    pane_id,
                    kind: Some("text".into()),
                    delta: Some(text),
                    reset: None,
                    resync: None,
                });
                reg.clients["c1"].accept_send = true;
                reg.clients["c2"].accept_send = true;
                drain_reg_state(&mut reg)
            }
            DiffOp::RegDrainOutput { client } => {
                reg.drain_output(&client);
                drain_reg_state(&mut reg)
            }
            DiffOp::RegPaneMoved { from, to } => {
                reg.pane_moved(&from, &to);
                drain_reg_state(&mut reg)
            }
        };

        let _ = writeln!(stdout, "{out}");
        let _ = stdout.flush();
    }
}
