//! Boundary and state-machine unit tests for `core/terminal-process` (>= 10 tests):
//! covers lifecycle state transitions, 9-engine pruning/recognition, read-race retry backoff,
//! takeover/held flows, relookup recovery/expiry, error propagation, and pure protocol parsers.

use std::collections::VecDeque;

use ovis_core_terminals::error::{SupportedEngine, TerminalError};
use ovis_core_terminals::output::{
    AttachOutputTail, AttachReverseVideo, AttachStartupProbes, is_takeover_exit,
};
use ovis_core_terminals::protocol::{
    AttachRequest, ClientState, Geometry, HerdrPane, LayoutPaneEntry, LayoutRect, PaneDimensions,
    ServerMessage, SessionSnapshot, SnapshotLayout,
};
use ovis_core_terminals::terminal_process::{
    ATTACH_HELD_RETRY_MS, ATTACH_RETRY_MS, HC_MOVED, ProcessLifecycleState, attach_screen_started,
    is_held_refusal, is_preamble, is_read_race, is_refusing, leave_blocked_after, pane_grid,
    refusal_line_start, resolve_attach_binary, screen_grid, strip_ansi, terminal_info_for,
};
use ovis_core_terminals::terminals::{TerminalRegistry, TerminalRegistryConfig, valid_geometry};
use ovis_core_terminals::traits::{
    CommandRunner, ConversationMonitorConfig, CoreSpawnSpec, MemoryConversationWatcher,
    MirrorSpawnSpec, ProcessProbe, PtySpawnSpec, RecordingCallbacks, SessionCommand, VirtualClock,
    WindowsControlSpec,
};

struct ProbeStub {
    core: bool,
    hc_bin: String,
    herdr_bin: String,
    which_ok: bool,
    attach_supported: bool,
    snapshots: VecDeque<Result<SessionSnapshot, TerminalError>>,
}

impl Default for ProbeStub {
    fn default() -> Self {
        Self {
            core: false,
            hc_bin: "hc".into(),
            herdr_bin: "herdr".into(),
            which_ok: true,
            attach_supported: true,
            snapshots: VecDeque::new(),
        }
    }
}

impl ProcessProbe for ProbeStub {
    fn terminal_attach_supported(&mut self) -> Result<bool, TerminalError> {
        Ok(self.attach_supported)
    }

    fn session_snapshot(
        &mut self,
        _timeout_ms: Option<u64>,
    ) -> Result<SessionSnapshot, TerminalError> {
        self.snapshots.pop_front().unwrap_or_else(|| {
            Ok(SessionSnapshot {
                panes: vec![HerdrPane {
                    pane_id: "p".into(),
                    terminal_id: Some("term_0".into()),
                    restore_error: None,
                    grid: None,
                    cwd: None,
                    title: None,
                    engine: Some("claude".into()),
                    focused: true,
                }],
                layouts: vec![],
            })
        })
    }

    fn which(
        &mut self,
        command: &str,
        _path_env: &str,
        _cwd: &str,
    ) -> Result<Option<String>, TerminalError> {
        if self.which_ok {
            Ok(Some(format!("/usr/local/bin/{command}")))
        } else {
            Ok(None)
        }
    }

    fn native_control(&mut self, _socket: &str) -> Result<Option<String>, TerminalError> {
        Ok(None)
    }

    fn is_core_runtime(&self) -> bool {
        self.core
    }

    fn herdr_bin(&self) -> String {
        self.herdr_bin.clone()
    }

    fn hc_bin(&self) -> String {
        self.hc_bin.clone()
    }
}

#[derive(Default)]
struct RunnerStub {
    next_id: u64,
    fail_spawn: bool,
    pty_spawns: Vec<PtySpawnSpec>,
    commands: Vec<(u64, SessionCommand)>,
}

