//! 1:1 port of Ovis `server/core/terminal-process.ts`:
//! terminal attach process detection, refusal/takeover/read-race classification,
//! synchronized-screen grid parsing, and attach lifecycle state machine.

use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;

use crate::error::{SupportedEngine, TerminalError};
use crate::js_blank::js_trim_end;
use crate::output::{
    AttachBatch, AttachOutputTail, AttachReverseVideo, AttachStartupProbes, MAX_REPLAY_BYTES,
    ReplayBuffer,
};
use crate::protocol::{ClientId, Geometry, HerdrPane, PaneDimensions, SessionSnapshot};
use crate::traits::{ProcessProbe, TimerId};

/// How long refused attaches are retried (herdr's longest alt-screen read).
pub const ATTACH_RETRY_FOR_MS: u64 = 20_000;
pub const ATTACH_RETRY_MS: u64 = 50;
pub const ATTACH_RETRY_MAX_MS: u64 = 500;

/// How long initial bytes of a potentially refused attach are held.
pub const ATTACH_HOLD_MS: u64 = 100;

/// How long a resized attach waits for herdr's redraw at the new grid.
pub const ATTACH_RESIZE_REDRAW_MS: u64 = 1_000;

/// Maximum bytes held during an attach hold before releasing.
pub const ATTACH_HOLD_MAX_BYTES: usize = 256 * 1024;

/// Synchronized update markers (DEC mode 2026).
pub const SYNC_START: &str = "\x1b[?2026h";
pub const SYNC_END: &str = "\x1b[?2026l";

/// Retry interval when another web bridge holds herdr's exclusive attach slot.
pub const ATTACH_HELD_RETRY_MS: u64 = 3_000;

/// Maximum time to wait for a refusing attach process to exit before force-killing.
pub const ATTACH_REFUSAL_EXIT_MS: u64 = 2_000;

/// Bounded wait for a displaced attach to exit after emitting a takeover diagnostic.
pub const ATTACH_TAKEOVER_EXIT_MS: u64 = 2_000;

/// User-facing message when another web bridge holds the attach slot.
pub const ATTACH_HELD_MESSAGE: &str =
    "Another web bridge has this pane open. It connects here as soon as that bridge lets go.";

/// Chord sent on Unix to ask `herdr terminal attach` to detach cleanly after draining input.
pub const ATTACH_LEAVE_KEYS: &str = "\x02q";

/// How long a pane whose attach ended is re-looked-up before being declared ended.
pub const ATTACH_RELOOKUP_FOR_MS: u64 = 5_000;
pub const ATTACH_RELOOKUP_MS: u64 = 100;
pub const ATTACH_RELOOKUP_MAX_MS: u64 = 500;

/// Sentinel binary path indicating herdr-core moved during an update.
pub const HC_MOVED: &str = "__hc_moved__";

/// Scrollback + screen clear emitted by herdr-core ahead of history replay.
pub const CLEAR_HISTORY: &str = "\x1b[?1049l\x1b[3J\x1b[H\x1b[2J";

/// Scrollback-only clear used for late herdr-core joiners whose replay tail was truncated.
pub const CLEAR_JOINER_HISTORY: &str = "\x1b[?1049l\x1b[3J";

/// Marker emitted by herdr-core right after its initial paint (`\x1b[?9001h` or `\x1b[?9001l`).
pub const PAINT_END: &str = "\x1b[?9001";

/// Refusal line prefixes emitted by herdr CLI.
pub const ATTACH_REFUSAL_LEADS: [&str; 2] = ["herdr: ", "terminal attach"];

/// Codes indicating a pane is permanently gone during relookup.
pub const PANE_GONE_CODES: [&str; 3] = ["pane_not_found", "pane_not_restored", "no_terminal"];

fn read_race_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"has a read in progress; retry").expect("static regex is valid")
    })
}

