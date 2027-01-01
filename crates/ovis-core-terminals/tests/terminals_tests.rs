//! 1:1 port of Ovis `server/core/terminals.test.ts` (all 38 `it(...)` test suites).
//! 100% self-contained, deterministic, zero host process or network dependencies, zero `#[ignore]`.

use base64::Engine as _;
use indexmap::IndexMap;
use std::collections::VecDeque;

use ovis_core_terminals::error::{SupportedEngine, TerminalError};
use ovis_core_terminals::output::{
    ATTACH_BATCH_MAX_MS, ATTACH_FRAME_BYTES, ATTACH_STREAM_COALESCE_MS, AttachBatch,
    OUTPUT_HARD_BYTES, OUTPUT_HIGH_BYTES, OUTPUT_JOIN_BYTES_PER_SECOND, OUTPUT_PAUSE_MAX_MS,
    OUTPUT_STALL_MS, OutputVerdict, OutputWindow, ReplayBuffer, TERMINAL_ZSTD,
    TERMINAL_ZSTD_MIN_BYTES, ZstdCompressor, crossing_ms, wire_bytes,
};
use ovis_core_terminals::protocol::{
    AttachRequest, ClientState, ConversationDeltaFrame, ConversationWatchRequest, EndReason,
    HerdrPane, PtyAckRequest, ResizeRequest, ServerMessage, SessionSnapshot, guard_keys,
};
use ovis_core_terminals::terminal_process::{
    ATTACH_HOLD_MS, ATTACH_LEAVE_KEYS, ATTACH_RESIZE_REDRAW_MS, ATTACH_TAKEOVER_EXIT_MS,
    AttachmentKind, CLEAR_HISTORY, CLEAR_JOINER_HISTORY, FitState, PaneAttachment,
};
use ovis_core_terminals::terminals::{TerminalRegistry, TerminalRegistryConfig};
use ovis_core_terminals::traits::{
    Clock, CommandRunner, ConversationMonitorConfig, CoreSpawnSpec, MemoryConversationWatcher,
    MirrorSpawnSpec, ProcessProbe, PtySpawnSpec, RecordingCallbacks, SessionCommand, VirtualClock,
    WindowsControlSpec,
};

// ---------------------------------------------------------------------------
// Deterministic In-Memory Test Doubles
// ---------------------------------------------------------------------------

struct MockProbe {
    attach_supported: bool,
    core_runtime: bool,
    windows: bool,
    which_result: Option<String>,
    native_control_cmd: Option<String>,
    socket_path: String,
    snapshots: VecDeque<Result<SessionSnapshot, TerminalError>>,
    default_snapshot: SessionSnapshot,
}

impl Default for MockProbe {
    fn default() -> Self {
        Self {
            attach_supported: true,
            core_runtime: false,
            windows: false,
            which_result: Some("/fixture/herdr".to_string()),
            native_control_cmd: None,
            socket_path: "/fixture/herdr.sock".to_string(),
            snapshots: VecDeque::new(),
            default_snapshot: SessionSnapshot {
                panes: vec![HerdrPane {
                    pane_id: "p".to_string(),
                    terminal_id: Some("term_0".to_string()),
                    restore_error: None,
                    grid: None,
                    cwd: Some("/fixture".to_string()),
                    title: None,
                    engine: Some("codex".to_string()),
                    focused: false,
                }],
                layouts: vec![],
            },
        }
    }
}

impl ProcessProbe for MockProbe {
    fn terminal_attach_supported(&mut self) -> Result<bool, TerminalError> {
        Ok(self.attach_supported)
    }

    fn session_snapshot(
        &mut self,
        _timeout_ms: Option<u64>,
    ) -> Result<SessionSnapshot, TerminalError> {
        if let Some(next) = self.snapshots.pop_front() {
            next
        } else {
            Ok(self.default_snapshot.clone())
        }
    }

    fn which(
        &mut self,
        _command: &str,
        _path_env: &str,
        _cwd: &str,
    ) -> Result<Option<String>, TerminalError> {
        Ok(self.which_result.clone())
    }

    fn native_control(&mut self, _socket: &str) -> Result<Option<String>, TerminalError> {
        Ok(self.native_control_cmd.clone())
    }

    fn is_core_runtime(&self) -> bool {
        self.core_runtime
    }

    fn is_windows(&self) -> bool {
        self.windows
    }

    fn herdr_socket_path(&self) -> Result<String, TerminalError> {
        Ok(self.socket_path.clone())
    }
}

/// Deterministic reversible in-memory compressor stub (base64 of raw bytes) for testing
/// zstd negotiation, min-byte threshold, and offset accounting without C FFI.
struct StubZstd {
    closed: bool,
}

impl ZstdCompressor for StubZstd {
    fn compress_base64(&mut self, data: &str) -> Option<String> {
        if self.closed {
            return None;
        }
        Some(base64::engine::general_purpose::STANDARD.encode(data.as_bytes()))
    }

    fn close(&mut self) {
        self.closed = true;
    }
}

#[derive(Default)]
struct MockRunner {
    next_id: u64,
    pty_spawns: Vec<PtySpawnSpec>,
    core_spawns: Vec<CoreSpawnSpec>,
    mirror_spawns: Vec<MirrorSpawnSpec>,
    commands: Vec<(u64, SessionCommand)>,
    writes: Vec<String>,
    enable_zstd: bool,
}

impl CommandRunner for MockRunner {
    fn spawn_pty(&mut self, spec: PtySpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        self.pty_spawns.push(spec);
        Ok(self.next_id)
    }

    fn spawn_core(&mut self, spec: CoreSpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        self.core_spawns.push(spec);
        Ok(self.next_id)
    }

    fn spawn_mirror(&mut self, spec: MirrorSpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        self.mirror_spawns.push(spec);
        Ok(self.next_id)
    }

    fn spawn_windows_control(&mut self, _spec: WindowsControlSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        Ok(self.next_id)
    }

    fn control(&mut self, session_id: u64, cmd: SessionCommand) -> Result<bool, TerminalError> {
        if let SessionCommand::Write { ref data, .. } = cmd {
            self.writes.push(data.clone());
        }
        self.commands.push((session_id, cmd));
        Ok(true)
    }

    fn pane_read(&mut self, _pane_id: &str) -> Result<String, TerminalError> {
        Ok(String::new())
    }

    fn pane_send_text(&mut self, _pane_id: &str, _data: &str) -> Result<(), TerminalError> {
        Ok(())
    }

    fn create_zstd(&mut self) -> Option<Box<dyn ZstdCompressor>> {
        if self.enable_zstd {
            Some(Box::new(StubZstd { closed: false }))
        } else {
            None
        }
    }
}

type TestRegistry =
    TerminalRegistry<MockProbe, MockRunner, MemoryConversationWatcher, RecordingCallbacks>;

fn make_registry(
    config: TerminalRegistryConfig,
    probe: MockProbe,
    runner: MockRunner,
) -> TestRegistry {
    TerminalRegistry::new(
        config,
        VirtualClock::new(10_000),
        probe,
        runner,
        MemoryConversationWatcher::new(ConversationMonitorConfig::default()),
        RecordingCallbacks::default(),
    )
}

fn attach_req(pane_id: &str) -> AttachRequest {
    AttachRequest {
        pane_id: pane_id.to_string(),
        cols: 80.0,
        rows: 24.0,
        keep_size: false,
        windows_fit: false,
        flow_control: None,
        compress: None,
        receipt_resume_id: None,
    }
}

fn painted_for(reg: &TestRegistry, client_id: &str) -> String {
    reg.clients[client_id]
        .sent_frames
        .iter()
        .filter_map(|f| match f {
            ServerMessage::PtyData { data, .. } => Some(data.as_str()),
            _ => None,
        })
        .collect()
}

fn sent_chunks_for(reg: &TestRegistry, client_id: &str) -> Vec<String> {
    reg.clients[client_id]
        .sent_frames
        .iter()
        .filter_map(|f| match f {
            ServerMessage::PtyData { data, .. } => Some(data.clone()),
            _ => None,
        })
        .collect()
}

fn has_input_ready(reg: &TestRegistry, client_id: &str) -> bool {
    reg.clients[client_id].sent_frames.iter().any(|f| {
        matches!(
            f,
            ServerMessage::InputReady {
                ready: None | Some(true),
                ..
            }
        )
    })
}

fn herdr_screen(cols: usize, rows: usize, text: &str, first: bool) -> String {
    let mut rest = String::new();
    for row in 2..=rows {
        rest.push_str(&format!("\x1b[{row};1H{}", " ".repeat(cols)));
    }
    let padded = format!("{text:<cols$}");
    let clear = if first { "\x1b[2J" } else { "" };
    format!(
        "\x1b[?2026h\x1b[?25l\x1b]8;;\x1b\\{clear}\x1b[1;1H\x1b[0;39;49m{padded}{rest}\x1b[0m\x1b[1;{}H\x1b[?25h\x1b[?2026l\x1b[1;{}H\x1b[?25h",
        text.len() + 1,
        text.len() + 1
    )
}