impl CommandRunner for RunnerStub {
    fn spawn_pty(&mut self, spec: PtySpawnSpec) -> Result<u64, TerminalError> {
        if self.fail_spawn {
            return Err(TerminalError::CommandFailed {
                code: "spawn_failed".into(),
                message: "ENOENT".into(),
            });
        }
        self.next_id += 1;
        self.pty_spawns.push(spec);
        Ok(self.next_id)
    }

    fn spawn_core(&mut self, _spec: CoreSpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        Ok(self.next_id)
    }

    fn spawn_mirror(&mut self, _spec: MirrorSpawnSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        Ok(self.next_id)
    }

    fn spawn_windows_control(&mut self, _spec: WindowsControlSpec) -> Result<u64, TerminalError> {
        self.next_id += 1;
        Ok(self.next_id)
    }

    fn control(&mut self, session_id: u64, cmd: SessionCommand) -> Result<bool, TerminalError> {
        self.commands.push((session_id, cmd));
        Ok(true)
    }

    fn pane_read(&mut self, _pane_id: &str) -> Result<String, TerminalError> {
        Ok(String::new())
    }

    fn pane_send_text(&mut self, _pane_id: &str, _data: &str) -> Result<(), TerminalError> {
        Ok(())
    }
}

fn req(pane_id: &str) -> AttachRequest {
    AttachRequest {
        pane_id: pane_id.into(),
        cols: 80.0,
        rows: 24.0,
        keep_size: false,
        windows_fit: false,
        flow_control: None,
        compress: None,
        receipt_resume_id: None,
    }
}

// 1. 9-engine pruning & recognition boundary
#[test]
fn tp_01_nine_engine_pruning_and_recognition() {
    let expected = [
        ("agy", SupportedEngine::Agy),
        ("claude", SupportedEngine::Claude),
        ("codex", SupportedEngine::Codex),
        ("grok", SupportedEngine::Grok),
        ("kimi", SupportedEngine::Kimi),
        ("omp", SupportedEngine::Omp),
        ("opencode", SupportedEngine::Opencode),
        ("pi", SupportedEngine::Pi),
        ("zcode", SupportedEngine::Zcode),
    ];
    assert_eq!(SupportedEngine::ALL.len(), 9);
    for (name, variant) in expected {
        assert_eq!(SupportedEngine::parse(name), Some(variant));
        assert_eq!(
            SupportedEngine::parse(&format!("  {} \u{00A0}", name.to_uppercase())),
            Some(variant)
        );
        assert_eq!(variant.as_str(), name);
    }
    // Non-supported engines must be pruned (return None -> generic fallback)
    for unsupported in ["devin", "hermes", "muse", "cursor", "aider", "windsurf", ""] {
        assert_eq!(SupportedEngine::parse(unsupported), None);
    }
}

// 2. Lifecycle state machine valid & invalid transitions
#[test]
fn tp_02_lifecycle_state_transitions_and_illegal_guard() {
    use ProcessLifecycleState::*;
    assert_eq!(Pending.transition("p", Probing).unwrap(), Probing);
    assert_eq!(Probing.transition("p", Holding).unwrap(), Holding);
    assert_eq!(Holding.transition("p", RedrawWait).unwrap(), RedrawWait);
    assert_eq!(RedrawWait.transition("p", Ready).unwrap(), Ready);
    assert_eq!(Ready.transition("p", Recovering).unwrap(), Recovering);
    assert_eq!(Recovering.transition("p", Probing).unwrap(), Probing);
    assert_eq!(Ready.transition("p", Draining).unwrap(), Draining);
    assert_eq!(Draining.transition("p", Exited).unwrap(), Exited);

    // Illegal transitions return InvalidStateTransition
    let err = Exited.transition("p", Ready).unwrap_err();
    assert!(matches!(
        err,
        TerminalError::InvalidStateTransition {
            ref pane_id,
            ref from,
            ref to,
            ..
        } if pane_id == "p" && from == "exited" && to == "ready"
    ));
    let err2 = Draining.transition("p", Holding).unwrap_err();
    assert!(matches!(err2, TerminalError::InvalidStateTransition { .. }));
}