fn held_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"terminal attach failed: [^\r\n]*(?:already has an attached client|retry with --takeover)[^\r\n]*$")
            .expect("static regex is valid")
    })
}

fn refusing_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"terminal attach failed[^\r\n]*$").expect("static regex is valid")
    })
}

fn preamble_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^(?:\x1b\[(?:\?[\d;]+[hl]|\d* q))*(?:\x1b(?:\[(?:\?[\d;]*|\d+ ?| )?)?)?$")
            .expect("static regex is valid")
    })
}

fn leave_not_after_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?:\x02|\x1b\[98[;:][\d;:]*u|\x1b\[27;\d+;98~)$")
            .expect("static regex is valid")
    })
}

fn row_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"\x1b\[(\d+);1H").expect("static regex is valid")
    })
}

/// Returns `true` if `text` matches `ATTACH_READ_RACE_RE`.
#[must_use]
pub fn is_read_race(text: &str) -> bool {
    read_race_re().is_match(text)
}

/// Returns `true` if `text` matches `ATTACH_HELD_RE` (using ECMAScript trailing whitespace).
#[must_use]
pub fn is_held_refusal(text: &str) -> bool {
    held_re().is_match(js_trim_end(text))
}

/// Returns `true` if `text` matches `ATTACH_REFUSING_RE` (using ECMAScript trailing whitespace).
#[must_use]
pub fn is_refusing(text: &str) -> bool {
    refusing_re().is_match(js_trim_end(text))
}

/// Returns `true` if `text` consists solely of `herdr terminal attach` preamble sequences.
#[must_use]
pub fn is_preamble(text: &str) -> bool {
    preamble_re().is_match(text)
}

/// Returns `true` if the preceding input ends with `ctrl+b` (raw, kitty, or modifyOtherKeys),
/// which would cause `ATTACH_LEAVE_KEYS` (`\x02q`) to type `q` into the pane.
#[must_use]
pub fn leave_blocked_after(text: &str) -> bool {
    leave_not_after_re().is_match(text)
}

/// Strips leading control/escape sequences matching `ATTACH_CONTROL_HEAD_RE`.
fn strip_attach_control_head(held: &str) -> &str {
    let bytes = held.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    while pos < len {
        let b = bytes[pos];
        if b == 0x1b {
            if pos + 1 >= len {
                break;
            }
            let next = bytes[pos + 1];
            if next == b'[' {
                // CSI: \x1b\[[0-?]*[ -/]*[@-~]
                let mut i = pos + 2;
                while i < len && (0x30..=0x3f).contains(&bytes[i]) {
                    i += 1;
                }
                while i < len && (0x20..=0x2f).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len && (0x40..=0x7e).contains(&bytes[i]) {
                    pos = i + 1;
                    continue;
                }
                break;
            } else if next == b']' {
                // OSC: \x1b\][^\x07\x1b]*(?:\x07|\x1b\\)
                let mut i = pos + 2;
                while i < len && bytes[i] != 0x07 && bytes[i] != 0x1b {
                    i += 1;
                }
                if i < len && bytes[i] == 0x07 {
                    pos = i + 1;
                    continue;
                }
                if i + 1 < len && bytes[i] == 0x1b && bytes[i + 1] == b'\\' {
                    pos = i + 2;
                    continue;
                }
                break;
            } else if matches!(next, b'P' | b'^' | b'_' | b'X') {
                // DCS/PM/APC/SOS: \x1b[P^_X][^\x1b]*\x1b\\
                let mut i = pos + 2;
                while i < len && bytes[i] != 0x1b {
                    i += 1;
                }
                if i + 1 < len && bytes[i] == 0x1b && bytes[i + 1] == b'\\' {
                    pos = i + 2;
                    continue;
                }
                break;
            } else {
                // \x1b(?![[\]P^_X])[ -/]*[0-~]
                let mut i = pos + 1;
                while i < len && (0x20..=0x2f).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len && (0x30..=0x7e).contains(&bytes[i]) {
                    pos = i + 1;
                    continue;
                }
                break;
            }
        } else if b <= 0x1a || (0x1c..=0x1f).contains(&b) || b == 0x7f {
            pos += 1;
        } else {
            break;
        }
    }

    &held[pos..]
}