const REFUSAL: &str = "herdr: server shut down: terminal attach failed: terminal term_0 already has an attached client; retry with --takeover\r\n";
const TAKEOVER: &str =
    "\x1b[?1049l\x1b[?25h\x1b[0 qherdr: server shut down: terminal attach taken over\r\n";

// ===========================================================================
// 1. drops a failed conversation delta without closing the socket and resets the preview before the next delta
// ===========================================================================
#[test]
fn test_01_drops_failed_conversation_delta_and_resets_preview() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    let mut c = ClientState::new("c1", true);
    c.conversation_watches.insert("watched".to_string());
    reg.add_client(c);

    let delta = |text: &str| ConversationDeltaFrame {
        pane_id: "watched".to_string(),
        kind: Some("text".to_string()),
        delta: Some(text.to_string()),
        reset: None,
        resync: None,
    };

    reg.notify_conversation_delta(delta("first"));
    reg.clients["c1"].accept_send = false;
    reg.notify_conversation_delta(delta("missed"));
    reg.clients["c1"].accept_send = true;
    reg.drain_output("c1");

    assert!(reg.callbacks.ended_clients.is_empty());
    assert_eq!(
        reg.clients["c1"].sent_frames,
        vec![
            ServerMessage::ConversationDelta {
                pane_id: "watched".to_string(),
                kind: Some("text".to_string()),
                delta: Some("first".to_string()),
                reset: None,
                resync: None,
            },
            ServerMessage::ConversationDelta {
                pane_id: "watched".to_string(),
                kind: None,
                delta: None,
                reset: Some(true),
                resync: Some(true),
            },
        ]
    );
    reg.notify_conversation_delta(delta("next"));
    assert_eq!(
        reg.clients["c1"].sent_frames.last(),
        Some(&ServerMessage::ConversationDelta {
            pane_id: "watched".to_string(),
            kind: Some("text".to_string()),
            delta: Some("next".to_string()),
            reset: None,
            resync: None,
        })
    );
}

// ===========================================================================
// 2. sights a pane whose attachment carries herdr's Windows control as a native Windows pane
// ===========================================================================
#[test]
fn test_02_sights_native_windows_pane() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));

    let check = |reg: &mut TestRegistry, kind: AttachmentKind, with_fit: bool| -> bool {
        let mut att = PaneAttachment::new(
            1,
            "p".to_string(),
            "t".to_string(),
            Some(SupportedEngine::Codex),
            kind,
            80,
            24,
        );
        att.ready = true;
        if kind == AttachmentKind::Mirror {
            att.mirror_session_id = Some(99);
            if with_fit {
                att.fit = Some(FitState {
                    command: "herdr".to_string(),
                    terminal: "t".to_string(),
                    socket: "s".to_string(),
                    lease: None,
                    retiring_session: None,
                    epoch: 0,
                    slot: None,
                    blocked: IndexMap::new(),
                    passive_mirrors: Default::default(),
                });
            }
        }
        reg.insert_attachment(att);
        let mut req = attach_req("p");
        req.keep_size = true;
        reg.handle_attach("c1", &req).unwrap();
        let windows = reg.sight("c1", "p").windows;
        reg.close_attachment("p", None);
        windows
    };

    assert!(check(&mut reg, AttachmentKind::Mirror, true));
    assert!(!check(&mut reg, AttachmentKind::Mirror, false));
    assert!(!check(&mut reg, AttachmentKind::Pty, false));
}

// ===========================================================================
// 3. pauses a pane whose output waits behind a large frame queued after its attach (#2573)
// ===========================================================================
#[test]
fn test_03_pauses_behind_large_frame_and_starts_stall_clock_after_crossing() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    let mut att = PaneAttachment::new(1, "p".into(), "t".into(), None, AttachmentKind::Pty, 80, 24);
    att.ready = true;
    att.attempt = Some(ovis_core_terminals::terminal_process::PtyAttemptState::new(
        1, false, None, 0, 80, 24,
    ));
    reg.insert_attachment(att);

    let mut req = attach_req("p");
    req.keep_size = true;
    req.flow_control = Some("ack".to_string());
    reg.handle_attach("c1", &req).unwrap();

    // Simulate a large non-terminal frame excused ahead of terminal output.
    let snapshot = OUTPUT_HARD_BYTES + 128;
    reg.clients["c1"].buffered_amount = snapshot;
    reg.clients["c1"].excused_bytes = snapshot;

    // Queue terminal output hitting high watermark with 10 wire bytes.
    reg.clients["c1"]
        .output
        .get_mut("p")
        .unwrap()
        .write(OUTPUT_HIGH_BYTES, 10);
    reg.clients["c1"].buffered_amount += OUTPUT_HIGH_BYTES;

    let start = reg.clock.now_ms();
    for at in (0..5_000).step_by(500) {
        reg.clock.set(start + at);
        reg.reconcile_output("p");
    }
    assert!(matches!(
        reg.runner.commands.last(),
        Some((_, SessionCommand::Pause))
    ));
    assert!(reg.callbacks.ended_clients.is_empty());

    // Large frame crosses the wire.
    reg.clients["c1"].buffered_amount -= snapshot;
    reg.clients["c1"].excused_bytes = 0;

    let crossed = start + 5_000;
    let deadline = OUTPUT_STALL_MS + (10u64 * 1000).div_ceil(OUTPUT_JOIN_BYTES_PER_SECOND as u64);
    reg.clock.set(crossed);
    reg.reconcile_output("p");
    reg.clock.set(crossed + deadline - 1);
    reg.reconcile_output("p");
    assert!(reg.callbacks.ended_clients.is_empty());

    reg.clock.set(crossed + deadline);
    reg.reconcile_output("p");
    assert_eq!(
        reg.callbacks.ended_clients,
        vec![("c1".to_string(), EndReason::Stalled)]
    );
}

// ===========================================================================
// 4-6. keeps/stops slow viewer past OUTPUT_PAUSE_MAX_MS while it acknowledges (3 cases)
// ===========================================================================
#[test]
fn test_04_slow_viewer_past_output_pause_max_ms_while_acking() {
    for (peers, core) in [(0usize, true), (1, true), (0, false)] {
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            MockProbe::default(),
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("slow", false));
        for i in 0..peers {
            reg.add_client(ClientState::new(format!("peer{i}"), false));
        }
        let kind = if core {
            AttachmentKind::Core
        } else {
            AttachmentKind::Pty
        };
        let mut att = PaneAttachment::new(1, "p".into(), "t".into(), None, kind, 80, 24);
        att.ready = true;
        att.attempt = Some(ovis_core_terminals::terminal_process::PtyAttemptState::new(
            1, core, None, 0, 80, 24,
        ));
        reg.insert_attachment(att);

        let client_ids: Vec<String> = reg.clients.keys().cloned().collect();
        for cid in client_ids {
            let mut req = attach_req("p");
            req.keep_size = true;
            req.flow_control = Some("ack".to_string());
            reg.handle_attach(&cid, &req).unwrap();
        }
        let stream_id = reg.clients["slow"].output["p"].id.clone();
        reg.clients["slow"]
            .output
            .get_mut("p")
            .unwrap()
            .write(OUTPUT_HIGH_BYTES, 0);

        let start = reg.clock.now_ms();
        let mut acked = 0i64;
        let step = OUTPUT_STALL_MS / 2;
        let mut at = 0;
        while at <= OUTPUT_PAUSE_MAX_MS {
            reg.clock.set(start + at);
            acked += 1024;
            reg.handle_pty_ack(
                "slow",
                &PtyAckRequest {
                    pane_id: "p".into(),
                    stream_id: stream_id.clone(),
                    offset: acked,
                },
            )
            .unwrap();
            at += step;
        }
        let kept = core && peers == 0;
        let slow_ended: Vec<_> = reg
            .callbacks
            .ended_clients
            .iter()
            .filter(|(id, _)| id == "slow")
            .map(|(_, r)| *r)
            .collect();
        if kept {
            assert!(slow_ended.is_empty());
            assert!(matches!(
                reg.runner.commands.last(),
                Some((_, SessionCommand::Pause))
            ));
        } else {
            assert_eq!(slow_ended, vec![EndReason::Stalled]);
        }
    }
}

