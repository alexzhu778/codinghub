#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! `ovis-herdr-adapter-core`: 1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/seen-label.ts`
//! and `server/herdr-core/adapter.ts` Part 1 (protocol helpers, `SeenMarker`, `SessionLabeler`,
//! `PanePlaces`, `OpenCodeSessionTracker`, and `AdapterCore` command dispatch).
//!
//! Pruned to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`,
//! `pi`, `zcode`).

pub mod answers;
pub mod constants;
pub mod error;
pub mod protocol;
pub mod seen_label;
pub mod sync;
pub mod traits;

pub use answers::AdapterCore;
pub use constants::{
    catalog_agent_name, is_place_keeping_event, is_structure_event, is_turn_event, seen_turn_of,
    LifecycleKind, AGENT_INPUT_DRAFT_MESSAGE, AGENT_START_MS, ALTERNATE_SCREEN,
    BROWSER_CDP_ENV_TOKEN_FILE, BROWSER_CDP_ENV_URL, CHECKOUT_FACTS_MS, CHECKOUT_FACTS_WAIT_MS,
    CONSOLE_HOSTS, DRAFT_HOLD_MS, HC_PROMPT_HOOK, LABEL_DRAIN_MS, LIFECYCLE, MOVE_LABEL,
    NAMED_SESSIONS, NOT_STRUCTURE, OPENCODE_SESSIONS_LABEL, PAINT_CLEAR, PAINT_END, PAINT_MS,
    PAINT_START, PLACE_KEEPING_EVENTS, POWERSHELL_SWITCHES, REMOTE_CHECKOUT_FACTS_MS,
    REMOTE_PANE_READ_SNAPSHOT_MS, SEEN_LABEL, STATUS_EVENT, SUPPORTED_ENGINES, TURN_EVENTS,
};
pub use error::{herdr_code, AdapterCoreError, AdapterError, HcError, HcReplyError};
pub use protocol::{
    acp_child_of, alternate_screen_at, cwd_of, env_of, move_label, painted_screen, pane_direction,
    pane_id_of, parse_request, shell_name, start_line, start_shell_of, windows_program,
    without_plain_trailing_spaces, AcpChildInfo, AcpRegistry, Reply, ReplyError, Request,
    StartShell,
};
pub use seen_label::{SeenHcClient, SeenMarker};
pub use sync::{HcEvent, LabelHcClient, OpenCodeSessionTracker, PanePlaces, SessionLabeler};
pub use traits::{
    current_node_platform, AdapterCoreInfo, AdapterDeps, AdapterHcClient, AdapterHelloInfo,
    AdapterOptions, Clock, DefaultIdGenerator, FsProbe, HerdrCoreAdapter, IdGenerator,
    LayoutHcBridge, MachineExecResult, NoopCommandRunner, NoopOpenCodeHooks, NoopProcessProbe,
    OpenCodeHooks, ProcessProbe, SeenObserver, StopOptions, StubFsProbe, TerminalReadResult,
    VirtualClock, WatchedPaint,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub mod _readme_doctest {}