/// Returns `true` when `held` output has progressed past terminal setup into actual screen bytes
/// rather than a herdr refusal line (`attachScreenStarted` in `server/core/terminal-process.ts`).
#[must_use]
pub fn attach_screen_started(held: &str) -> bool {
    let rest = strip_attach_control_head(held);
    if rest.is_empty() || rest.starts_with('\x1b') {
        return false;
    }
    !ATTACH_REFUSAL_LEADS
        .iter()
        .any(|lead| rest.contains(lead) || lead.starts_with(rest))
}

/// Finds the byte offset where a trailing refusal line (or partial refusal prefix) may begin
/// in output arriving after an early release (`refusalLineStart` in `server/core/terminal-process.ts`).
#[must_use]
pub fn refusal_line_start(text: &str) -> Option<usize> {
    let mut at: Option<usize> = None;
    for lead in ATTACH_REFUSAL_LEADS {
        let mut search_from = 0usize;
        while let Some(rel) = text[search_from..].find(lead) {
            let found = search_from + rel;
            let tail = &text[found..];
            // Matches /^[^\r\n]*[\r\n]*$/
            let mut saw_newline = false;
            let mut valid = true;
            for b in tail.bytes() {
                if b == b'\r' || b == b'\n' {
                    saw_newline = true;
                } else if saw_newline {
                    valid = false;
                    break;
                }
            }
            if valid {
                at = Some(at.map_or(found, |prev| prev.min(found)));
                break;
            }
            search_from = found + 1;
            while search_from < text.len() && !text.is_char_boundary(search_from) {
                search_from += 1;
            }
        }
        let max_len = text.len().min(lead.len().saturating_sub(1));
        for length in (1..=max_len).rev() {
            if text.ends_with(&lead[..length]) {
                let candidate = text.len() - length;
                at = Some(at.map_or(candidate, |prev| prev.min(candidate)));
                break;
            }
        }
    }
    at
}

/// Strips ANSI escape sequences (CSI, OSC, DCS/PM/APC/SOS, and 2-byte ESC sequences)
/// matching `Bun.stripANSI` for `screenGrid`.
#[must_use]
pub fn strip_ansi(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut pos = 0usize;

    while pos < len {
        if bytes[pos] == 0x1b && pos + 1 < len {
            let next = bytes[pos + 1];
            if next == b'[' {
                let mut i = pos + 2;
                while i < len && (0x30..=0x3f).contains(&bytes[i]) {
                    i += 1;
                }
                while i < len && (0x20..=0x2f).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len && (0x40..=0x7e).contains(&bytes[i]) {
                    pos = i + 1;
                    continue;
                }
            } else if next == b']' {
                let mut i = pos + 2;
                while i < len && bytes[i] != 0x07 && bytes[i] != 0x1b {
                    i += 1;
                }
                if i < len && bytes[i] == 0x07 {
                    pos = i + 1;
                    continue;
                }
                if i + 1 < len && bytes[i] == 0x1b && bytes[i + 1] == b'\\' {
                    pos = i + 2;
                    continue;
                }
            } else if matches!(next, b'P' | b'^' | b'_' | b'X') {
                let mut i = pos + 2;
                while i < len && bytes[i] != 0x1b {
                    i += 1;
                }
                if i + 1 < len && bytes[i] == 0x1b && bytes[i + 1] == b'\\' {
                    pos = i + 2;
                    continue;
                }
            } else if (0x20..=0x2f).contains(&next) {
                let mut i = pos + 1;
                while i < len && (0x20..=0x2f).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len && (0x30..=0x7e).contains(&bytes[i]) {
                    pos = i + 1;
                    continue;
                }
            } else if (0x30..=0x7e).contains(&next) {
                pos += 2;
                continue;
            }
        }
        out.push(bytes[pos]);
        pos += 1;
    }

    String::from_utf8_lossy(&out).into_owned()
}