// ===========================================================================
// 7-9. holds/stops silent viewer once OUTPUT_STALL_MS pass without an ACK (3 cases)
// ===========================================================================
#[test]
fn test_05_silent_viewer_once_output_stall_ms_pass_without_ack() {
    for (peers, core) in [(0usize, true), (1, true), (0, false)] {
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            MockProbe::default(),
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("slow", false));
        for i in 0..peers {
            reg.add_client(ClientState::new(format!("peer{i}"), false));
        }
        let kind = if core {
            AttachmentKind::Core
        } else {
            AttachmentKind::Pty
        };
        let mut att = PaneAttachment::new(1, "p".into(), "t".into(), None, kind, 80, 24);
        att.ready = true;
        att.attempt = Some(ovis_core_terminals::terminal_process::PtyAttemptState::new(
            1, core, None, 0, 80, 24,
        ));
        reg.insert_attachment(att);

        let client_ids: Vec<String> = reg.clients.keys().cloned().collect();
        for cid in client_ids {
            let mut req = attach_req("p");
            req.keep_size = true;
            req.flow_control = Some("ack".to_string());
            reg.handle_attach(&cid, &req).unwrap();
        }
        let stream_id = reg.clients["slow"].output["p"].id.clone();
        reg.clients["slow"]
            .output
            .get_mut("p")
            .unwrap()
            .write(OUTPUT_HIGH_BYTES, 0);

        let start = reg.clock.now_ms();
        let mut stopped_at: Option<u64> = None;
        let step = OUTPUT_STALL_MS / 2;
        let mut at = 0;
        while at <= 5 * OUTPUT_STALL_MS && stopped_at.is_none() {
            reg.clock.set(start + at);
            reg.reconcile_output("p");
            if reg
                .callbacks
                .ended_clients
                .iter()
                .any(|(id, _)| id == "slow")
            {
                stopped_at = Some(at);
            }
            at += step;
        }
        let kept = core && peers == 0;
        if kept {
            assert_eq!(stopped_at, None);
            assert!(matches!(
                reg.runner.commands.last(),
                Some((_, SessionCommand::Pause))
            ));
            reg.handle_pty_ack(
                "slow",
                &PtyAckRequest {
                    pane_id: "p".into(),
                    stream_id,
                    offset: OUTPUT_HIGH_BYTES as i64,
                },
            )
            .unwrap();
            assert!(matches!(
                reg.runner.commands.last(),
                Some((_, SessionCommand::Resume))
            ));
        } else {
            assert_eq!(stopped_at, Some(OUTPUT_STALL_MS));
        }
    }
}

// ===========================================================================
// 10-14. drain vs kill on last-viewer detach/disconnect/remove/force-close/shutdown (#4174)
// ===========================================================================
#[test]
fn test_06_draining_attach_on_detach_vs_kill_on_disconnect_and_shutdown() {
    for how in [
        "detach",
        "disconnect",
        "remove during drain",
        "force close during drain",
        "shutdown during drain",
    ] {
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            MockProbe::default(),
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("c1", false));
        let mut att =
            PaneAttachment::new(1, "p".into(), "t".into(), None, AttachmentKind::Pty, 80, 24);
        att.ready = true;
        att.attempt = Some(ovis_core_terminals::terminal_process::PtyAttemptState::new(
            7, false, None, 0, 80, 24,
        ));
        reg.insert_attachment(att);

        let mut req = attach_req("p");
        req.keep_size = true;
        reg.handle_attach("c1", &req).unwrap();

        let sighting = reg.sight("c1", "p");
        assert!(guard_keys(&reg.sighting_facts(&sighting)));
        assert!(reg.write_sighting(&sighting, "a", false));

        if how == "disconnect" {
            reg.detach_claimed("c1");
        } else {
            reg.handle_detach("c1", "p").unwrap();
        }

        // After detach/disconnect, sighting is no longer valid for new input.
        assert!(!guard_keys(&reg.sighting_facts(&sighting)));

        if how == "detach" {
            assert!(reg.draining_attachments.contains_key("p"));
            assert!(
                reg.runner
                    .commands
                    .iter()
                    .any(|(sid, c)| *sid == 7 && *c == SessionCommand::Leave)
            );
            assert!(
                !reg.runner
                    .commands
                    .iter()
                    .any(|(sid, c)| *sid == 7 && *c == SessionCommand::Kill)
            );
        } else if how == "disconnect" {
            assert!(!reg.draining_attachments.contains_key("p"));
            assert!(
                reg.runner
                    .commands
                    .iter()
                    .any(|(sid, c)| *sid == 7 && *c == SessionCommand::Kill)
            );
        } else {
            match how {
                "remove during drain" => reg.detach_claimed("c1"),
                "force close during drain" => reg.close_attachment("p", None),
                "shutdown during drain" => reg.close_attachments(),
                _ => unreachable!(),
            }
            assert!(!reg.draining_attachments.contains_key("p"));
            assert!(
                reg.runner
                    .commands
                    .iter()
                    .any(|(sid, c)| *sid == 7 && *c == SessionCommand::Kill)
            );
        }
    }
}

// ===========================================================================
// 15. retains only a bounded opaque resume ID on an attach claim
// ===========================================================================
#[test]
fn test_07_retains_only_bounded_opaque_resume_id() {
    let valid = "12345678-1234-4234-8234-123456789abc";
    let long_x = "x".repeat(4096);
    let dashes = "-".repeat(36);
    let upper = valid.to_uppercase();
    for value in [
        valid,
        "",
        "not-a-resume-id",
        long_x.as_str(),
        dashes.as_str(),
        "00000000-0000-0000-0000-000000000000",
        "12345678-1234-1234-8234-123456789abc",
        upper.as_str(),
    ] {
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            MockProbe::default(),
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("c1", false));
        let mut att =
            PaneAttachment::new(1, "p".into(), "t".into(), None, AttachmentKind::Pty, 80, 24);
        att.ready = true;
        reg.insert_attachment(att);

        let mut req = attach_req("p");
        req.keep_size = true;
        req.receipt_resume_id = Some(value.to_string());
        reg.handle_attach("c1", &req).unwrap();
        let stored = reg.clients["c1"].attached["p"].receipt_resume_id.as_deref();
        assert_eq!(stored, if value == valid { Some(valid) } else { None });
    }
}

// ===========================================================================
// 16-19. preserves input readiness after replay for owner/observer joining a shared attach
// ===========================================================================
#[test]
fn test_08_preserves_input_readiness_after_replay_for_owner_and_observer() {
    for read_only in [false, true] {
        for ready in [false, true] {
            let mut reg = make_registry(
                TerminalRegistryConfig::default(),
                MockProbe::default(),
                MockRunner::default(),
            );
            reg.add_client(ClientState::new("c1", read_only));
            let mut att =
                PaneAttachment::new(1, "p".into(), "t".into(), None, AttachmentKind::Pty, 80, 24);
            att.ready = ready;
            att.replay.append("retained screen");
            reg.insert_attachment(att);

            let mut req = attach_req("p");
            req.keep_size = true;
            reg.handle_attach("c1", &req).unwrap();

            let frames = &reg.clients["c1"].sent_frames;
            let pty_frames: Vec<_> = frames
                .iter()
                .filter(|f| matches!(f, ServerMessage::PtyData { .. }))
                .collect();
            assert_eq!(pty_frames.len(), 1);
            assert!(matches!(
                pty_frames[0],
                ServerMessage::PtyData {
                    data,
                    replay: Some(true),
                    ..
                } if data == "retained screen"
            ));
            let ready_idx = frames
                .iter()
                .position(|f| matches!(f, ServerMessage::InputReady { .. }));
            let pty_idx = frames
                .iter()
                .position(|f| matches!(f, ServerMessage::PtyData { .. }))
                .unwrap();
            let geo_idx = frames
                .iter()
                .position(|f| {
                    matches!(
                        f,
                        ServerMessage::PaneGeometry {
                            cols: 80,
                            rows: 24,
                            ..
                        }
                    )
                })
                .unwrap();
            assert!(geo_idx < pty_idx);
            if ready {
                assert!(ready_idx.unwrap() > pty_idx);
            } else {
                assert_eq!(ready_idx, None);
            }
            assert!(
                !frames
                    .iter()
                    .any(|f| matches!(f, ServerMessage::OutputRecovering { .. }))
            );
        }
    }
}

// ===========================================================================
// 20-23. clears a herdr-core joiner's kept history once in its cut tail (4 cases)
// ===========================================================================
#[test]
fn test_09_clears_core_joiner_kept_history_once_in_cut_tail() {
    let cases = [
        (format!("{CLEAR_HISTORY}whole stream"), "none"),
        (
            format!("{CLEAR_HISTORY}{}main tail", "h".repeat(2048)),
            "ahead",
        ),
        (
            format!("\x1b[?1049h{}alternate tail", "a".repeat(2048)),
            "none",
        ),
        (
            format!("\x1b[?1049h{}\x1b[?1049lshell after", "a".repeat(2048)),
            "where it leaves",
        ),
    ];
    for (stream, cleared) in cases {
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            MockProbe::default(),
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("c1", false));
        let mut att = PaneAttachment::new(
            1,
            "p".into(),
            "t".into(),
            None,
            AttachmentKind::Core,
            80,
            24,
        );
        att.ready = true;
        att.replay = ReplayBuffer::new(1024);
        att.replay.append(&stream);
        reg.insert_attachment(att);

        let mut req = attach_req("p");
        req.keep_size = true;
        reg.handle_attach("c1", &req).unwrap();

        let mut expected_tail = ReplayBuffer::new(1024);
        expected_tail.append(&stream);
        let expected_data = match cleared {
            "ahead" => format!("{CLEAR_JOINER_HISTORY}{}", expected_tail.text()),
            "where it leaves" => {
                expected_tail
                    .text()
                    .replacen("\x1b[?1049l", CLEAR_JOINER_HISTORY, 1)
            }
            _ => expected_tail.text(),
        };
        assert_eq!(sent_chunks_for(&reg, "c1"), vec![expected_data]);
        assert!(!CLEAR_JOINER_HISTORY.contains("\x1b[2J"));
        assert!(!CLEAR_JOINER_HISTORY.contains("\x1b[H"));
    }
}