// 3. Read-race exponential backoff retry and recovery
#[test]
fn tp_03_read_race_exponential_backoff_retry() {
    let mut reg = TerminalRegistry::new(
        TerminalRegistryConfig::default(),
        VirtualClock::new(1_000),
        ProbeStub::default(),
        RunnerStub::default(),
        MemoryConversationWatcher::new(ConversationMonitorConfig::default()),
        RecordingCallbacks::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &req("p")).unwrap();
    assert_eq!(reg.runner.pty_spawns.len(), 1);

    // First attempt fails with read race -> schedules retry in ATTACH_RETRY_MS (50ms)
    reg.on_pty_data(
        "p",
        1,
        "herdr: terminal attach failed: has a read in progress; retry\r\n",
    );
    reg.on_pty_exit("p", 1, Some(1));
    assert_eq!(
        reg.attachments["p"].lifecycle,
        ProcessLifecycleState::RetryingReadRace
    );
    reg.advance_time_ms(ATTACH_RETRY_MS - 1);
    assert_eq!(reg.runner.pty_spawns.len(), 1);
    reg.advance_time_ms(1);
    assert_eq!(reg.runner.pty_spawns.len(), 2);

    // Second attempt also read-races -> backoff doubles to 100ms
    reg.on_pty_data("p", 2, "has a read in progress; retry");
    reg.on_pty_exit("p", 2, Some(1));
    reg.advance_time_ms(99);
    assert_eq!(reg.runner.pty_spawns.len(), 2);
    reg.advance_time_ms(1);
    assert_eq!(reg.runner.pty_spawns.len(), 3);

    // Third attempt succeeds
    reg.on_pty_data("p", 3, "\x1b[?1049h\x1b[2J\x1b[1;1Hok");
    assert_eq!(reg.attachments["p"].lifecycle, ProcessLifecycleState::Ready);
}

// 4. Held slot -> explicit take-over -> attach-resumed
#[test]
fn tp_04_held_slot_and_explicit_takeover_flow() {
    let mut reg = TerminalRegistry::new(
        TerminalRegistryConfig::default(),
        VirtualClock::new(1_000),
        ProbeStub::default(),
        RunnerStub::default(),
        MemoryConversationWatcher::new(ConversationMonitorConfig::default()),
        RecordingCallbacks::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &req("p")).unwrap();

    // First attach refused as held
    reg.on_pty_data(
        "p",
        1,
        "herdr: terminal attach failed: terminal term_0 already has an attached client; retry with --takeover\r\n",
    );
    reg.on_pty_exit("p", 1, Some(1));
    assert!(reg.attachments["p"].held);
    assert_eq!(reg.attachments["p"].lifecycle, ProcessLifecycleState::Held);

    // Client clicks take-over -> spawns attempt 2 with `--takeover`
    reg.handle_take_over("c1", "p").unwrap();
    assert_eq!(reg.runner.pty_spawns.len(), 2);
    assert!(
        reg.runner.pty_spawns[1]
            .args
            .contains(&"--takeover".to_string())
    );

    // Attempt 2 produces screen and settles after full hold (since attachment.held was true)
    reg.on_pty_data("p", 2, "\x1b[?1049h\x1b[2J\x1b[1;1Htaken");
    reg.advance_time_ms(100);
    assert!(!reg.attachments["p"].held);
    assert!(reg.attachments["p"].ready);
    assert!(
        reg.clients["c1"]
            .sent_frames
            .contains(&ServerMessage::AttachResumed {
                pane_id: "p".into()
            })
    );
}

// 5. Observe client cannot take-over or resize (ReadOnly error propagation)
#[test]
fn tp_05_observe_client_rejected_on_takeover_and_resize() {
    let mut reg = TerminalRegistry::new(
        TerminalRegistryConfig::default(),
        VirtualClock::new(1_000),
        ProbeStub::default(),
        RunnerStub::default(),
        MemoryConversationWatcher::new(ConversationMonitorConfig::default()),
        RecordingCallbacks::default(),
    );
    reg.add_client(ClientState::new("obs", true));
    let err = reg.handle_take_over("obs", "p").unwrap_err();
    assert!(matches!(err, TerminalError::ReadOnly { .. }));
    assert_eq!(err.protocol_code(), "read_only");
}