/// Parses the terminal grid dimensions of a full synchronized screen update
/// (`screenGrid` in `server/core/terminal-process.ts`).
#[must_use]
pub fn screen_grid(update: &str) -> Option<Geometry> {
    let mut moves: HashMap<usize, (usize, usize)> = HashMap::new();
    for cap in row_start_re().captures_iter(update) {
        let full = cap.get(0)?;
        let row_num = cap.get(1)?.as_str().parse::<usize>().ok()?;
        moves.entry(row_num).or_insert((full.start(), full.end()));
    }
    let rows = moves.len();
    if rows == 0 {
        return None;
    }
    let mut cols: Option<usize> = None;
    for row in 1..=rows {
        let &(_, body_start) = moves.get(&row)?;
        let body_end = moves
            .get(&(row + 1))
            .map_or(update.len(), |&(next_start, _)| next_start);
        let slice = if body_end <= body_start {
            ""
        } else {
            &update[body_start..body_end]
        };
        let text = strip_ansi(slice);
        if !text.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
            continue;
        }
        if let Some(prev_cols) = cols
            && prev_cols != text.len()
        {
            return None;
        }
        cols = Some(text.len());
    }
    let cols_u16 = u16::try_from(cols?).ok()?;
    let rows_u16 = u16::try_from(rows).ok()?;
    Some(Geometry::new(cols_u16, rows_u16))
}

/// Resolves a pane's grid in cells from either its direct `grid` or the snapshot's layout rects
/// (`paneGrid` in `server/core/terminal-process.ts`).
#[must_use]
pub fn pane_grid(snapshot: &SessionSnapshot, pane: &HerdrPane) -> Option<PaneDimensions> {
    if let Some(grid) = pane.grid {
        return Some(PaneDimensions {
            width: grid.cols,
            height: grid.rows,
        });
    }
    for layout in &snapshot.layouts {
        for entry in &layout.panes {
            if entry.pane_id == pane.pane_id {
                return entry.rect.as_ref().map(|r| PaneDimensions {
                    width: r.width,
                    height: r.height,
                });
            }
        }
    }
    None
}

/// Resolved terminal metadata for spawning or re-looking-up a pane attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalInfo {
    pub terminal_id: String,
    pub rect: Option<PaneDimensions>,
    pub engine: Option<SupportedEngine>,
}

/// Looks up a pane in a [`SessionSnapshot`] and validates that it is restored and has a terminal.
///
/// Also applies the 9-engine pruning filter to `pane.engine`.
pub fn terminal_info_for(
    snapshot: &SessionSnapshot,
    pane_id: &str,
) -> Result<TerminalInfo, TerminalError> {
    let pane = snapshot
        .panes
        .iter()
        .find(|candidate| candidate.pane_id == pane_id)
        .ok_or_else(|| TerminalError::PaneNotFound {
            pane_id: pane_id.to_string(),
        })?;
    if let Some(restore_error) = pane.restore_error.as_ref()
        && !restore_error.is_empty()
    {
        return Err(TerminalError::PaneNotRestored {
            pane_id: pane_id.to_string(),
            message: restore_error.clone(),
        });
    }
    let terminal_id = pane
        .terminal_id
        .as_ref()
        .filter(|id| !id.is_empty())
        .cloned()
        .ok_or_else(|| TerminalError::NoTerminal {
            pane_id: pane_id.to_string(),
        })?;
    let engine = pane.engine.as_deref().and_then(SupportedEngine::parse);
    Ok(TerminalInfo {
        terminal_id,
        rect: pane_grid(snapshot, pane),
        engine,
    })
}