// ===========================================================================
// 24-25. tells owner/observer joining a recovering attach that replay is from before, once
// ===========================================================================
#[test]
fn test_10_tells_joiner_of_recovering_attach_once() {
    for read_only in [false, true] {
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            MockProbe::default(),
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("c1", read_only));
        let mut att =
            PaneAttachment::new(1, "p".into(), "t".into(), None, AttachmentKind::Pty, 80, 24);
        att.ready = false;
        att.recovering = true;
        att.replay.append("retained screen");
        reg.insert_attachment(att);

        let mut req = attach_req("p");
        req.keep_size = true;
        reg.handle_attach("c1", &req).unwrap();
        reg.handle_attach("c1", &req).unwrap();

        let frames = &reg.clients["c1"].sent_frames;
        let rec_count = frames
            .iter()
            .filter(|f| matches!(f, ServerMessage::OutputRecovering { pane_id } if pane_id == "p"))
            .count();
        assert_eq!(rec_count, 1);
        let rec_idx = frames
            .iter()
            .position(|f| matches!(f, ServerMessage::OutputRecovering { .. }))
            .unwrap();
        let pty_idx = frames
            .iter()
            .position(|f| matches!(f, ServerMessage::PtyData { .. }))
            .unwrap();
        assert!(rec_idx < pty_idx);
        assert!(!has_input_ready(&reg, "c1"));
    }
}

// ===========================================================================
// 26-28. never paints herdr's refusal (3 cases)
// ===========================================================================
#[test]
fn test_11_never_paints_herdr_refusal() {
    let cases: [(&str, Vec<String>, &str); 3] = [
        (
            "an OSC cut across reads before the refusal",
            vec![
                "\x1b[?1049h".into(),
                "\x1b]".into(),
                format!("0;title\x07{REFUSAL}"),
            ],
            "",
        ),
        (
            "a non-CSI escape before the refusal",
            vec!["\x1b[?1049h\x1b7".into(), format!("\x1b8{REFUSAL}")],
            "",
        ),
        (
            "a refusal after the screen it released",
            vec![
                "\x1b[?1049h\x1b[2J\x1b[1;1Hpane text".into(),
                format!("\r\n{REFUSAL}"),
            ],
            "pane text",
        ),
    ];
    for (_name, reads, screen) in cases {
        let cfg = TerminalRegistryConfig {
            hold_for: 60_000,
            held_retry: 60_000,
            retry_for: 0,
            relookup_for: 5_000,
            ..Default::default()
        };
        let mut reg = make_registry(cfg, MockProbe::default(), MockRunner::default());
        reg.add_client(ClientState::new("c1", false));
        let mut req = attach_req("p");
        req.keep_size = true;
        reg.handle_attach("c1", &req).unwrap();

        for r in &reads {
            reg.on_pty_data("p", 1, r);
        }
        assert!(painted_for(&reg, "c1").contains(screen));
        assert_eq!(has_input_ready(&reg, "c1"), !screen.is_empty());

        reg.on_pty_exit("p", 1, Some(1));
        assert!(!painted_for(&reg, "c1").contains("terminal attach failed"));
        assert!(!painted_for(&reg, "c1").contains("title"));
        let err_codes: Vec<&str> = reg.clients["c1"]
            .sent_frames
            .iter()
            .filter_map(|f| match f {
                ServerMessage::Error { code, .. } => Some(code.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(err_codes, vec!["attach_held"]);
    }
}

// ===========================================================================
// 29-30. settles an attach on its first screen vs keeps the hold when resized before screen
// ===========================================================================
#[test]
fn test_12_settles_first_screen_vs_keeps_hold_when_resized() {
    for resized in [false, true] {
        let cfg = TerminalRegistryConfig {
            hold_for: 60_000,
            held_retry: 60_000,
            retry_for: 0,
            relookup_for: 5_000,
            ..Default::default()
        };
        let mut reg = make_registry(cfg, MockProbe::default(), MockRunner::default());
        reg.add_client(ClientState::new("c1", false));
        reg.handle_attach("c1", &attach_req("p")).unwrap();
        if resized {
            reg.handle_resize(
                "c1",
                &ResizeRequest {
                    pane_id: "p".into(),
                    cols: 91.0,
                    rows: 27.0,
                },
            )
            .unwrap();
        }
        reg.on_pty_data("p", 1, "\x1b[?1049h\x1b[2J\x1b[1;1Hpane text");
        assert_eq!(has_input_ready(&reg, "c1"), !resized);
    }
}

// ===========================================================================
// 31. never paints herdr's takeover diagnostic when the displaced attach exits after the hold
// ===========================================================================
#[test]
fn test_13_never_paints_takeover_diagnostic_when_displaced_exits_after_hold() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    reg.on_pty_data("p", 1, &herdr_screen(80, 24, "pane text", true));
    assert!(has_input_ready(&reg, "c1"));

    reg.on_pty_data("p", 1, TAKEOVER);
    reg.advance_time_ms(ATTACH_HOLD_MS * 10);
    reg.on_pty_exit("p", 1, Some(1));
    let painted = painted_for(&reg, "c1");
    assert!(!painted.contains("terminal attach taken over"));
    assert!(painted.ends_with("\x1b[?1049l\x1b[?25h\x1b[0 q"));
}

// ===========================================================================
// 32. passes on the start of a takeover diagnostic that never completes once the exit wait runs out
// ===========================================================================
#[test]
fn test_14_passes_on_partial_takeover_diagnostic_after_exit_wait() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    reg.on_pty_data("p", 1, &herdr_screen(80, 24, "pane text", true));

    let partial = &TAKEOVER[..TAKEOVER.find("taken").unwrap()];
    reg.on_pty_data("p", 1, partial);
    reg.advance_time_ms(ATTACH_HOLD_MS + ATTACH_TAKEOVER_EXIT_MS - 1);
    assert!(!painted_for(&reg, "c1").contains("herdr: server shut down"));
    reg.advance_time_ms(1);
    assert!(painted_for(&reg, "c1").ends_with(partial));
}

// ===========================================================================
// 33-35. never paints herdr's takeover diagnostic split at arbitrary byte offsets
// ===========================================================================
#[test]
fn test_15_never_paints_split_takeover_diagnostic() {
    for cut in [
        TAKEOVER.find("herdr").unwrap(),
        TAKEOVER.find(" down").unwrap(),
        3,
    ] {
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            MockProbe::default(),
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("c1", false));
        reg.handle_attach("c1", &attach_req("p")).unwrap();
        reg.on_pty_data("p", 1, &herdr_screen(80, 24, "pane text", true));
        reg.advance_time_ms(ATTACH_HOLD_MS * 10);
        reg.on_pty_data("p", 1, &TAKEOVER[..cut]);
        reg.advance_time_ms(ATTACH_HOLD_MS * 5);
        reg.on_pty_data("p", 1, &TAKEOVER[cut..]);
        reg.advance_time_ms(ATTACH_HOLD_MS * 5);
        reg.on_pty_exit("p", 1, Some(1));
        let painted = painted_for(&reg, "c1");
        assert!(!painted.contains("herdr"));
        assert!(painted.ends_with("\x1b[?1049l\x1b[?25h\x1b[0 q"));
    }
}

// ===========================================================================
// 36. waits one bounded time from the diagnostic's first byte, however many line ends follow it
// ===========================================================================
#[test]
fn test_16_waits_one_bounded_time_from_diagnostic_first_byte() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    reg.on_pty_data("p", 1, &herdr_screen(80, 24, "pane text", true));
    reg.advance_time_ms(ATTACH_HOLD_MS * 10);
    reg.on_pty_data("p", 1, TAKEOVER);
    reg.advance_time_ms(ATTACH_TAKEOVER_EXIT_MS - 500);
    reg.on_pty_data("p", 1, "\r\n");
    reg.advance_time_ms(499);
    assert!(!painted_for(&reg, "c1").contains("terminal attach taken over"));
    reg.advance_time_ms(1);
    assert!(painted_for(&reg, "c1").ends_with(&format!("{TAKEOVER}\r\n")));
}

// ===========================================================================
// 37. passes on a pane's own takeover words when no exit follows them
// ===========================================================================
#[test]
fn test_17_passes_on_takeover_words_when_no_exit_follows() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    reg.on_pty_data("p", 1, &herdr_screen(80, 24, "pane text", true));
    reg.on_pty_data("p", 1, TAKEOVER);
    reg.advance_time_ms(ATTACH_HOLD_MS + ATTACH_TAKEOVER_EXIT_MS - 1);
    assert!(!painted_for(&reg, "c1").contains("terminal attach taken over"));
    reg.advance_time_ms(1);
    assert!(painted_for(&reg, "c1").ends_with(TAKEOVER));
}