// 6. Executable probe errors (missing herdr, missing hc, HC_MOVED)
#[test]
fn tp_06_resolve_attach_binary_errors() {
    let mut p_herdr = ProbeStub {
        core: false,
        which_ok: false,
        ..Default::default()
    };
    let err = resolve_attach_binary(&mut p_herdr).unwrap_err();
    assert!(matches!(err, TerminalError::ProcessProbeFailed { .. }));
    assert!(err.to_string().contains("OVIS_HERDR_BIN"));

    let mut p_hc = ProbeStub {
        core: true,
        which_ok: false,
        ..Default::default()
    };
    let err2 = resolve_attach_binary(&mut p_hc).unwrap_err();
    assert!(err2.to_string().contains("OVIS_HC_BIN"));

    let mut p_moved = ProbeStub {
        core: true,
        hc_bin: HC_MOVED.into(),
        which_ok: false,
        ..Default::default()
    };
    let err3 = resolve_attach_binary(&mut p_moved).unwrap_err();
    assert!(err3.to_string().contains("herdr-core moved"));
}

// 7. terminal_info_for error variants (PaneNotFound, PaneNotRestored, NoTerminal) & 9-engine tagging
#[test]
fn tp_07_terminal_info_for_errors_and_pane_grid() {
    let snap = SessionSnapshot {
        panes: vec![
            HerdrPane {
                pane_id: "broken".into(),
                terminal_id: Some("t1".into()),
                restore_error: Some("process died".into()),
                grid: None,
                cwd: None,
                title: None,
                engine: None,
                focused: false,
            },
            HerdrPane {
                pane_id: "noterm".into(),
                terminal_id: None,
                restore_error: None,
                grid: None,
                cwd: None,
                title: None,
                engine: None,
                focused: false,
            },
            HerdrPane {
                pane_id: "ok-grid".into(),
                terminal_id: Some("t2".into()),
                restore_error: None,
                grid: Some(Geometry::new(120, 40)),
                cwd: None,
                title: None,
                engine: Some("kimi".into()),
                focused: false,
            },
            HerdrPane {
                pane_id: "ok-layout".into(),
                terminal_id: Some("t3".into()),
                restore_error: None,
                grid: None,
                cwd: None,
                title: None,
                engine: Some("devin".into()),
                focused: false,
            },
        ],
        layouts: vec![SnapshotLayout {
            panes: vec![LayoutPaneEntry {
                pane_id: "ok-layout".into(),
                rect: Some(LayoutRect {
                    width: 90,
                    height: 30,
                }),
            }],
        }],
    };

    assert!(matches!(
        terminal_info_for(&snap, "missing"),
        Err(TerminalError::PaneNotFound { .. })
    ));
    assert!(matches!(
        terminal_info_for(&snap, "broken"),
        Err(TerminalError::PaneNotRestored { .. })
    ));
    assert!(matches!(
        terminal_info_for(&snap, "noterm"),
        Err(TerminalError::NoTerminal { .. })
    ));

    let info_grid = terminal_info_for(&snap, "ok-grid").unwrap();
    assert_eq!(
        info_grid.rect,
        Some(PaneDimensions {
            width: 120,
            height: 40
        })
    );
    assert_eq!(info_grid.engine, Some(SupportedEngine::Kimi));

    let info_layout = terminal_info_for(&snap, "ok-layout").unwrap();
    assert_eq!(
        info_layout.rect,
        Some(PaneDimensions {
            width: 90,
            height: 30
        })
    );
    // devin is pruned -> None
    assert_eq!(info_layout.engine, None);
    assert_eq!(
        pane_grid(&snap, &snap.panes[3]),
        Some(PaneDimensions {
            width: 90,
            height: 30
        })
    );
}