/// Resolves the executable (`hc` or `herdr`) via [`ProcessProbe::which`] with exact Ovis error messages.
pub fn resolve_attach_binary(probe: &mut dyn ProcessProbe) -> Result<String, TerminalError> {
    let on_core = probe.is_core_runtime();
    let command = if on_core {
        probe.hc_bin()
    } else {
        probe.herdr_bin()
    };
    let (path_env, cwd) = probe.lookup_env();
    let found = probe.which(&command, &path_env, &cwd)?;
    if found.is_none() {
        let message = if on_core {
            if command == HC_MOVED {
                "herdr-core moved (an update?), and Ovis is looking for it again: try again in a moment"
                    .to_string()
            } else {
                format!(
                    "hc could not be started: {command} is not an executable on the server's PATH (set OVIS_HC_BIN to hc's full path)"
                )
            }
        } else {
            format!(
                "herdr could not be started: {command} is not an executable on the server's PATH (set OVIS_HERDR_BIN to herdr's full path)"
            )
        };
        return Err(TerminalError::ProcessProbeFailed { command, message });
    }
    Ok(command)
}

/// High-level lifecycle state of a terminal attachment process state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessLifecycleState {
    Pending,
    Probing,
    Holding,
    RedrawWait,
    Ready,
    Held,
    RetryingReadRace,
    Recovering,
    Draining,
    Exited,
}

impl ProcessLifecycleState {
    /// Returns the canonical snake_case name for diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Probing => "probing",
            Self::Holding => "holding",
            Self::RedrawWait => "redraw_wait",
            Self::Ready => "ready",
            Self::Held => "held",
            Self::RetryingReadRace => "retrying_read_race",
            Self::Recovering => "recovering",
            Self::Draining => "draining",
            Self::Exited => "exited",
        }
    }

    /// Validates whether transitioning from `self` to `next` is legal in the attach state machine.
    pub fn transition(self, pane_id: &str, next: Self) -> Result<Self, TerminalError> {
        let allowed = match (self, next) {
            (a, b) if a == b => true,
            (Self::Pending, Self::Probing | Self::Ready | Self::Exited | Self::Draining) => true,
            (
                Self::Probing,
                Self::Holding
                | Self::Ready
                | Self::Held
                | Self::RetryingReadRace
                | Self::Recovering
                | Self::Draining
                | Self::Exited,
            ) => true,
            (
                Self::Holding,
                Self::RedrawWait
                | Self::Ready
                | Self::Held
                | Self::RetryingReadRace
                | Self::Recovering
                | Self::Draining
                | Self::Exited,
            ) => true,
            (
                Self::RedrawWait,
                Self::Ready
                | Self::Held
                | Self::RetryingReadRace
                | Self::Recovering
                | Self::Draining
                | Self::Exited,
            ) => true,
            (Self::Ready, Self::Held | Self::Recovering | Self::Draining | Self::Exited) => true,
            (
                Self::Held,
                Self::Probing
                | Self::Ready
                | Self::RetryingReadRace
                | Self::Draining
                | Self::Exited,
            ) => true,
            (
                Self::RetryingReadRace,
                Self::Probing | Self::Held | Self::Recovering | Self::Draining | Self::Exited,
            ) => true,
            (
                Self::Recovering,
                Self::Probing | Self::Ready | Self::Held | Self::Draining | Self::Exited,
            ) => true,
            (Self::Draining, Self::Exited) => true,
            (Self::Exited, _) => false,
            _ => false,
        };
        if allowed {
            Ok(next)
        } else {
            Err(TerminalError::InvalidStateTransition {
                pane_id: pane_id.to_string(),
                from: self.as_str().to_string(),
                to: next.as_str().to_string(),
                reason: "disallowed lifecycle transition".to_string(),
            })
        }
    }
}

/// Kind of backing attachment transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentKind {
    Pty,
    Core,
    Mirror,
}

/// Reason a Windows fit client is currently blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitBlockedKind {
    Local,
    External,
    Retrying,
}