// ===========================================================================
// 38-39. isolates core stream from herdr probes vs herdr attach startup probes and socket env
// ===========================================================================
#[test]
fn test_18_isolates_core_stream_vs_herdr_startup_probes_and_socket_env() {
    for on_core in [true, false] {
        let probe = MockProbe {
            core_runtime: on_core,
            ..Default::default()
        };
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            probe,
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("c1", false));
        reg.handle_attach("c1", &attach_req("p")).unwrap();

        let query = "\x1b[c";
        let setup = "\x1b[?1049h";
        let combined = format!("{query}{setup}");
        if on_core {
            reg.on_core_data("p", 1, &combined, true);
            reg.advance_time_ms(ATTACH_BATCH_MAX_MS);
            assert_eq!(painted_for(&reg, "c1"), combined);
            assert!(has_input_ready(&reg, "c1"));
            assert!(reg.runner.writes.is_empty());
            assert!(reg.runner.pty_spawns.is_empty());
            assert_eq!(reg.runner.core_spawns.len(), 1);
            assert_eq!(reg.runner.core_spawns[0].terminal_id, "term_0");
        } else {
            reg.on_pty_data("p", 1, &combined);
            assert_eq!(painted_for(&reg, "c1"), "");
            assert!(!has_input_ready(&reg, "c1"));
            assert_eq!(reg.runner.writes, vec!["\x1b[?1;2c"]);
            assert_eq!(
                reg.runner.pty_spawns[0].env,
                vec![(
                    "HERDR_SOCKET_PATH".to_string(),
                    "/fixture/herdr.sock".to_string()
                )]
            );
            assert_eq!(
                reg.runner.pty_spawns[0].args,
                vec!["terminal", "attach", "term_0"]
            );
            assert_eq!(
                reg.runner.pty_spawns[0].leave_chord.as_deref(),
                Some(ATTACH_LEAVE_KEYS)
            );
            reg.on_pty_data("p", 1, "screen");
            assert_eq!(painted_for(&reg, "c1"), format!("{setup}screen"));
        }
    }
}

// ===========================================================================
// 40. sends a herdr-core attach's history replay as one frame once hc's paint ends
// ===========================================================================
#[test]
fn test_19_sends_core_history_replay_as_one_frame_on_paint_end() {
    let probe = MockProbe {
        core_runtime: true,
        ..Default::default()
    };
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        probe,
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();

    for chunk in ["\x1b[3Jhistory 1\r\n", "history 2\r\n", "screen"] {
        reg.on_core_data("p", 1, chunk, true);
        reg.advance_time_ms(20);
    }
    assert!(has_input_ready(&reg, "c1"));
    assert!(sent_chunks_for(&reg, "c1").is_empty());
    reg.on_core_paint_end("p", 1);
    assert_eq!(
        sent_chunks_for(&reg, "c1"),
        vec!["\x1b[3Jhistory 1\r\nhistory 2\r\nscreen"]
    );
    reg.on_core_data("p", 1, "live", true);
    assert_eq!(
        sent_chunks_for(&reg, "c1").last().map(String::as_str),
        Some("live")
    );
}

// ===========================================================================
// 41. compresses a stream only for a viewer that offered zstd, keeps echo-sized output plain
// ===========================================================================
#[test]
fn test_20_compresses_only_for_zstd_viewer_and_keeps_short_echo_plain() {
    let probe = MockProbe {
        core_runtime: true,
        ..Default::default()
    };
    let runner = MockRunner {
        enable_zstd: true,
        ..Default::default()
    };
    let mut reg = make_registry(TerminalRegistryConfig::default(), probe, runner);
    for cid in ["zstd", "plain", "other"] {
        reg.add_client(ClientState::new(cid, false));
    }
    let mut r_zstd = attach_req("p");
    r_zstd.keep_size = true;
    r_zstd.flow_control = Some("ack".into());
    r_zstd.compress = Some(TERMINAL_ZSTD.into());
    reg.handle_attach("zstd", &r_zstd).unwrap();

    let mut r_plain = attach_req("p");
    r_plain.keep_size = true;
    r_plain.flow_control = Some("ack".into());
    reg.handle_attach("plain", &r_plain).unwrap();

    let mut r_other = attach_req("p");
    r_other.keep_size = true;
    r_other.flow_control = Some("ack".into());
    r_other.compress = Some("gzip".into());
    reg.handle_attach("other", &r_other).unwrap();

    reg.on_core_data("p", 1, CLEAR_HISTORY, true);
    reg.advance_time_ms(ATTACH_BATCH_MAX_MS);
    let mut seq = String::new();
    for n in 1..=200 {
        seq.push_str(&format!("{n}\r\n"));
    }
    let wide = "한글 출력 🚀 ".repeat(40);
    reg.on_core_data("p", 1, &seq, true);
    reg.on_core_data("p", 1, &wide, true);
    reg.advance_time_ms(ATTACH_STREAM_COALESCE_MS * 3);
    reg.on_core_data("p", 1, "x", true);

    let zstd_frames: Vec<_> = reg.clients["zstd"]
        .sent_frames
        .iter()
        .filter_map(|f| match f {
            ServerMessage::PtyData {
                data, zstd, flow, ..
            } => Some((
                data.as_str(),
                zstd.as_deref(),
                flow.as_ref().unwrap().offset,
            )),
            _ => None,
        })
        .collect();
    let plain_frames: Vec<_> = reg.clients["plain"]
        .sent_frames
        .iter()
        .filter_map(|f| match f {
            ServerMessage::PtyData {
                data, zstd, flow, ..
            } => Some((
                data.as_str(),
                zstd.as_deref(),
                flow.as_ref().unwrap().offset,
            )),
            _ => None,
        })
        .collect();

    assert!(zstd_frames.iter().any(|(_, z, _)| z.is_some()));
    let mut decoded = String::new();
    for (data, zstd, _) in &zstd_frames {
        if let Some(b64) = zstd {
            assert!(data.is_empty());
            let raw = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap();
            decoded.push_str(&String::from_utf8(raw).unwrap());
        } else {
            assert!(data.len() < TERMINAL_ZSTD_MIN_BYTES);
            decoded.push_str(data);
        }
    }
    let plain_text: String = plain_frames.iter().map(|(d, _, _)| *d).collect();
    assert_eq!(decoded, plain_text);
    assert!(plain_text.ends_with(&format!("{seq}{wide}x")));
    assert_eq!(zstd_frames.last().unwrap().0, "x");
    assert_eq!(zstd_frames.last().unwrap().1, None);
    assert!(plain_frames.iter().all(|(_, z, _)| z.is_none()));
    assert!(
        reg.clients["other"]
            .sent_frames
            .iter()
            .all(|f| !matches!(f, ServerMessage::PtyData { zstd: Some(_), .. }))
    );
    assert_eq!(
        zstd_frames.last().unwrap().2,
        plain_frames.last().unwrap().2
    );
}

// ===========================================================================
// 42. replays pre-join core bytes only to the joining viewer and delivers post-join bytes live
// ===========================================================================
#[test]
fn test_21_replays_pre_join_core_bytes_only_to_joiner() {
    let probe = MockProbe {
        core_runtime: true,
        ..Default::default()
    };
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        probe,
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.add_client(ClientState::new("peer", false));

    let mut req = attach_req("p");
    req.keep_size = true;
    reg.handle_attach("c1", &req).unwrap();
    reg.clients["c1"].sent_frames.clear();

    reg.on_core_data("p", 1, "before join", true);
    reg.handle_attach("peer", &req).unwrap();
    reg.on_core_data("p", 1, "after join", true);
    reg.advance_time_ms(ATTACH_BATCH_MAX_MS);

    let peer_data: Vec<_> = reg.clients["peer"]
        .sent_frames
        .iter()
        .filter_map(|f| match f {
            ServerMessage::PtyData { data, replay, .. } => Some((data.as_str(), *replay)),
            _ => None,
        })
        .collect();
    assert_eq!(peer_data.len(), 2);
    assert_eq!(peer_data[0].1, Some(true));
    assert!(peer_data[0].0.ends_with("before join"));
    assert_eq!(peer_data[1], ("after join", None));

    let c1_replays: Vec<_> = reg.clients["c1"]
        .sent_frames
        .iter()
        .filter_map(|f| match f {
            ServerMessage::PtyData { replay, .. } => Some(*replay),
            _ => None,
        })
        .collect();
    assert_eq!(c1_replays, vec![None, None]);
}

