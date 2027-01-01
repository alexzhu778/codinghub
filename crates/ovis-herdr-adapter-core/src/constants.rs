//! Public constants and lifecycle mappings for `ovis-herdr-adapter-core`.
//!
//! Ported from `server/herdr-core/adapter.ts` and `server/herdr-core/seen-label.ts` (Ovis `v0.5.16`),
//! pruned to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).

pub use ovis_herdr_layout::snapshot::{seen_turn_of, SEEN_LABEL};
pub use ovis_launch_process_utils::agent_launch::{
    BROWSER_CDP_ENV_TOKEN_FILE, BROWSER_CDP_ENV_URL,
};
pub use ovis_terminal_flow::attach_session::PAINT_END;

/// Label holding space-separated candidate OpenCode session IDs on a terminal (`ovis.opencode`).
pub const OPENCODE_SESSIONS_LABEL: &str = "ovis.opencode";

/// Label put on terminals started during a move from herdr (`ovis.move`).
pub const MOVE_LABEL: &str = "ovis.move";

/// Maximum duration (ms) a prompt may wait in `hc` before being cancelled as `input_draft`.
pub const DRAFT_HOLD_MS: u64 = 10_000;

/// Subscription event name for pane agent status updates.
pub const STATUS_EVENT: &str = "pane.agent_status_changed";

/// Subscription event types that represent status/focus/output rather than structural layout changes.
pub const NOT_STRUCTURE: &[&str] = &[STATUS_EVENT, "pane.focused", "pane.output_matched"];

/// `hc` events that leave every terminal's place and turn unchanged.
pub const PLACE_KEEPING_EVENTS: &[&str] = &["title", "foreground", "size"];

/// `hc` events that may advance a single terminal's turn without changing any other terminal's place.
pub const TURN_EVENTS: &[&str] = &["turn", "status"];

/// Maximum time (ms) a typed agent start may take to appear in front of its shell.
pub const AGENT_START_MS: u64 = 10_000;

/// Prefix of a first paint: `hc`'s CAN followed by ghostty-vt soft reset.
pub const PAINT_START: &str = "\u{0018}\u{001b}[!p";

/// Maximum time (ms) a watch-only attach waits for its first paint.
pub const PAINT_MS: u64 = 1_000;

/// Clear sequence at the start of a first paint and between history and screen.
pub const PAINT_CLEAR: &str = "\u{001b}[H\u{001b}[2J";

/// Switch to the alternate screen in a first paint.
pub const ALTERNATE_SCREEN: &str = "\u{001b}[?1049h";

/// TTL (ms) for cached local git checkout facts.
pub const CHECKOUT_FACTS_MS: u64 = 5_000;

/// TTL (ms) for cached remote git checkout facts (over SSH `machine.exec`).
pub const REMOTE_CHECKOUT_FACTS_MS: u64 = 30_000;

/// TTL (ms) for reusing a remote snapshot's pane metadata during `pane.read`.
pub const REMOTE_PANE_READ_SNAPSHOT_MS: u64 = 5_000;

/// Maximum time (ms) a snapshot waits on git for an uncached folder before rendering without facts.
pub const CHECKOUT_FACTS_WAIT_MS: u64 = 2_000;

/// Maximum number of candidate OpenCode session IDs retained per terminal.
pub const NAMED_SESSIONS: usize = 32;

/// Maximum time (ms) `session_labeler` waits to drain pending label writes on stop.
pub const LABEL_DRAIN_MS: u64 = 500;

/// Refusal message returned when `agent.prompt` is cancelled due to a typed draft in the terminal.
pub const AGENT_INPUT_DRAFT_MESSAGE: &str = "The agent's input box in the terminal holds typed text; send or clear it there, then send this message";

/// Prefix of `hc`'s PowerShell prompt hook `-Command` argument.
pub const HC_PROMPT_HOOK: &str = "$global:__hc_prompt = $function:prompt;";

/// Interactive PowerShell switches that do not run a non-interactive script/command.
pub const POWERSHELL_SWITCHES: &[&str] = &["-nologo", "-noexit", "-noprofile", "-login"];

/// Windows console host executables ignored when inspecting processes below a shell.
pub const CONSOLE_HOSTS: &[&str] = &["conhost", "openconsole"];

/// The 9 supported agent engines in manifest order.
pub const SUPPORTED_ENGINES: &[&str] = &[
    "claude", "codex", "omp", "pi", "opencode", "kimi", "grok", "agy", "zcode",
];

/// Display name for a supported engine (matching `shared/agent-catalog.ts`).
#[must_use]
pub fn catalog_agent_name(id: &str) -> Option<&'static str> {
    match id {
        "claude" => Some("Claude Code"),
        "codex" => Some("Codex"),
        "omp" => Some("Oh My Pi"),
        "pi" => Some("pi"),
        "opencode" => Some("OpenCode"),
        "kimi" => Some("Kimi Code"),
        "grok" => Some("Grok Build"),
        "agy" => Some("Antigravity"),
        "zcode" => Some("ZCode"),
        _ => None,
    }
}

/// Lifecycle change kinds mapped to `(event_name, event_type)` pairs (`LIFECYCLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LifecycleKind {
    Created,
    Exited,
    Closed,
    Updated,
    Layout,
    HolderLost,
}

/// Static table of `(key, event_name, payload_type)` matching `LIFECYCLE` in `adapter.ts`.
pub const LIFECYCLE: &[(LifecycleKind, &str, &str)] = &[
    (LifecycleKind::Created, "pane.created", "pane_created"),
    (LifecycleKind::Exited, "pane.exited", "pane_exited"),
    (LifecycleKind::Closed, "pane.closed", "pane_closed"),
    (LifecycleKind::Updated, "pane.updated", "pane_updated"),
    (LifecycleKind::Layout, "layout.updated", "layout_updated"),
    (
        LifecycleKind::HolderLost,
        "server.holder_lost",
        "holder_lost",
    ),
];

impl LifecycleKind {
    /// Returns the `(event_name, payload_type)` tuple for this lifecycle change.
    #[must_use]
    pub const fn wire_pair(self) -> (&'static str, &'static str) {
        match self {
            Self::Created => ("pane.created", "pane_created"),
            Self::Exited => ("pane.exited", "pane_exited"),
            Self::Closed => ("pane.closed", "pane_closed"),
            Self::Updated => ("pane.updated", "pane_updated"),
            Self::Layout => ("layout.updated", "layout_updated"),
            Self::HolderLost => ("server.holder_lost", "holder_lost"),
        }
    }
}

/// Returns `true` if `event_type` is a structural subscription type (not in `NOT_STRUCTURE`).
#[must_use]
pub fn is_structure_event(event_type: &str) -> bool {
    !NOT_STRUCTURE.contains(&event_type)
}

/// Returns `true` if `event_type` is in `PLACE_KEEPING_EVENTS`.
#[must_use]
pub fn is_place_keeping_event(event_type: &str) -> bool {
    PLACE_KEEPING_EVENTS.contains(&event_type)
}

/// Returns `true` if `event_type` is in `TURN_EVENTS`.
#[must_use]
pub fn is_turn_event(event_type: &str) -> bool {
    TURN_EVENTS.contains(&event_type)
}