/// Windows fit exclusive slot state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitSlotState {
    Held,
    Uncertain,
}

/// Active Windows fit lease.
#[derive(Debug, Clone)]
pub struct FitLease {
    pub lease_id: u64,
    pub owner: ClientId,
    pub session_id: Option<u64>,
    pub granted: bool,
    pub cols: u16,
    pub rows: u16,
    pub initial_cols: u16,
    pub initial_rows: u16,
    pub take_external: bool,
    pub known_external: bool,
    pub retry_failure: bool,
    pub read_deadline: Option<u64>,
    pub read_retries: u32,
}

/// Windows native fit state on a mirror attachment.
#[derive(Debug, Clone)]
pub struct FitState {
    pub command: String,
    pub terminal: String,
    pub socket: String,
    pub lease: Option<FitLease>,
    pub retiring_session: Option<u64>,
    pub epoch: u64,
    pub slot: Option<FitSlotState>,
    pub blocked: IndexMap<ClientId, FitBlockedKind>,
    pub passive_mirrors: IndexSet<ClientId>,
}

/// Per-attempt runtime state for a PTY or Core attach session.
#[derive(Debug)]
pub struct PtyAttemptState {
    pub session_id: u64,
    pub on_core: bool,
    pub taking_over: Option<ClientId>,
    pub output_tail_ring: String,
    pub held: Option<String>,
    pub held_bytes: usize,
    pub held_since: u64,
    pub holding: bool,
    pub hold_timer: Option<TimerId>,
    pub probes: Option<AttachStartupProbes>,
    pub reverse_video: Option<AttachReverseVideo>,
    pub history: Option<AttachBatch>,
    pub history_deadline_timer: Option<TimerId>,
    pub history_gather_timer: Option<TimerId>,
    pub output_tail: AttachOutputTail,
    pub tail_timer: Option<TimerId>,
    pub tail_deadline: Option<u64>,
    pub guard_until: u64,
    pub guarded: String,
    pub guard_timer: Option<TimerId>,
    pub retired: bool,
    pub ended_once: bool,
    pub resizes_seen: u64,
    pub start_grid: String,
    pub resized: bool,
    pub screen_at_grid: bool,
    pub sync_update: Option<String>,
    pub sync_edge: String,
    pub redraw_wait: bool,
    pub paint_end_tail: String,
    pub paint_ended: bool,
}

impl PtyAttemptState {
    /// Creates a new attempt state for a freshly spawned PTY or Core session.
    #[must_use]
    pub fn new(
        session_id: u64,
        on_core: bool,
        taking_over: Option<ClientId>,
        resizes_seen: u64,
        cols: u16,
        rows: u16,
    ) -> Self {
        Self {
            session_id,
            on_core,
            taking_over,
            output_tail_ring: String::new(),
            held: Some(String::new()),
            held_bytes: 0,
            held_since: 0,
            holding: false,
            hold_timer: None,
            probes: if on_core {
                None
            } else {
                Some(AttachStartupProbes::new())
            },
            reverse_video: if on_core {
                None
            } else {
                Some(AttachReverseVideo::new())
            },
            history: if on_core {
                Some(AttachBatch::new())
            } else {
                None
            },
            history_deadline_timer: None,
            history_gather_timer: None,
            output_tail: AttachOutputTail::new(),
            tail_timer: None,
            tail_deadline: None,
            guard_until: 0,
            guarded: String::new(),
            guard_timer: None,
            retired: false,
            ended_once: false,
            resizes_seen,
            start_grid: format!("{cols}x{rows}"),
            resized: false,
            screen_at_grid: false,
            sync_update: None,
            sync_edge: String::new(),
            redraw_wait: false,
            paint_end_tail: String::new(),
            paint_ended: false,
        }
    }