// ===========================================================================
// 43. delivers held core output before changing the viewer's grid
// ===========================================================================
#[test]
fn test_22_delivers_held_core_output_before_pane_geometry() {
    let probe = MockProbe {
        core_runtime: true,
        ..Default::default()
    };
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        probe,
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.add_client(ClientState::new("peer", false));

    let mut req = attach_req("p");
    req.keep_size = true;
    reg.handle_attach("c1", &req).unwrap();
    reg.on_core_data("p", 1, CLEAR_HISTORY, true);
    reg.handle_attach("peer", &req).unwrap();
    reg.clients["peer"].sent_frames.clear();

    reg.on_core_data("p", 1, "old grid", true);
    reg.handle_resize(
        "c1",
        &ResizeRequest {
            pane_id: "p".into(),
            cols: 40.0,
            rows: 24.0,
        },
    )
    .unwrap();
    reg.advance_time_ms(ATTACH_BATCH_MAX_MS);

    let peer_types: Vec<&str> = reg.clients["peer"]
        .sent_frames
        .iter()
        .map(|f| match f {
            ServerMessage::PtyData { .. } => "pty-data",
            ServerMessage::PaneGeometry { .. } => "pane-geometry",
            _ => "other",
        })
        .collect();
    assert_eq!(peer_types, vec!["pty-data", "pane-geometry"]);
    assert!(sent_chunks_for(&reg, "peer")[0].ends_with("old grid"));
}

// ===========================================================================
// 44. publishes replacement core output before input-ready and includes it in joiner's replay
// ===========================================================================
#[test]
fn test_23_publishes_replacement_core_output_before_input_ready() {
    let probe = MockProbe {
        core_runtime: true,
        ..Default::default()
    };
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        probe,
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.add_client(ClientState::new("peer", false));

    let mut req = attach_req("p");
    req.keep_size = true;
    reg.handle_attach("c1", &req).unwrap();
    reg.on_core_data("p", 1, "old screen", true);
    reg.advance_time_ms(ATTACH_BATCH_MAX_MS);

    // Replace core stream via exit + immediate relookup.
    reg.on_pty_exit("p", 1, Some(0));
    reg.clients["c1"].sent_frames.clear();

    reg.on_core_data("p", 2, "replacement screen", true);
    reg.handle_attach("peer", &req).unwrap();

    let c1_types: Vec<&str> = reg.clients["c1"]
        .sent_frames
        .iter()
        .map(|f| match f {
            ServerMessage::PtyData { .. } => "pty-data",
            ServerMessage::InputReady { .. } => "input-ready",
            _ => "other",
        })
        .collect();
    assert_eq!(c1_types, vec!["pty-data", "input-ready"]);
    let peer_first = reg.clients["peer"]
        .sent_frames
        .iter()
        .find_map(|f| match f {
            ServerMessage::PtyData { data, replay, .. } => Some((data.as_str(), *replay)),
            _ => None,
        })
        .unwrap();
    assert_eq!(peer_first.1, Some(true));
    assert!(peer_first.0.ends_with("replacement screen"));
}

// ===========================================================================
// 45. holds hc's first paint through pauses until its 9001 mark, though a frame splits the mark
// ===========================================================================
#[test]
fn test_24_holds_core_first_paint_until_split_9001_mark() {
    let probe = MockProbe {
        core_runtime: true,
        ..Default::default()
    };
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        probe,
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();

    reg.advance_time_ms(20);
    reg.on_core_data("p", 1, "\x18history one\r\n", true);
    reg.advance_time_ms(20);
    reg.on_core_data("p", 1, "history two\r\nscreen\x1b[0m\x1b[?90", true);
    reg.advance_time_ms(20);
    assert!(sent_chunks_for(&reg, "c1").is_empty());

    reg.on_core_data("p", 1, "01lprompt", true);
    assert_eq!(
        sent_chunks_for(&reg, "c1"),
        vec!["\x18history one\r\nhistory two\r\nscreen\x1b[0m\x1b[?9001lprompt"]
    );
    reg.on_core_data("p", 1, "live", true);
    assert_eq!(
        sent_chunks_for(&reg, "c1").last().map(String::as_str),
        Some("live")
    );
}

// ===========================================================================
// 46. gathers a burst of live core output into a few frames, every byte once and in order
// ===========================================================================
#[test]
fn test_25_gathers_live_core_output_burst_and_sends_after_quiet_spell() {
    let probe = MockProbe {
        core_runtime: true,
        ..Default::default()
    };
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        probe,
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    reg.on_core_data("p", 1, "screen", true);
    reg.advance_time_ms(ATTACH_BATCH_MAX_MS);
    reg.clients["c1"].sent_frames.clear();

    let lines: Vec<String> = (0..2000).map(|i| format!("{i}\r\n")).collect();
    for line in &lines {
        reg.on_core_data("p", 1, line, true);
    }
    assert_eq!(sent_chunks_for(&reg, "c1"), vec!["0\r\n"]);
    reg.advance_time_ms(ATTACH_STREAM_COALESCE_MS);
    assert_eq!(
        sent_chunks_for(&reg, "c1"),
        vec!["0\r\n".to_string(), lines[1..].concat()]
    );

    let chunk = "x".repeat(1000);
    for _ in 0..100 {
        reg.on_core_data("p", 1, &chunk, true);
    }
    reg.advance_time_ms(ATTACH_STREAM_COALESCE_MS);
    let all = sent_chunks_for(&reg, "c1");
    let burst = &all[2..];
    assert_eq!(burst.concat(), chunk.repeat(100));
    assert!(burst.len() <= 4);
    assert!(burst.iter().map(String::len).max().unwrap() <= ATTACH_FRAME_BYTES);

    reg.advance_time_ms(ATTACH_STREAM_COALESCE_MS);
    reg.on_core_data("p", 1, "typed", true);
    assert_eq!(
        sent_chunks_for(&reg, "c1").last().map(String::as_str),
        Some("typed")
    );
    reg.on_core_data("p", 1, " echo", true);
    assert_eq!(
        sent_chunks_for(&reg, "c1").last().map(String::as_str),
        Some("typed")
    );
    reg.advance_time_ms(ATTACH_STREAM_COALESCE_MS - 1);
    assert_eq!(
        sent_chunks_for(&reg, "c1").last().map(String::as_str),
        Some("typed")
    );
    reg.advance_time_ms(1);
    assert_eq!(
        sent_chunks_for(&reg, "c1").last().map(String::as_str),
        Some(" echo")
    );
}

// ===========================================================================
// 47. passes gathered core output on before a newcomer's replay and before the pane ends
// ===========================================================================
#[test]
fn test_26_passes_gathered_core_output_before_newcomer_and_pane_end() {
    let probe = MockProbe {
        core_runtime: true,
        ..Default::default()
    };
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        probe,
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.add_client(ClientState::new("peer", false));

    let mut req = attach_req("p");
    req.keep_size = true;
    reg.handle_attach("c1", &req).unwrap();
    reg.on_core_data("p", 1, "screen", true);
    reg.advance_time_ms(ATTACH_BATCH_MAX_MS);

    reg.on_core_data("p", 1, "first", true);
    reg.on_core_data("p", 1, " gathered", true);
    reg.handle_attach("peer", &req).unwrap();

    let c1_chunks = sent_chunks_for(&reg, "c1");
    assert_eq!(&c1_chunks[c1_chunks.len() - 2..], &["first", " gathered"]);
    let peer_chunks = sent_chunks_for(&reg, "peer");
    assert_eq!(peer_chunks.len(), 1);
    assert!(peer_chunks[0].ends_with("first gathered"));

    reg.on_core_data("p", 1, "last", true);
    reg.on_core_data("p", 1, " words", true);
    reg.probe.default_snapshot.panes.clear();
    reg.on_pty_exit("p", 1, Some(0));

    let tail: Vec<_> = reg.clients["c1"]
        .sent_frames
        .iter()
        .filter(|f| {
            matches!(
                f,
                ServerMessage::PtyData { .. } | ServerMessage::PtyExit { .. }
            )
        })
        .collect();
    assert!(matches!(
        &tail[tail.len() - 2],
        ServerMessage::PtyData { data, .. } if data == "last words"
    ));
    assert!(matches!(
        &tail[tail.len() - 1],
        ServerMessage::PtyExit { .. }
    ));
}

// ===========================================================================
// 48. splits control-heavy core batches below the legacy relay limit without losing a UTF-8 character
// ===========================================================================
#[test]
fn test_27_splits_control_heavy_core_batches_safely_on_utf8() {
    let mut batch = AttachBatch::new();
    let before_emoji = ATTACH_FRAME_BYTES - CLEAR_HISTORY.len() - 1;
    let mut history = String::from(CLEAR_HISTORY);
    history.push_str(&"\x1b".repeat(before_emoji));
    history.push('🍏');
    history.push_str(&"\0".repeat(OUTPUT_HIGH_BYTES));

    let mut frames = Vec::new();
    let bytes = history.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let mut end = (at + 16 * 1024).min(bytes.len());
        while end > at && !history.is_char_boundary(end) {
            end -= 1;
        }
        let (f, _) = batch.push(&history[at..end]);
        frames.extend(f);
        at = end;
    }
    let (f, _) = batch.end();
    frames.extend(f);

    assert!(frames.iter().map(String::len).max().unwrap() <= ATTACH_FRAME_BYTES);
    assert_eq!(frames.concat(), history);
}