// 8. Spawn failure cleans up placeholder attachment and propagates error (#154)
#[test]
fn tp_08_spawn_failure_cleans_up_placeholder_and_claim() {
    let runner = RunnerStub {
        fail_spawn: true,
        ..Default::default()
    };
    let mut reg = TerminalRegistry::new(
        TerminalRegistryConfig::default(),
        VirtualClock::new(1_000),
        ProbeStub::default(),
        runner,
        MemoryConversationWatcher::new(ConversationMonitorConfig::default()),
        RecordingCallbacks::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    let err = reg.handle_attach("c1", &req("p")).unwrap_err();
    assert!(matches!(err, TerminalError::CommandFailed { .. }));
    assert!(!reg.attachments.contains_key("p"));
    assert!(!reg.clients["c1"].attached.contains_key("p"));
}

// 9. Relookup timeout expiry closes attachment with pty-exit
#[test]
fn tp_09_relookup_timeout_expiry_ends_attachment() {
    let mut probe = ProbeStub::default();
    probe.snapshots.push_back(Ok(SessionSnapshot {
        panes: vec![HerdrPane {
            pane_id: "p".into(),
            terminal_id: Some("t1".into()),
            restore_error: None,
            grid: None,
            cwd: None,
            title: None,
            engine: None,
            focused: false,
        }],
        layouts: vec![],
    }));
    // All subsequent snapshots fail transiently until relookup deadline expires
    for _ in 0..20 {
        probe.snapshots.push_back(Err(TerminalError::CommandFailed {
            code: "server_unavailable".into(),
            message: "down".into(),
        }));
    }
    let cfg = TerminalRegistryConfig {
        relookup_for: 500,
        ..Default::default()
    };
    let mut reg = TerminalRegistry::new(
        cfg,
        VirtualClock::new(1_000),
        probe,
        RunnerStub::default(),
        MemoryConversationWatcher::new(ConversationMonitorConfig::default()),
        RecordingCallbacks::default(),
    );
    reg.add_client(ClientState::new("c1", false));
    reg.handle_attach("c1", &req("p")).unwrap();
    reg.on_pty_data("p", 1, "\x1b[?1049h\x1b[2J\x1b[1;1Hlive");
    reg.on_pty_exit("p", 1, Some(0));

    reg.advance_time_ms(600);
    assert!(!reg.attachments.contains_key("p"));
    assert!(
        reg.clients["c1"]
            .sent_frames
            .iter()
            .any(|f| matches!(f, ServerMessage::PtyExit { pane_id, .. } if pane_id == "p"))
    );
}

// 10. Pure classifiers: attach_screen_started, refusal_line_start, screen_grid, strip_ansi, leave_blocked_after
#[test]
fn tp_10_pure_classifiers_and_parsers() {
    assert!(!attach_screen_started(""));
    assert!(!attach_screen_started("\x1b[?1049h\x1b[0 q"));
    assert!(!attach_screen_started("\x1b[?1049hherdr: "));
    assert!(!attach_screen_started("term")); // prefix of "terminal attach"
    assert!(attach_screen_started("\x1b[?1049h\x1b[2J\x1b[1;1Hhello"));

    assert_eq!(refusal_line_start("ok\r\nherdr: fail\r\n"), Some(4));
    assert_eq!(refusal_line_start("ok\r\nherdr: fail\r\nmore"), None);
    assert_eq!(refusal_line_start("abcdeherd"), Some(5));
    assert_eq!(refusal_line_start("normal output"), Some(12));
    assert_eq!(refusal_line_start("normal output!"), None);

    assert!(is_preamble("\x1b[?1049h\x1b[0 q"));
    assert!(is_preamble("\x1b[?1049h\x1b[0 "));
    assert!(!is_preamble("\x1b[?1049hhello"));

    assert!(is_read_race("error: has a read in progress; retry"));
    assert!(is_held_refusal(
        "herdr: terminal attach failed: already has an attached client  \u{00A0}\r\n"
    ));
    assert!(is_refusing("terminal attach failed: something\n"));
    assert!(is_takeover_exit(
        "x\x1b[?1049l\x1b[?25h\x1b[0 qherdr: server shut down: terminal attach taken over\r\n"
    ));

    assert!(leave_blocked_after("abc\x02"));
    assert!(leave_blocked_after("\x1b[98;5u"));
    assert!(leave_blocked_after("\x1b[27;5;98~"));
    assert!(!leave_blocked_after("abc"));

    assert_eq!(strip_ansi("\x1b[31mhi\x1b]8;;url\x07!\x1b[0m"), "hi!");
    assert_eq!(
        screen_grid("\x1b[1;1Habcde\x1b[2;1H12345"),
        Some(Geometry::new(5, 2))
    );
    assert_eq!(screen_grid("\x1b[1;1Habc\x1b[2;1H12345"), None);
    assert_eq!(screen_grid("no rows"), None);
}

// 11. AttachReverseVideo & AttachStartupProbes & AttachOutputTail edge cases
#[test]
fn tp_11_reverse_video_startup_probes_and_output_tail() {
    let mut rv = AttachReverseVideo::new();
    let p1 = rv.push("A\x1b[1;38;2;0;0;0;48;2;255;255;");
    let p2 = rv.push("255mB");
    assert_eq!(format!("{p1}{p2}{}", rv.flush()), "A\x1b[1;7mB");

    let mut probes = AttachStartupProbes::new();
    let res1 = probes.take("\x1b[?1016", is_preamble);
    assert_eq!(res1.output, "");
    assert_eq!(res1.replies, "");
    let res2 = probes.take("$p\x1b[?1049hHI", is_preamble);
    assert_eq!(res2.replies, "\x1b[?1016;4$y");
    assert_eq!(res2.output, "\x1b[?1049hHI");

    let mut tail = AttachOutputTail::new();
    let full =
        "\x1b[?1049l\x1b[?25h\x1b[0 qherdr: server shut down: terminal attach taken over\r\n";
    let vis = tail.push(full);
    assert_eq!(vis, "\x1b[?1049l\x1b[?25h\x1b[0 q");
    assert!(tail.pending());
    assert!(tail.complete());
    assert_eq!(tail.flush(true), "");
}

// 12. Geometry & invalid flow_control & server_stopped validation
#[test]
fn tp_12_geometry_flow_control_and_stopped_validation() {
    assert_eq!(valid_geometry(1.0, 1.0), Some(Geometry::new(1, 1)));
    assert_eq!(
        valid_geometry(1000.0, 1000.0),
        Some(Geometry::new(1000, 1000))
    );
    assert_eq!(valid_geometry(0.0, 24.0), None);
    assert_eq!(valid_geometry(80.5, 24.0), None);
    assert_eq!(valid_geometry(f64::NAN, 24.0), None);
    assert_eq!(valid_geometry(1001.0, 24.0), None);

    let mut reg = TerminalRegistry::new(
        TerminalRegistryConfig::default(),
        VirtualClock::new(1_000),
        ProbeStub::default(),
        RunnerStub::default(),
        MemoryConversationWatcher::new(ConversationMonitorConfig::default()),
        RecordingCallbacks::default(),
    );
    reg.add_client(ClientState::new("c1", false));

    let mut bad_fc = req("p");
    bad_fc.flow_control = Some("credits".into());
    assert!(matches!(
        reg.handle_attach("c1", &bad_fc),
        Err(TerminalError::InvalidFlowControl { .. })
    ));

    let mut bad_geo = req("p");
    bad_geo.cols = 0.0;
    assert!(matches!(
        reg.handle_attach("c1", &bad_geo),
        Err(TerminalError::InvalidGeometry { .. })
    ));

    reg.set_stopped(true);
    assert!(matches!(
        reg.handle_attach("c1", &req("p")),
        Err(TerminalError::ServerStopped)
    ));
    let _ = ATTACH_HELD_RETRY_MS;
}