    /// Appends data to the rolling 1024-char diagnostic ring (`output = (output + data).slice(-1024)`).
    pub fn push_diagnostic(&mut self, data: &str) {
        self.output_tail_ring.push_str(data);
        let char_count = self.output_tail_ring.chars().count();
        if char_count > 1024 {
            let skip = char_count - 1024;
            if let Some((byte_idx, _)) = self.output_tail_ring.char_indices().nth(skip) {
                self.output_tail_ring.drain(..byte_idx);
            }
        }
    }

    /// Synchronizes resize tracking against the parent attachment's resize counter.
    pub fn note_resize(&mut self, attachment_resizes: u64) {
        if attachment_resizes == self.resizes_seen {
            return;
        }
        self.resizes_seen = attachment_resizes;
        self.resized = true;
        self.screen_at_grid = false;
        self.sync_update = None;
        self.sync_edge.clear();
    }

    /// Scans synchronized screen updates (`\x1b[?2026h ... \x1b[?2026l`) for a redraw matching
    /// the attachment's current `(cols, rows)` (`look()` in `server/core/terminal-process.ts`).
    pub fn look_sync_screens(
        &mut self,
        data: &str,
        current_cols: u16,
        current_rows: u16,
        resized_to: &[String],
    ) {
        let mut near = String::with_capacity(self.sync_edge.len() + data.len());
        near.push_str(&self.sync_edge);
        near.push_str(data);
        let edge_keep = SYNC_START.len().saturating_sub(1);
        let mut edge_start = near.len().saturating_sub(edge_keep);
        while edge_start < near.len() && !near.is_char_boundary(edge_start) {
            edge_start += 1;
        }
        self.sync_edge = near[edge_start..].to_string();

        if let Some(buf) = self.sync_update.as_mut() {
            buf.push_str(data);
            if !near.contains(SYNC_END) {
                return;
            }
        } else if let Some(start) = near.find(SYNC_START) {
            self.sync_update = Some(near[start..].to_string());
        } else {
            return;
        }

        let Some(text) = self.sync_update.take() else {
            return;
        };
        let mut start_opt = text.find(SYNC_START);
        while let Some(start) = start_opt {
            let body_start = start + SYNC_START.len();
            let Some(end_rel) = text[body_start..].find(SYNC_END) else {
                self.sync_update = Some(text[start..].to_string());
                return;
            };
            let end = body_start + end_rel;
            if let Some(grid) = screen_grid(&text[body_start..end]) {
                let label = grid.label();
                if grid.cols == current_cols && grid.rows == current_rows {
                    self.screen_at_grid = true;
                } else if label == self.start_grid || resized_to.iter().any(|r| r == &label) {
                    self.screen_at_grid = false;
                }
            }
            let after_end = end + SYNC_END.len();
            start_opt = text[after_end..]
                .find(SYNC_START)
                .map(|rel| after_end + rel);
        }
    }

    /// Returns whether the attach is currently at the target grid.
    pub fn at_grid(&mut self, attachment_resizes: u64) -> bool {
        self.note_resize(attachment_resizes);
        !self.resized || self.screen_at_grid
    }

    /// Scans herdr-core output for the `\x1b[?9001h` / `\x1b[?9001l` first-paint end mark.
    pub fn check_core_paint_end(&mut self, data: &str) -> bool {
        if self.paint_ended {
            return false;
        }
        let mut combined = String::with_capacity(self.paint_end_tail.len() + data.len());
        combined.push_str(&self.paint_end_tail);
        combined.push_str(data);
        if combined.contains("\x1b[?9001h") || combined.contains("\x1b[?9001l") {
            self.paint_ended = true;
            self.paint_end_tail.clear();
            return true;
        }
        let keep = PAINT_END.len();
        let mut tail_start = combined.len().saturating_sub(keep);
        while tail_start < combined.len() && !combined.is_char_boundary(tail_start) {
            tail_start += 1;
        }
        self.paint_end_tail = combined[tail_start..].to_string();
        false
    }
}