// ===========================================================================
// 49. lets a healthy shared viewer drain an ANSI-heavy core batch before the pause limit
// ===========================================================================
#[test]
fn test_28_healthy_shared_viewer_drains_ansi_heavy_core_batch() {
    let mut batch = AttachBatch::new();
    let line = "\x1b[31mtexttext\r\n";
    let repeated = line.repeat(OUTPUT_HIGH_BYTES.div_ceil(line.len()));
    let history = &repeated[..OUTPUT_HIGH_BYTES];

    let mut frames = Vec::new();
    let mut at = 0;
    while at < history.len() {
        let end = (at + 16 * 1024).min(history.len());
        let (f, _) = batch.push(&history[at..end]);
        frames.extend(f);
        at = end;
    }
    let (f, _) = batch.end();
    frames.extend(f);

    let mut window = OutputWindow::new("s1", None);
    let acks: Vec<(usize, usize)> = frames
        .iter()
        .map(|data| {
            let w = wire_bytes(data);
            let off = window.write(data.len(), w);
            (off, w)
        })
        .collect();
    assert_eq!(window.check(0, 0, 0, false), OutputVerdict::Pause);

    let mut crossed = 0usize;
    let mut elapsed = 0u64;
    for (offset, wire) in acks {
        crossed += wire;
        let next = crossing_ms(crossed);
        if next >= OUTPUT_PAUSE_MAX_MS {
            break;
        }
        elapsed = next;
        assert!(window.acknowledge("s1", offset as i64));
    }
    let _ = elapsed;
    assert_eq!(
        window.check(0, OUTPUT_PAUSE_MAX_MS, 0, false),
        OutputVerdict::Flow
    );
}

// ===========================================================================
// 50-51. cancels held core output timers on last-viewer detach/disconnect
// ===========================================================================
#[test]
fn test_29_cancels_held_core_output_timers_on_last_viewer_leave() {
    for action in ["detach", "disconnect"] {
        let probe = MockProbe {
            core_runtime: true,
            ..Default::default()
        };
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            probe,
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("c1", false));
        let mut req = attach_req("p");
        req.keep_size = true;
        reg.handle_attach("c1", &req).unwrap();
        reg.on_core_data("p", 1, "held", true);
        assert_eq!(reg.timer_count(), 1);

        if action == "detach" {
            reg.handle_detach("c1", "p").unwrap();
        } else {
            reg.detach_claimed("c1");
        }
        assert_eq!(reg.timer_count(), 0);
    }
}

// ===========================================================================
// 52. passes on a herdr-core attach's first output at its deadline when hc never marks paint end
// ===========================================================================
#[test]
fn test_30_passes_core_first_output_at_deadline_without_paint_end() {
    let probe = MockProbe {
        core_runtime: true,
        ..Default::default()
    };
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        probe,
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    reg.clients["c1"].sent_frames.clear();

    let interval = 10;
    let mut at = 0;
    while at < ATTACH_BATCH_MAX_MS {
        reg.on_core_data("p", 1, "line\r\n", true);
        reg.advance_time_ms(interval.min(ATTACH_BATCH_MAX_MS - 1 - at));
        at += interval;
    }
    assert!(sent_chunks_for(&reg, "c1").is_empty());
    reg.advance_time_ms(1);
    assert_eq!(
        sent_chunks_for(&reg, "c1"),
        vec!["line\r\n".repeat((ATTACH_BATCH_MAX_MS / interval) as usize)]
    );
    reg.on_core_data("p", 1, "next", true);
    assert_eq!(
        sent_chunks_for(&reg, "c1").last().map(String::as_str),
        Some("next")
    );
}

// ===========================================================================
// 53. passes on a herdr-core attach's held output before pty-exit when the pane is gone
// ===========================================================================
#[test]
fn test_31_passes_core_held_output_before_pty_exit_when_pane_gone() {
    let probe = MockProbe {
        core_runtime: true,
        ..Default::default()
    };
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        probe,
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    reg.clients["c1"].sent_frames.clear();

    reg.on_core_data("p", 1, "last words", true);
    reg.probe.default_snapshot.panes.clear();
    reg.on_pty_exit("p", 1, Some(0));

    let types: Vec<&str> = reg.clients["c1"]
        .sent_frames
        .iter()
        .filter_map(|f| match f {
            ServerMessage::PtyData { .. } => Some("pty-data"),
            ServerMessage::PtyExit { .. } => Some("pty-exit"),
            _ => None,
        })
        .collect();
    assert_eq!(types, vec!["pty-data", "pty-exit"]);
    assert!(sent_chunks_for(&reg, "c1")[0].ends_with("last words"));
}

// ===========================================================================
// 54. attaches with herdr's own command when core runtime was not started
// ===========================================================================
#[test]
fn test_32_attaches_with_herdr_when_core_runtime_not_started() {
    let probe = MockProbe {
        core_runtime: false,
        ..Default::default()
    };
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        probe,
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    assert!(reg.runner.core_spawns.is_empty());
    assert_eq!(
        reg.runner.pty_spawns[0].args,
        vec!["terminal", "attach", "term_0"]
    );
}

// ===========================================================================
// 55-57. keeps a resized attach held until herdr draws the current grid (3 orderings)
// ===========================================================================
#[test]
fn test_33_keeps_resized_attach_held_until_current_grid_drawn() {
    for ordering in [
        "a resize back to the start size",
        "a redraw later than the hold",
        "a screen queued from before a round trip",
    ] {
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            MockProbe::default(),
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("c1", false));
        reg.handle_attach("c1", &attach_req("p")).unwrap();
        reg.handle_resize(
            "c1",
            &ResizeRequest {
                pane_id: "p".into(),
                cols: 91.0,
                rows: 27.0,
            },
        )
        .unwrap();

        let current = if ordering == "a screen queued from before a round trip" {
            reg.handle_resize(
                "c1",
                &ResizeRequest {
                    pane_id: "p".into(),
                    cols: 80.0,
                    rows: 24.0,
                },
            )
            .unwrap();
            let combined = format!(
                "{}{}",
                herdr_screen(80, 24, "old", true),
                herdr_screen(91, 27, "between", false).replace("\x1b[1;8H", "\x1b[2;1H")
            );
            reg.on_pty_data("p", 1, &combined);
            assert!(!has_input_ready(&reg, "c1"));
            herdr_screen(80, 24, "current", false)
        } else {
            reg.on_pty_data("p", 1, &herdr_screen(80, 24, "old", true));
            assert!(!has_input_ready(&reg, "c1"));
            if ordering == "a resize back to the start size" {
                reg.handle_resize(
                    "c1",
                    &ResizeRequest {
                        pane_id: "p".into(),
                        cols: 80.0,
                        rows: 24.0,
                    },
                )
                .unwrap();
                reg.on_pty_data("p", 1, &herdr_screen(91, 27, "between", false));
                assert!(!has_input_ready(&reg, "c1"));
                herdr_screen(80, 24, "current", false)
            } else {
                reg.advance_time_ms(ATTACH_HOLD_MS);
                assert!(!has_input_ready(&reg, "c1"));
                assert_eq!(painted_for(&reg, "c1"), "");
                herdr_screen(91, 27, "current", false)
            }
        };

        let sync_end_pos = current.find("\x1b[?2026l").unwrap() + "\x1b[?2026l".len();
        let mut at = 0;
        while at < current.len() {
            assert!(!has_input_ready(&reg, "c1"), "ordering={ordering} at={at}");
            let end = (at + 5).min(current.len());
            reg.on_pty_data("p", 1, &current[at..end]);
            if end >= sync_end_pos {
                break;
            }
            at = end;
        }
        assert!(has_input_ready(&reg, "c1"));
        let next_pos = sync_end_pos.div_ceil(5) * 5;
        if next_pos < current.len() {
            reg.on_pty_data("p", 1, &current[next_pos..]);
        }
        reg.advance_time_ms(ATTACH_HOLD_MS);
        assert!(painted_for(&reg, "c1").ends_with(&current));
    }
}

// ===========================================================================
// 58. lets a resized attach go when herdr never draws its current grid
// ===========================================================================
#[test]
fn test_34_lets_resized_attach_go_when_redraw_never_arrives() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    reg.handle_resize(
        "c1",
        &ResizeRequest {
            pane_id: "p".into(),
            cols: 91.0,
            rows: 27.0,
        },
    )
    .unwrap();
    reg.on_pty_data("p", 1, &herdr_screen(80, 24, "old", true));
    reg.advance_time_ms(ATTACH_RESIZE_REDRAW_MS - 1);
    assert!(!has_input_ready(&reg, "c1"));
    reg.advance_time_ms(1);
    assert!(has_input_ready(&reg, "c1"));
}

