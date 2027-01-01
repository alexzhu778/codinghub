#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Core terminal pane attachment registry and attach-process lifecycle state machine,
//! ported 1:1 from Ovis `v0.5.16` (`server/core/terminals.ts` and `server/core/terminal-process.ts`).
//!
//! # Minimal Runnable Example
//!
//! ```rust
//! use ovis_core_terminals::error::{SupportedEngine, TerminalError};
//! use ovis_core_terminals::protocol::{
//!     AttachRequest, ClientState, HerdrPane, ServerMessage, SessionSnapshot,
//! };
//! use ovis_core_terminals::terminal_process::{attach_screen_started, screen_grid};
//! use ovis_core_terminals::terminals::{
//!     valid_geometry, TerminalRegistry, TerminalRegistryConfig,
//! };
//! use ovis_core_terminals::traits::{
//!     CommandRunner, ConversationMonitorConfig, CoreSpawnSpec, MemoryConversationWatcher,
//!     MirrorSpawnSpec, ProcessProbe, PtySpawnSpec, RecordingCallbacks, SessionCommand,
//!     VirtualClock, WindowsControlSpec,
//! };
//!
//! struct InMemoryProbe;
//! impl ProcessProbe for InMemoryProbe {
//!     fn terminal_attach_supported(&mut self) -> Result<bool, TerminalError> { Ok(true) }
//!     fn session_snapshot(&mut self, _: Option<u64>) -> Result<SessionSnapshot, TerminalError> {
//!         Ok(SessionSnapshot {
//!             panes: vec![HerdrPane {
//!                 pane_id: "pane-1".into(),
//!                 terminal_id: Some("term-1".into()),
//!                 restore_error: None,
//!                 grid: None,
//!                 cwd: Some("/workspace".into()),
//!                 title: Some("codex".into()),
//!                 engine: Some("codex".into()),
//!                 focused: true,
//!             }],
//!             layouts: vec![],
//!         })
//!     }
//!     fn which(&mut self, _: &str, _: &str, _: &str) -> Result<Option<String>, TerminalError> {
//!         Ok(Some("/usr/local/bin/herdr".into()))
//!     }
//!     fn native_control(&mut self, _: &str) -> Result<Option<String>, TerminalError> { Ok(None) }
//!     fn is_core_runtime(&self) -> bool { false }
//! }
//!
//! #[derive(Default)]
//! struct InMemoryRunner { next_id: u64 }
//! impl CommandRunner for InMemoryRunner {
//!     fn spawn_pty(&mut self, _: PtySpawnSpec) -> Result<u64, TerminalError> {
//!         self.next_id += 1; Ok(self.next_id)
//!     }
//!     fn spawn_core(&mut self, _: CoreSpawnSpec) -> Result<u64, TerminalError> {
//!         self.next_id += 1; Ok(self.next_id)
//!     }
//!     fn spawn_mirror(&mut self, _: MirrorSpawnSpec) -> Result<u64, TerminalError> {
//!         self.next_id += 1; Ok(self.next_id)
//!     }
//!     fn spawn_windows_control(&mut self, _: WindowsControlSpec) -> Result<u64, TerminalError> {
//!         self.next_id += 1; Ok(self.next_id)
//!     }
//!     fn control(&mut self, _: u64, _: SessionCommand) -> Result<bool, TerminalError> { Ok(true) }
//!     fn pane_read(&mut self, _: &str) -> Result<String, TerminalError> { Ok(String::new()) }
//!     fn pane_send_text(&mut self, _: &str, _: &str) -> Result<(), TerminalError> { Ok(()) }
//! }
//!
//! assert!(valid_geometry(80.0, 24.0).is_some());
//! assert_eq!(SupportedEngine::parse("codex"), Some(SupportedEngine::Codex));
//! assert_eq!(SupportedEngine::parse("devin"), None);
//! assert!(attach_screen_started("\x1b[?1049h\x1b[2J\x1b[1;1Hpane text"));
//! assert_eq!(screen_grid("\x1b[1;1Hhello\x1b[2;1Hworld").map(|g| (g.cols, g.rows)), Some((5, 2)));
//!
//! let mut reg = TerminalRegistry::new(
//!     TerminalRegistryConfig::default(),
//!     VirtualClock::new(1_000),
//!     InMemoryProbe,
//!     InMemoryRunner::default(),
//!     MemoryConversationWatcher::new(ConversationMonitorConfig::default()),
//!     RecordingCallbacks::default(),
//! );
//! reg.add_client(ClientState::new("c1", false));
//! reg.handle_attach("c1", &AttachRequest {
//!     pane_id: "pane-1".into(),
//!     cols: 80.0,
//!     rows: 24.0,
//!     keep_size: false,
//!     windows_fit: false,
//!     flow_control: Some("ack".into()),
//!     compress: None,
//!     receipt_resume_id: None,
//! }).unwrap();
//! reg.on_pty_data("pane-1", 1, "\x1b[?1049h\x1b[2J\x1b[1;1Hready");
//! assert!(reg.clients["c1"].sent_frames.iter().any(|f| matches!(f, ServerMessage::InputReady { ready: None, .. })));
//! ```

pub mod error;
pub mod js_blank;
pub mod output;
pub mod protocol;
pub mod terminal_process;
pub mod terminals;
pub mod traits;

pub use error::{Fault, SupportedEngine, TerminalError};
pub use output::{
    AttachBatch, AttachOutputTail, AttachReverseVideo, AttachStartupProbes, OutputVerdict,
    OutputWindow, ReplayBuffer, ZstdCompressor, crossing_ms, is_takeover_exit,
    is_valid_receipt_resume_id, offers_zstd, wire_bytes,
};
pub use protocol::{
    AttachClaim, AttachRequest, AttachmentView, ClientId, ClientRole, ClientState,
    ConversationDeltaFrame, ConversationWatchRequest, EndReason, FitGrid, FlowMeta, Geometry,
    HerdrPane, LayoutPaneEntry, LayoutRect, PaneDimensions, PaneId, PtyAckRequest, ResizeRequest,
    ServerMessage, SessionSnapshot, SightingFacts, SnapshotLayout, TerminalSighting,
};
pub use terminal_process::{
    AttachmentKind, PaneAttachment, ProcessLifecycleState, TerminalInfo, attach_screen_started,
    is_held_refusal, is_preamble, is_read_race, is_refusing, leave_blocked_after, pane_grid,
    refusal_line_start, resolve_attach_binary, screen_grid, strip_ansi, terminal_info_for,
};
pub use terminals::{
    DrainingAttachment, TerminalRegistry, TerminalRegistryConfig, valid_geometry,
    valid_geometry_i64,
};
pub use traits::{
    Clock, CommandRunner, ConversationMonitorConfig, ConversationWatcher, CoreSpawnSpec,
    MemoryConversationWatcher, MirrorSpawnSpec, ProcessProbe, PtySpawnSpec, RecordingCallbacks,
    RegistryCallbacks, SessionCommand, TimerId, TimerKind, TimerQueue, VirtualClock,
    WindowsControlSpec,
};