/// Complete live attachment record stored in `TerminalRegistry::attachments`.
#[derive(Debug)]
pub struct PaneAttachment {
    pub attachment_id: u64,
    pub pane_id: String,
    pub terminal_id: String,
    pub engine: Option<SupportedEngine>,
    pub kind: AttachmentKind,
    pub lifecycle: ProcessLifecycleState,
    pub ready: bool,
    pub held: bool,
    pub recovering: bool,
    pub clients: IndexSet<ClientId>,
    pub cols: u16,
    pub rows: u16,
    pub grids: IndexMap<ClientId, Geometry>,
    pub driver: Option<ClientId>,
    pub replay: ReplayBuffer,
    pub stalled: IndexMap<ClientId, u64>,
    pub replay_prefix: Option<String>,
    pub resizes: u64,
    pub resized_to: Vec<String>,
    pub retry_timer: Option<TimerId>,
    pub relookup_timer: Option<TimerId>,
    pub recovery_timer: Option<TimerId>,
    pub repaint_timer: Option<TimerId>,
    pub repainted_at: Option<u64>,
    pub mirror_session_id: Option<u64>,
    pub mirror_current: Option<String>,
    pub unscreened: IndexSet<ClientId>,
    pub fit: Option<FitState>,
    // Pty/Core retry & recovery loop state
    pub retries: u32,
    pub refused_since: Option<u64>,
    pub takeover: Option<ClientId>,
    pub takeover_wanted: Option<ClientId>,
    pub trying: bool,
    pub recovery_deadline: Option<u64>,
    pub recovery_retries: u32,
    pub attempt: Option<PtyAttemptState>,
}

impl PaneAttachment {
    /// Creates a new attachment record with default replay buffer (`MAX_REPLAY_BYTES`).
    #[must_use]
    pub fn new(
        attachment_id: u64,
        pane_id: String,
        terminal_id: String,
        engine: Option<SupportedEngine>,
        kind: AttachmentKind,
        cols: u16,
        rows: u16,
    ) -> Self {
        let ready = kind == AttachmentKind::Mirror;
        let lifecycle = if ready {
            ProcessLifecycleState::Ready
        } else {
            ProcessLifecycleState::Probing
        };
        let replay_prefix = if kind == AttachmentKind::Core {
            Some(CLEAR_JOINER_HISTORY.to_string())
        } else {
            None
        };
        Self {
            attachment_id,
            pane_id,
            terminal_id,
            engine,
            kind,
            lifecycle,
            ready,
            held: false,
            recovering: false,
            clients: IndexSet::new(),
            cols,
            rows,
            grids: IndexMap::new(),
            driver: None,
            replay: ReplayBuffer::new(MAX_REPLAY_BYTES),
            stalled: IndexMap::new(),
            replay_prefix,
            resizes: 0,
            resized_to: Vec::new(),
            retry_timer: None,
            relookup_timer: None,
            recovery_timer: None,
            repaint_timer: None,
            repainted_at: None,
            mirror_session_id: None,
            mirror_current: None,
            unscreened: IndexSet::new(),
            fit: None,
            retries: 0,
            refused_since: None,
            takeover: None,
            takeover_wanted: None,
            trying: false,
            recovery_deadline: None,
            recovery_retries: 0,
            attempt: None,
        }
    }

    /// Returns the active underlying session ID (PTY/Core attempt session, Mirror session, or Fit lease session).
    #[must_use]
    pub fn active_session_id(&self) -> Option<u64> {
        match self.kind {
            AttachmentKind::Pty | AttachmentKind::Core => {
                self.attempt.as_ref().map(|a| a.session_id)
            }
            AttachmentKind::Mirror => self.mirror_session_id,
        }
    }

    /// Updates lifecycle state via validated transitions.
    pub fn set_lifecycle(&mut self, next: ProcessLifecycleState) -> Result<(), TerminalError> {
        let updated = self.lifecycle.transition(&self.pane_id, next)?;
        self.lifecycle = updated;
        Ok(())
    }
}