// ===========================================================================
// 59-60. lets a resized attach go before a busy pane's held output is too much for one frame
// ===========================================================================
#[test]
fn test_35_lets_resized_attach_go_when_held_output_exceeds_max_bytes() {
    for late in [false, true] {
        let mut reg = make_registry(
            TerminalRegistryConfig::default(),
            MockProbe::default(),
            MockRunner::default(),
        );
        reg.add_client(ClientState::new("c1", false));
        let mut req = attach_req("p");
        req.flow_control = Some("ack".into());
        reg.handle_attach("c1", &req).unwrap();
        reg.handle_resize(
            "c1",
            &ResizeRequest {
                pane_id: "p".into(),
                cols: 91.0,
                rows: 27.0,
            },
        )
        .unwrap();
        reg.on_pty_data("p", 1, &herdr_screen(80, 24, "old", true));
        if late {
            reg.advance_time_ms(ATTACH_HOLD_MS);
        }
        let stale = herdr_screen(80, 24, "busy", false);
        for _ in 0..600 {
            if has_input_ready(&reg, "c1") {
                break;
            }
            reg.on_pty_data("p", 1, &stale);
        }
        assert!(has_input_ready(&reg, "c1"));
        // Acknowledge output so flow window stays healthy
        let stream_id = reg.clients["c1"].output["p"].id.clone();
        let sent = reg.clients["c1"].output["p"].sent as i64;
        reg.handle_pty_ack(
            "c1",
            &PtyAckRequest {
                pane_id: "p".into(),
                stream_id,
                offset: sent,
            },
        )
        .unwrap();
        reg.on_pty_data("p", 1, &herdr_screen(91, 27, "current", false));
        assert!(reg.callbacks.ended_clients.is_empty());
        assert!(painted_for(&reg, "c1").contains("current"));
    }
}

// ===========================================================================
// 61. settles on the redraw when a diff of the top row follows it in the same read (#2289 review)
// ===========================================================================
#[test]
fn test_36_settles_on_redraw_followed_by_top_row_diff_in_same_read() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    reg.handle_resize(
        "c1",
        &ResizeRequest {
            pane_id: "p".into(),
            cols: 91.0,
            rows: 27.0,
        },
    )
    .unwrap();
    reg.on_pty_data("p", 1, &herdr_screen(80, 24, "old", true));
    let combined = format!(
        "{}\x1b[?2026h\x1b[1;1H{}\x1b[?2026l",
        herdr_screen(91, 27, "current", false),
        "x".repeat(91)
    );
    reg.on_pty_data("p", 1, &combined);
    assert!(has_input_ready(&reg, "c1"));
}

// ===========================================================================
// 62. marks a newcomer recovering after a ready stream ends and clears it when the next attach takes
// ===========================================================================
#[test]
fn test_37_marks_newcomer_recovering_and_clears_when_next_attach_takes() {
    let mut probe = MockProbe::default();
    probe.snapshots.push_back(Ok(SessionSnapshot {
        panes: vec![HerdrPane {
            pane_id: "p".into(),
            terminal_id: Some("old".into()),
            restore_error: None,
            grid: None,
            cwd: None,
            title: None,
            engine: None,
            focused: false,
        }],
        layouts: vec![],
    }));
    // Transient lookup failure keeps attachment recovering until next lookup succeeds
    probe.snapshots.push_back(Err(TerminalError::CommandFailed {
        code: "server_unavailable".into(),
        message: "restarting".into(),
    }));
    probe.snapshots.push_back(Ok(SessionSnapshot {
        panes: vec![HerdrPane {
            pane_id: "p".into(),
            terminal_id: Some("new".into()),
            restore_error: None,
            grid: None,
            cwd: None,
            title: None,
            engine: None,
            focused: false,
        }],
        layouts: vec![],
    }));
    let cfg = TerminalRegistryConfig {
        hold_for: 0,
        held_retry: 0,
        retry_for: 0,
        relookup_for: 5_000,
        ..Default::default()
    };
    let mut reg = make_registry(cfg, probe, MockRunner::default());
    for cid in ["owner", "recovering", "recovered"] {
        reg.add_client(ClientState::new(cid, false));
    }
    let mut req = attach_req("p");
    req.keep_size = true;

    reg.handle_attach("owner", &req).unwrap();
    reg.on_pty_data("p", 1, "retained screen");
    assert!(has_input_ready(&reg, "owner"));

    reg.on_pty_exit("p", 1, Some(0));
    reg.handle_attach("recovering", &req).unwrap();
    let rec_frames: Vec<_> = reg.clients["recovering"]
        .sent_frames
        .iter()
        .filter(|f| {
            matches!(
                f,
                ServerMessage::OutputRecovering { .. }
                    | ServerMessage::PtyData { .. }
                    | ServerMessage::InputReady { .. }
            )
        })
        .cloned()
        .collect();
    assert_eq!(
        rec_frames,
        vec![
            ServerMessage::OutputRecovering {
                pane_id: "p".into()
            },
            ServerMessage::PtyData {
                pane_id: "p".into(),
                data: "retained screen".into(),
                zstd: None,
                flow: None,
                replay: Some(true),
            },
        ]
    );

    // Advance time to trigger relookup -> spawns session 2 with terminal "new".
    reg.advance_time_ms(100);
    assert_eq!(
        reg.runner.pty_spawns.last().unwrap().args,
        vec!["terminal", "attach", "new"]
    );
    reg.on_pty_data("p", 2, "current screen");

    reg.handle_attach("recovered", &req).unwrap();
    let ok_frames: Vec<_> = reg.clients["recovered"]
        .sent_frames
        .iter()
        .filter(|f| {
            matches!(
                f,
                ServerMessage::OutputRecovering { .. }
                    | ServerMessage::PtyData { .. }
                    | ServerMessage::InputReady { .. }
            )
        })
        .cloned()
        .collect();
    assert_eq!(
        ok_frames,
        vec![
            ServerMessage::PtyData {
                pane_id: "p".into(),
                data: "retained screencurrent screen".into(),
                zstd: None,
                flow: None,
                replay: Some(true),
            },
            ServerMessage::InputReady {
                pane_id: "p".into(),
                ready: None,
            },
        ]
    );
}

// ===========================================================================
// 63. makes the new ID's first attach wait for the old ID's process across moves (#1503)
// ===========================================================================
#[test]
fn test_38_pane_moved_transfers_retiring_wait_across_moves() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));

    let mut att = PaneAttachment::new(
        1,
        "A".into(),
        "tA".into(),
        None,
        AttachmentKind::Pty,
        80,
        24,
    );
    att.ready = true;
    att.attempt = Some(ovis_core_terminals::terminal_process::PtyAttemptState::new(
        42, false, None, 0, 80, 24,
    ));
    reg.insert_attachment(att);
    reg.handle_attach("c1", &attach_req("A")).unwrap();

    reg.pane_moved("A", "B");
    assert!(reg.is_retiring("B"));
    assert!(
        reg.runner
            .commands
            .iter()
            .any(|(sid, c)| *sid == 42 && *c == SessionCommand::Kill)
    );
    assert!(
        reg.clients["c1"]
            .sent_frames
            .contains(&ServerMessage::PtyExit {
                pane_id: "A".into(),
                code: None
            })
    );
    assert!(!reg.clients["c1"].attached.contains_key("A"));

    reg.pane_moved("B", "C");
    assert!(reg.is_retiring("B"));
    assert!(reg.is_retiring("C"));

    reg.on_session_exited(42);
    assert!(!reg.is_retiring("B"));
    assert!(!reg.is_retiring("C"));
}

// Extra sanity test for conversation-watch & release-size frame handlers
#[test]
fn test_39_conversation_watch_limits_and_release_size_handoff() {
    let mut reg = make_registry(
        TerminalRegistryConfig::default(),
        MockProbe::default(),
        MockRunner::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.add_client(ClientState::new("c2", false));

    // Blank pane_id rejected with typed error
    let err = reg
        .handle_conversation_watch(
            "c1",
            &ConversationWatchRequest {
                pane_id: "  \u{00A0} ".into(),
                enabled: true,
                detached: Some(true),
            },
        )
        .unwrap_err();
    assert!(matches!(
        err,
        TerminalError::InvalidConversationWatch { .. }
    ));

    // Detached watch limit (32)
    for i in 0..32 {
        reg.handle_conversation_watch(
            "c1",
            &ConversationWatchRequest {
                pane_id: format!("p{i}"),
                enabled: true,
                detached: Some(true),
            },
        )
        .unwrap();
    }
    let err = reg
        .handle_conversation_watch(
            "c1",
            &ConversationWatchRequest {
                pane_id: "p32".into(),
                enabled: true,
                detached: Some(true),
            },
        )
        .unwrap_err();
    assert!(matches!(
        err,
        TerminalError::TooManyConversationWatches { limit: 32, .. }
    ));

    // Release-size hands off driver to previous interactive client
    reg.handle_attach("c1", &attach_req("p")).unwrap();
    let mut req2 = attach_req("p");
    req2.cols = 100.0;
    req2.rows = 30.0;
    reg.handle_attach("c2", &req2).unwrap();
    assert_eq!(reg.attachments["p"].cols, 100);
    assert_eq!(reg.attachments["p"].driver.as_deref(), Some("c2"));

    reg.handle_release_size("c2", "p").unwrap();
    assert_eq!(reg.attachments["p"].cols, 80);
    assert_eq!(reg.attachments["p"].driver.as_deref(), Some("c1"));
}
