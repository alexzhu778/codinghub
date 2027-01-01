//! Reliable Codex session-to-terminal binding (I-424).
//!
//! Defines the explicit `Evidence -> Session ID` contract used by `codinghub-ovisd`
//! to bind a Codex terminal pane to its live session without guessing across
//! sibling terminals in the same working directory:
//! - Unique open rollout `.jsonl` fd held by this pane's Codex process tree;
//! - Private per-pane `codex app-server` (`--remote unix://<sock>`) `thread/loaded/list`;
//! - On-demand visible screen disambiguation (`ovis-codex-session-store::match_codex_transcript`)
//!   when a single pane holds multiple candidate threads (e.g., after manual `/new` or switching
//!   back to a historical session).
//!
//! Fail-closed rule: when evidence is conflicting, non-unique, or cannot be resolved, return
//! `Ambiguous`/`Unresolved` and never write a terminal label or fall back to another terminal's
//! session.

use ovis_codex_rollout_parser::{ConversationPart, parse_codex_transcript};
use ovis_codex_session_store::{
    Candidate, ShortCandidate, match_codex_transcript, match_short_codex_answers, normalize_display,
};
use ovis_pane_state::start_screen::codex_start_screen_unused;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Terminal label written by `codinghub-ovisd` when live evidence uniquely proves a Codex
/// terminal's active session. Read exclusively by `codinghub-ovisd` (before legacy
/// `agent_panel.session_id`), so rotation, mail, roster, and agent-panel label lifecycles
/// remain completely untouched.
pub const CODEX_LIVE_SESSION_LABEL: &str = "herdr.agent_session";
const LEGACY_SESSION_LABEL: &str = "agent_panel.session_id";

const MAX_SCREEN_DISAMBIGUATION_CANDIDATES: usize = 16;
const MAX_ROLLOUT_READ_BYTES: u64 = 1024 * 1024;
/// Total end-to-end deadline (connect/handshake/initialize/loaded-list) for a private
/// `codex app-server` query.
pub const PRIVATE_APP_SERVER_TIMEOUT: Duration = Duration::from_millis(400);
/// Short TTL for cached `thread/loaded/list` results (same socket, repeated polls).
pub const LOADED_THREADS_CACHE_TTL: Duration = Duration::from_millis(500);
/// TTL for the per-`sessions` directory rollout index. A miss triggers an immediate single
/// refresh so a brand-new rollout file is picked up without waiting for expiry.
pub const ROLLOUT_INDEX_CACHE_TTL: Duration = Duration::from_secs(15);

const MAX_WS_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_WS_FRAME_BYTES: usize = 512 * 1024;
const MAX_WS_READ_ITERATIONS: usize = 256;

/// Provenance of a live, terminal-owned Codex session proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexEvidenceSource {
    /// Exactly one open rollout `.jsonl` fd held by this pane's Codex process tree.
    UniqueOpenRolloutFd,
    /// Private per-pane `codex app-server` (`--remote unix://<sock>`) reported a single
    /// loaded interactive thread for this pane.
    PrivateAppServerUniqueThread,
    /// One or more live candidates existed for this pane (e.g. after `/new` or switching back
    /// to a historical session) and visible terminal screen matching uniquely selected one.
    ScreenMatchedCandidate,
}

/// A single verified rollout candidate for a Codex pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexCandidate {
    pub session_id: String,
    pub rollout_path: PathBuf,
    pub codex_home: PathBuf,
}

/// Unambiguous live proof of the terminal's active Codex session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexBindingProof {
    pub session_id: String,
    pub rollout_path: PathBuf,
    pub codex_home: PathBuf,
    pub source: CodexEvidenceSource,
}

/// Result of evaluating live Codex session evidence for a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexBindingOutcome {
    /// Unambiguous live proof: safe to display and safe to write to `CODEX_LIVE_SESSION_LABEL`.
    Proven(CodexBindingProof),
    /// Conflicting, non-unique, or unresolved live evidence: MUST NOT write label and MUST NOT
    /// guess.
    Ambiguous {
        reason: &'static str,
        needs_screen: bool,
    },
    /// No live open rollout fd or reachable private app-server thread was observed.
    NoLiveEvidence,
}

/// Live evidence bundle passed to the core decision function, preserving unresolved items
/// instead of silently dropping them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexBindingEvidence {
    pub open_candidates: Vec<CodexCandidate>,
    pub app_server_candidates: Vec<CodexCandidate>,
    pub unresolved_open: usize,
    pub unresolved_app_server: usize,
}

/// Classification of one rollout file against interactive/session/cwd rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RolloutClassification {
    Interactive(CodexCandidate),
    /// Rollout clearly belongs to a subagent/ephemeral/non-interactive thread; safe to ignore.
    NonInteractive,
    /// File missing/unreadable/uncertain/cwd-incompatible: cannot be silently discarded.
    Unresolved,
}

/// Resolution of the two terminal session labels (`herdr.agent_session` vs legacy
/// `agent_panel.session_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalSessionLabel {
    Absent,
    Value(String),
    Conflict,
}

/// Extracts the private per-pane Unix socket path from `--remote unix://<path>` or
/// `--remote=unix://<path>`. Strictly ignores `ws://` / `wss://` / non-Unix endpoints so a
/// shared remote server is never queried as private pane evidence.
#[must_use]
pub fn extract_private_app_server_unix_socket(argv: &[String]) -> Option<PathBuf> {
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        let raw_endpoint = if arg == "--remote" {
            argv.get(i + 1).map(String::as_str)
        } else {
            arg.strip_prefix("--remote=")
        };
        if let Some(ep) = raw_endpoint {
            let trimmed = ep.trim();
            if let Some(path_str) = trimmed.strip_prefix("unix://") {
                let p = path_str.trim();
                if !p.is_empty() && p.starts_with('/') {
                    return Some(PathBuf::from(p));
                }
            }
        }
        i += 1;
    }
    None
}

/// H1 read-side conservative label selection: when both `herdr.agent_session` and legacy
/// `agent_panel.session_id` exist and disagree, report `Conflict` so callers fail closed unless
/// live evidence proves a session. A single label keeps its legacy compatibility.
#[must_use]
pub fn select_terminal_session_label(labels: Option<&Map<String, Value>>) -> TerminalSessionLabel {
    let Some(labels) = labels else {
        return TerminalSessionLabel::Absent;
    };
    let live = labels
        .get(CODEX_LIVE_SESSION_LABEL)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let legacy = labels
        .get(LEGACY_SESSION_LABEL)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (live, legacy) {
        (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b) => TerminalSessionLabel::Conflict,
        (Some(a), _) => TerminalSessionLabel::Value(a.to_string()),
        (None, Some(b)) => TerminalSessionLabel::Value(b.to_string()),
        (None, None) => TerminalSessionLabel::Absent,
    }
}

/// Extracts the canonical session/thread id from a Codex rollout file path or its `session_meta`
/// header.
#[must_use]
pub fn rollout_session_id(path: &Path) -> Option<String> {
    if let Some(thread) = ovis_codex_rollout_parser::rollout_thread(&path.to_string_lossy()) {
        let trimmed = thread.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let header = ovis_codex_rollout_parser::rollout_header(path).ok().flatten()?;
    for key in ["id", "session_id"] {
        if let Some(val) = header
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(val.to_string());
        }
    }
    None
}

fn cwd_compatible(left: &str, right: &str) -> bool {
    if ovis_codex_rollout_parser::same_directory(left, right) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if let (Ok(a), Ok(b)) = (fs::canonicalize(left), fs::canonicalize(right)) {
            return a == b;
        }
    }
    false
}

/// Classifies one rollout file for live binding:
/// - `Interactive`: validated `codex_rollout_path` + `session_meta` interactive header + optional
///   expected session id / pane cwd compatibility.
/// - `NonInteractive`: header conclusively says subagent/ephemeral/exec/non-interactive.
/// - `Unresolved`: missing, unreadable, uncertain header, wrong id, or cwd mismatch (never
///   silently dropped by callers).
#[must_use]
pub fn classify_rollout_file(
    expected_session_id: Option<&str>,
    path: &Path,
    codex_home: &Path,
    pane_cwd: Option<&str>,
) -> RolloutClassification {
    if !path.is_file() {
        return RolloutClassification::Unresolved;
    }
    let header = match ovis_codex_rollout_parser::rollout_header(path) {
        Ok(Some(header)) => header,
        Ok(None) | Err(_) => return RolloutClassification::Unresolved,
    };
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let payload_value = Value::Object(header.clone());
    if !ovis_codex_rollout_parser::interactive_codex_rollout(&payload_value, file_name) {
        return RolloutClassification::NonInteractive;
    }
    if let Some(expected) = expected_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let header_matches = ["id", "session_id"].iter().any(|key| {
            header
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|v| v.trim().eq_ignore_ascii_case(expected))
        });
        let file_matches = ovis_codex_rollout_parser::rollout_thread(&path.to_string_lossy())
            .is_some_and(|thread| thread.eq_ignore_ascii_case(expected));
        if !header_matches && !file_matches {
            return RolloutClassification::Unresolved;
        }
    }
    if let (Some(cwd), Some(pane)) = (
        header
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        pane_cwd.map(str::trim).filter(|s| !s.is_empty()),
    ) && !cwd_compatible(cwd, pane)
    {
        return RolloutClassification::Unresolved;
    }
    let canonical = match ovis_codex_rollout_parser::codex_rollout_path(path, codex_home) {
        Ok(Some(c)) => c,
        Ok(None) | Err(_) => return RolloutClassification::Unresolved,
    };
    let session_id = expected_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| rollout_session_id(path))
        .or_else(|| {
            header
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        });
    let Some(session_id) = session_id else {
        return RolloutClassification::Unresolved;
    };
    RolloutClassification::Interactive(CodexCandidate {
        session_id,
        rollout_path: canonical,
        codex_home: codex_home.to_path_buf(),
    })
}

pub(crate) fn dedup_candidates(candidates: &[CodexCandidate]) -> Vec<CodexCandidate> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for c in candidates {
        let key = c.session_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if seen.insert(key) {
            out.push(c.clone());
        }
    }
    out
}

fn union_candidates(a: &[CodexCandidate], b: &[CodexCandidate]) -> Vec<CodexCandidate> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for c in a.iter().chain(b.iter()) {
        let key = c.session_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if seen.insert(key) {
            out.push(c.clone());
        }
    }
    out
}

fn read_rollout_bounded(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= MAX_ROLLOUT_READ_BYTES {
        let mut s = String::new();
        file.read_to_string(&mut s).ok()?;
        return Some(s);
    }
    file.seek(SeekFrom::Start(len - MAX_ROLLOUT_READ_BYTES))
        .ok()?;
    let mut buf = Vec::with_capacity(MAX_ROLLOUT_READ_BYTES as usize);
    file.read_to_end(&mut buf).ok()?;
    let raw = String::from_utf8_lossy(&buf);
    if let Some((_, rest)) = raw.split_once('\n') {
        Some(rest.to_string())
    } else {
        Some(raw.into_owned())
    }
}

/// Strips common ANSI/VT escape sequences so token normalization is not polluted by color codes.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\u{07}' {
                        break;
                    }
                    if next == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            Some(_) => {}
            None => break,
        }
    }
    out
}

/// Common English/template words that must not be treated as distinctive tokens on their own.
const COMMON_SHORT_TOKENS: &[&str] = &[
    "anything",
    "assistant",
    "complete",
    "completed",
    "conversation",
    "continue",
    "describe",
    "everyone",
    "following",
    "important",
    "instructed",
    "instructions",
    "language",
    "messages",
    "original",
    "otherwise",
    "password",
    "previous",
    "provided",
    "question",
    "questions",
    "remember",
    "response",
    "sentence",
    "something",
    "terminal",
];

fn is_common_short_token(key: &str) -> bool {
    COMMON_SHORT_TOKENS.contains(&key)
}

struct TokenKeys {
    all: HashSet<String>,
    significant: Vec<String>,
}

fn flush_token_run(
    run: &mut String,
    all: &mut HashSet<String>,
    significant: &mut Vec<String>,
    seen_significant: &mut HashSet<String>,
) {
    if run.is_empty() {
        return;
    }
    let key: String = run
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase();
    run.clear();
    let len = key.chars().count();
    if len < 2 {
        return;
    }
    if len >= 8
        && key.chars().any(|c| c.is_alphabetic())
        && !is_common_short_token(&key)
        && seen_significant.insert(key.clone())
    {
        significant.push(key.clone());
    }
    all.insert(key);
}

fn token_keys(texts: &[String]) -> TokenKeys {
    let mut all = HashSet::new();
    let mut significant = Vec::new();
    let mut seen_significant = HashSet::new();
    for raw in texts {
        let cleaned = strip_ansi(raw);
        let mut run = String::new();
        for ch in cleaned.chars() {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                run.push(ch);
            } else {
                flush_token_run(&mut run, &mut all, &mut significant, &mut seen_significant);
            }
        }
        flush_token_run(&mut run, &mut all, &mut significant, &mut seen_significant);
    }
    TokenKeys { all, significant }
}

fn normalized_alnum_lower(text: &str) -> String {
    normalize_display(&strip_ansi(text)).to_lowercase()
}

/// Extracts only visible user/assistant message text from a bounded rollout (ignores tools,
/// system notices, environment context, and failed turns).
fn rollout_message_texts(rollout: &str) -> Vec<String> {
    let mut out = Vec::new();
    for turn in parse_codex_transcript(rollout, usize::MAX) {
        // `TurnRole` in this workspace only has User and Assistant variants.
        for part in turn.parts {
            if let ConversationPart::Text { text, failed, .. } = part
                && failed != Some(true)
                && !text.trim().is_empty()
            {
                out.push(text);
            }
        }
    }
    out
}

fn short_token_profiles(inputs: &[Candidate]) -> Vec<(String, TokenKeys)> {
    inputs
        .iter()
        .map(|candidate| {
            let texts = rollout_message_texts(&candidate.text);
            (candidate.path.clone(), token_keys(&texts))
        })
        .collect()
}

/// Strict unique short-text fallback: selects at most one candidate whose *distinctive*
/// (not shared with any sibling candidate) significant token is visible on the current screen.
fn match_short_distinctive_candidates(screen: &str, inputs: &[Candidate]) -> Option<String> {
    if inputs.is_empty() || screen.trim().is_empty() || codex_start_screen_unused(screen) {
        return None;
    }
    let screen_norm = normalized_alnum_lower(screen);
    if screen_norm.is_empty() {
        return None;
    }
    let profiles = short_token_profiles(inputs);
    let mut matched: Option<String> = None;
    for (index, (path, keys)) in profiles.iter().enumerate() {
        let hit = keys.significant.iter().any(|token| {
            let shared = profiles
                .iter()
                .enumerate()
                .any(|(other, (_, other_keys))| other != index && other_keys.all.contains(token));
            !shared && screen_norm.contains(token)
        });
        if !hit {
            continue;
        }
        if matched.is_some() {
            return None;
        }
        matched = Some(path.clone());
    }
    matched
}

fn screen_matches_single_candidate_short_tokens(screen: &str, rollout_text: &str) -> bool {
    if screen.trim().is_empty() || codex_start_screen_unused(screen) {
        return false;
    }
    let screen_norm = normalized_alnum_lower(screen);
    if screen_norm.chars().count() < 8 {
        return false;
    }
    let texts = rollout_message_texts(rollout_text);
    let keys = token_keys(&texts);
    keys.significant
        .iter()
        .any(|token| screen_norm.contains(token))
}

fn match_candidate_against_screen(
    screen: &str,
    match_inputs: &[Candidate],
    short_inputs: &[ShortCandidate],
) -> Option<String> {
    let empty_scrutinized = HashSet::new();
    let empty_said = HashMap::new();
    match_codex_transcript(
        screen,
        match_inputs,
        &empty_scrutinized,
        &empty_said,
        false,
        None,
    )
    .or_else(|| {
        match_codex_transcript(
            screen,
            match_inputs,
            &empty_scrutinized,
            &empty_said,
            true,
            None,
        )
    })
    .or_else(|| match_short_codex_answers(screen, short_inputs))
}

/// Disambiguates `>= 2` live rollout candidates for a single pane against the pane's current
/// visible terminal screen. Returns `Some` only when `match_codex_transcript` uniquely selects
/// one candidate.
#[must_use]
pub fn disambiguate_candidates_with_screen(
    screen: &str,
    candidates: &[CodexCandidate],
) -> Option<CodexCandidate> {
    if screen.trim().is_empty() || codex_start_screen_unused(screen) || candidates.len() < 2 {
        return None;
    }
    let mut match_inputs = Vec::new();
    let mut by_path: HashMap<String, CodexCandidate> = HashMap::new();
    for cand in candidates.iter().take(MAX_SCREEN_DISAMBIGUATION_CANDIDATES) {
        let Some(text) = read_rollout_bounded(&cand.rollout_path) else {
            continue;
        };
        let path_str = cand.rollout_path.to_string_lossy().into_owned();
        by_path.insert(path_str.clone(), cand.clone());
        match_inputs.push(Candidate {
            path: path_str,
            text,
        });
    }
    if match_inputs.len() < 2 {
        return None;
    }
    let short_inputs: Vec<ShortCandidate> = match_inputs
        .iter()
        .map(|c| ShortCandidate {
            path: c.path.clone(),
            text: c.text.clone(),
            cut: false,
        })
        .collect();
    let matched_path = match_candidate_against_screen(screen, &match_inputs, &short_inputs)
        .or_else(|| match_short_distinctive_candidates(screen, &match_inputs))?;
    by_path.remove(&matched_path)
}

/// Verifies that a single candidate's transcript actually matches the visible screen. Used when
/// a live open fd conflicts with an old label/argv hint and there is no second resolvable
/// candidate to compare against.
#[must_use]
pub fn screen_matches_single_candidate(screen: &str, candidate: &CodexCandidate) -> bool {
    if screen.trim().is_empty() || codex_start_screen_unused(screen) {
        return false;
    }
    let Some(text) = read_rollout_bounded(&candidate.rollout_path) else {
        return false;
    };
    let path_str = candidate.rollout_path.to_string_lossy().into_owned();
    let match_inputs = [Candidate {
        path: path_str.clone(),
        text: text.clone(),
    }];
    let short_inputs = [ShortCandidate {
        path: path_str.clone(),
        text: text.clone(),
        cut: false,
    }];
    if match_candidate_against_screen(screen, &match_inputs, &short_inputs).as_deref()
        == Some(path_str.as_str())
    {
        return true;
    }
    screen_matches_single_candidate_short_tokens(screen, &text)
}

/// Core `Evidence -> Session ID` decision function with unresolved-evidence awareness.
#[must_use]
pub fn decide_codex_binding_with_evidence(
    evidence: &CodexBindingEvidence,
    screen_text: Option<&str>,
) -> CodexBindingOutcome {
    if evidence.unresolved_open > 0 || evidence.unresolved_app_server > 0 {
        return CodexBindingOutcome::Ambiguous {
            reason: "unresolved_live_evidence",
            needs_screen: false,
        };
    }
    decide_codex_binding(
        &evidence.open_candidates,
        &evidence.app_server_candidates,
        screen_text,
    )
}

/// Core `Evidence -> Session ID` decision function.
///
/// Rules:
/// 1. No live candidates from either open rollout fds or private app-server -> `NoLiveEvidence`.
/// 2. Single source yields exactly 1 candidate -> `Proven` (with that source).
/// 3. Both sources yield 1 candidate and they agree -> `Proven`.
/// 4. Both sources yield 1 candidate and they disagree -> conflict! Disambiguate with visible
///    screen if available; otherwise `Ambiguous { reason: "conflicting_live_evidence" }`.
/// 5. Union has `>= 2` candidates -> require visible screen matching:
///    - If screen is a fresh unused Codex start screen (e.g., immediately after `/new`),
///      return `Ambiguous { reason: "unused_start_screen", needs_screen: false }` (fail-closed).
///    - If screen uniquely matches one candidate -> `Proven(..., ScreenMatchedCandidate)`.
///    - Otherwise -> `Ambiguous`.
#[must_use]
pub fn decide_codex_binding(
    open_candidates: &[CodexCandidate],
    app_server_candidates: &[CodexCandidate],
    screen_text: Option<&str>,
) -> CodexBindingOutcome {
    let open = dedup_candidates(open_candidates);
    let served = dedup_candidates(app_server_candidates);

    if open.is_empty() && served.is_empty() {
        return CodexBindingOutcome::NoLiveEvidence;
    }

    if open.len() == 1 && served.is_empty() {
        let c = &open[0];
        return CodexBindingOutcome::Proven(CodexBindingProof {
            session_id: c.session_id.clone(),
            rollout_path: c.rollout_path.clone(),
            codex_home: c.codex_home.clone(),
            source: CodexEvidenceSource::UniqueOpenRolloutFd,
        });
    }

    if served.len() == 1 && open.is_empty() {
        let c = &served[0];
        return CodexBindingOutcome::Proven(CodexBindingProof {
            session_id: c.session_id.clone(),
            rollout_path: c.rollout_path.clone(),
            codex_home: c.codex_home.clone(),
            source: CodexEvidenceSource::PrivateAppServerUniqueThread,
        });
    }

    if open.len() == 1 && served.len() == 1 {
        if open[0]
            .session_id
            .eq_ignore_ascii_case(&served[0].session_id)
        {
            let c = &served[0];
            return CodexBindingOutcome::Proven(CodexBindingProof {
                session_id: c.session_id.clone(),
                rollout_path: c.rollout_path.clone(),
                codex_home: c.codex_home.clone(),
                source: CodexEvidenceSource::PrivateAppServerUniqueThread,
            });
        }
        // Explicit conflict between open fd and private app-server.
        let combined = union_candidates(&open, &served);
        return match screen_text {
            Some(screen) => {
                if codex_start_screen_unused(screen) {
                    CodexBindingOutcome::Ambiguous {
                        reason: "unused_start_screen",
                        needs_screen: false,
                    }
                } else if let Some(matched) = disambiguate_candidates_with_screen(screen, &combined)
                {
                    CodexBindingOutcome::Proven(CodexBindingProof {
                        session_id: matched.session_id,
                        rollout_path: matched.rollout_path,
                        codex_home: matched.codex_home,
                        source: CodexEvidenceSource::ScreenMatchedCandidate,
                    })
                } else {
                    CodexBindingOutcome::Ambiguous {
                        reason: "conflicting_live_evidence",
                        needs_screen: false,
                    }
                }
            }
            None => CodexBindingOutcome::Ambiguous {
                reason: "conflicting_live_evidence",
                needs_screen: true,
            },
        };
    }

    // Multiple live candidates across open fds and/or private app-server.
    let combined = union_candidates(&served, &open);
    match screen_text {
        Some(screen) => {
            if codex_start_screen_unused(screen) {
                CodexBindingOutcome::Ambiguous {
                    reason: "unused_start_screen",
                    needs_screen: false,
                }
            } else if let Some(matched) = disambiguate_candidates_with_screen(screen, &combined) {
                CodexBindingOutcome::Proven(CodexBindingProof {
                    session_id: matched.session_id,
                    rollout_path: matched.rollout_path,
                    codex_home: matched.codex_home,
                    source: CodexEvidenceSource::ScreenMatchedCandidate,
                })
            } else {
                CodexBindingOutcome::Ambiguous {
                    reason: "multiple_candidates_unmatched",
                    needs_screen: false,
                }
            }
        }
        None => CodexBindingOutcome::Ambiguous {
            reason: "multiple_candidates_no_screen",
            needs_screen: true,
        },
    }
}

// -----------------------------------------------------------------------------
// One-shot RFC 6455 WebSocket-over-UDS client for private `codex app-server`
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppServerQueryError {
    SocketMissing,
    ConnectFailed,
    Io,
    Timeout,
    Protocol,
    RpcError,
    ResponseTooLarge,
    FrameTooLarge,
}

/// Bounded `thread/read` result for a loaded thread id that has no rollout on disk.
#[derive(Debug, Clone, PartialEq)]
pub enum ThreadReadOutcome {
    /// Thread metadata object (from `result.thread` or `result`).
    Thread(Value),
    /// JSON-RPC error explicitly reporting that the thread is no longer loaded (`-32600`).
    StaleNotLoaded,
}

/// Outcome of `thread/loaded/list` plus bounded `thread/read` lookups for unresolved ids.
#[derive(Debug, Clone, Default)]
pub struct LoadedThreadsQuery {
    pub ids: Vec<String>,
    pub thread_reads: HashMap<String, ThreadReadOutcome>,
}

/// Classification of thread metadata returned by `thread/read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadReadKind {
    Interactive,
    NonInteractive,
}

/// Maximum number of `thread/read` lookups performed per query to keep latency bounded.
pub const MAX_THREAD_READ_LOOKUPS: usize = 8;

#[must_use]
pub fn thread_id_cache_key(id: &str) -> String {
    id.trim().to_ascii_lowercase()
}

/// Classifies `thread/read` metadata: ephemeral `thread_title`, subagent/non-user thread sources,
/// parent/agent-role threads, and non-cli/vscode sources are non-interactive. Missing fields are
/// treated conservatively as interactive so callers fail closed when no rollout exists.
#[must_use]
pub fn classify_thread_read_metadata(thread: &Value) -> ThreadReadKind {
    let Some(obj) = thread.as_object() else {
        return ThreadReadKind::Interactive;
    };
    if obj.get("ephemeral").and_then(Value::as_bool) == Some(true) {
        return ThreadReadKind::NonInteractive;
    }
    let non_empty = |keys: &[&str]| {
        keys.iter().any(|key| {
            obj.get(*key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        })
    };
    if non_empty(&["parentThreadId", "parent_thread_id"]) {
        return ThreadReadKind::NonInteractive;
    }
    if non_empty(&["agentRole", "agent_role"]) {
        return ThreadReadKind::NonInteractive;
    }
    for key in ["threadSource", "thread_source"] {
        if let Some(value) = obj.get(key)
            && !value.is_null()
            && value.as_str() != Some("user")
        {
            return ThreadReadKind::NonInteractive;
        }
    }
    if let Some(value) = obj.get("source")
        && !value.is_null()
        && !matches!(value.as_str(), Some("cli" | "vscode"))
    {
        return ThreadReadKind::NonInteractive;
    }
    ThreadReadKind::Interactive
}

fn remaining_until(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
}

fn set_deadline_timeouts(
    stream: &UnixStream,
    deadline: Instant,
) -> Result<(), AppServerQueryError> {
    let remaining = remaining_until(deadline).ok_or(AppServerQueryError::Timeout)?;
    stream
        .set_read_timeout(Some(remaining))
        .map_err(|_| AppServerQueryError::Io)?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|_| AppServerQueryError::Io)?;
    Ok(())
}

fn write_all_deadline(
    stream: &mut UnixStream,
    bytes: &[u8],
    deadline: Instant,
) -> Result<(), AppServerQueryError> {
    let mut written = 0usize;
    while written < bytes.len() {
        let remaining = remaining_until(deadline).ok_or(AppServerQueryError::Timeout)?;
        stream
            .set_write_timeout(Some(remaining))
            .map_err(|_| AppServerQueryError::Io)?;
        match stream.write(&bytes[written..]) {
            Ok(0) => return Err(AppServerQueryError::Io),
            Ok(n) => written += n,
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err(AppServerQueryError::Timeout);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err(AppServerQueryError::Io),
        }
    }
    Ok(())
}

fn write_ws_frame(
    stream: &mut UnixStream,
    opcode: u8,
    payload: &[u8],
    deadline: Instant,
) -> Result<(), AppServerQueryError> {
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (idx, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[idx & 3]);
    }
    write_all_deadline(stream, &frame, deadline)
}

fn write_ws_text_frame(
    stream: &mut UnixStream,
    payload: &[u8],
    deadline: Instant,
) -> Result<(), AppServerQueryError> {
    write_ws_frame(stream, 0x1, payload, deadline)
}

/// Attempts to pop one framed WebSocket message from `buf`.
/// Returns `Ok(None)` when more bytes are needed; `Err(())` when a frame is oversized or its
/// length/offset overflows.
pub(crate) fn try_pop_ws_frame(buf: &mut Vec<u8>) -> Result<Option<(u8, Vec<u8>)>, ()> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let opcode = buf[0] & 0x0f;
    let masked = (buf[1] & 0x80) != 0;
    let mut len = usize::from(buf[1] & 0x7f);
    let mut off = 2usize;
    if len == 126 {
        if buf.len() < 4 {
            return Ok(None);
        }
        len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
        off = 4;
    } else if len == 127 {
        if buf.len() < 10 {
            return Ok(None);
        }
        let raw = u64::from_be_bytes([
            buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9],
        ]);
        len = usize::try_from(raw).map_err(|_| ())?;
        off = 10;
    }
    if len > MAX_WS_FRAME_BYTES {
        return Err(());
    }
    let mask_bytes = if masked {
        let mask_end = off.checked_add(4).ok_or(())?;
        if buf.len() < mask_end {
            return Ok(None);
        }
        let m = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
        off = mask_end;
        Some(m)
    } else {
        None
    };
    let frame_end = off.checked_add(len).ok_or(())?;
    if buf.len() < frame_end {
        return Ok(None);
    }
    let mut payload = buf[off..frame_end].to_vec();
    if let Some(m) = mask_bytes {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i & 3];
        }
    }
    buf.drain(..frame_end);
    Ok(Some((opcode, payload)))
}

fn push_unique_thread_id(out: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if !out
        .iter()
        .any(|x| x.eq_ignore_ascii_case(trimmed))
    {
        out.push(trimmed.to_string());
    }
}

fn parse_loaded_thread_ids(result: &Value) -> Result<Vec<String>, AppServerQueryError> {
    let list = if let Some(arr) = result.as_array() {
        arr.as_slice()
    } else if let Some(arr) = result.get("data").and_then(Value::as_array) {
        arr.as_slice()
    } else if let Some(arr) = result.get("threads").and_then(Value::as_array) {
        arr.as_slice()
    } else {
        return Err(AppServerQueryError::Protocol);
    };
    let mut out = Vec::new();
    for entry in list {
        if let Some(s) = entry.as_str() {
            push_unique_thread_id(&mut out, s);
            continue;
        }
        let Some(obj) = entry.as_object() else {
            return Err(AppServerQueryError::Protocol);
        };
        let thread_obj = obj
            .get("thread")
            .and_then(Value::as_object)
            .unwrap_or(obj);
        // Exclude subagent / ephemeral threads from interactive session binding.
        if thread_obj
            .get("ephemeral")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        if thread_obj
            .get("parentThreadId")
            .or_else(|| thread_obj.get("parent_thread_id"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            continue;
        }
        if thread_obj
            .get("agentRole")
            .or_else(|| thread_obj.get("agent_role"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            continue;
        }
        let id = thread_obj
            .get("id")
            .or_else(|| obj.get("threadId"))
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(AppServerQueryError::Protocol)?;
        push_unique_thread_id(&mut out, id);
    }
    Ok(out)
}

fn is_timeout_error(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::WouldBlock
        || err.kind() == std::io::ErrorKind::TimedOut
        || err.raw_os_error() == Some(libc::EAGAIN)
        || err.raw_os_error() == Some(libc::ETIMEDOUT)
}

fn send_thread_read_request(
    stream: &mut UnixStream,
    request_id: u64,
    thread_id: &str,
    deadline: Instant,
) -> Result<(), AppServerQueryError> {
    // Real codex 0.179 app-server uses `threadId` + `includeTurns` (matches repo probes).
    let req = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "thread/read",
        "params": {
            "threadId": thread_id,
            "includeTurns": false
        }
    });
    write_ws_text_frame(stream, req.to_string().as_bytes(), deadline)
}

/// Performs a bounded one-shot `initialize` -> `initialized` -> `thread/loaded/list` query
/// against a pane's private `codex app-server` Unix domain socket.
#[cfg_attr(not(test), allow(dead_code))]
pub fn query_private_app_server_loaded_threads(
    sock_path: &Path,
    timeout: Duration,
) -> Result<Vec<String>, AppServerQueryError> {
    let query =
        query_private_app_server_loaded_threads_with_reads(sock_path, timeout, &mut |_| false)?;
    Ok(query.ids)
}

/// Performs a bounded one-shot `initialize` -> `initialized` -> `thread/loaded/list` query,
/// then (for up to [`MAX_THREAD_READ_LOOKUPS`] ids selected by `needs_thread_read`) walks the
/// same WebSocket-over-UDS connection with `thread/read` (`threadId`, `includeTurns: false`)
/// under the same total deadline.
///
/// `timeout` is an absolute total deadline covering connect, HTTP upgrade, WebSocket frames,
/// and every JSON-RPC round-trip; every socket read/write uses only the remaining budget.
pub fn query_private_app_server_loaded_threads_with_reads(
    sock_path: &Path,
    timeout: Duration,
    needs_thread_read: &mut dyn FnMut(&str) -> bool,
) -> Result<LoadedThreadsQuery, AppServerQueryError> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(AppServerQueryError::Timeout)?;
    if !sock_path.exists() {
        return Err(AppServerQueryError::SocketMissing);
    }
    let mut stream = UnixStream::connect(sock_path).map_err(|err| {
        if is_timeout_error(&err) {
            AppServerQueryError::Timeout
        } else {
            AppServerQueryError::ConnectFailed
        }
    })?;
    set_deadline_timeouts(&stream, deadline)?;

    let handshake = concat!(
        "GET / HTTP/1.1\r\n",
        "Host: localhost\r\n",
        "Upgrade: websocket\r\n",
        "Connection: Upgrade\r\n",
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
        "Sec-WebSocket-Version: 13\r\n",
        "\r\n"
    );
    write_all_deadline(&mut stream, handshake.as_bytes(), deadline)?;

    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut upgraded = false;
    let mut sent_loaded_list = false;
    let mut loaded_ids: Option<Vec<String>> = None;
    let mut thread_reads: HashMap<String, ThreadReadOutcome> = HashMap::new();
    let mut pending_reads: VecDeque<String> = VecDeque::new();
    let mut current_read: Option<(u64, String)> = None;
    let mut next_request_id: u64 = 3;

    for _ in 0..MAX_WS_READ_ITERATIONS {
        let remaining = remaining_until(deadline).ok_or(AppServerQueryError::Timeout)?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|_| AppServerQueryError::Io)?;
        let n = match stream.read(&mut chunk) {
            Ok(0) => return Err(AppServerQueryError::Io),
            Ok(n) => n,
            Err(err) if is_timeout_error(&err) => return Err(AppServerQueryError::Timeout),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(AppServerQueryError::Io),
        };
        let new_len = buf
            .len()
            .checked_add(n)
            .ok_or(AppServerQueryError::ResponseTooLarge)?;
        if new_len > MAX_WS_RESPONSE_BYTES {
            return Err(AppServerQueryError::ResponseTooLarge);
        }
        buf.extend_from_slice(&chunk[..n]);

        if !upgraded {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let header_str = String::from_utf8_lossy(&buf[..pos]);
                let status = header_str
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1));
                if status != Some("101") {
                    return Err(AppServerQueryError::Protocol);
                }
                buf.drain(..pos + 4);
                upgraded = true;
                let init_req = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "clientInfo": {
                            "name": "codinghub-ovisd",
                            "version": "1.0"
                        }
                    }
                });
                write_ws_text_frame(
                    &mut stream,
                    init_req.to_string().as_bytes(),
                    deadline,
                )?;
            } else {
                continue;
            }
        }

        loop {
            let frame = match try_pop_ws_frame(&mut buf) {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(()) => return Err(AppServerQueryError::FrameTooLarge),
            };
            let (opcode, payload) = frame;
            match opcode {
                0x1 => {
                    let Ok(msg) = serde_json::from_slice::<Value>(&payload) else {
                        continue;
                    };
                    let msg_id = msg.get("id").and_then(Value::as_u64);
                    if msg_id == Some(1) && !sent_loaded_list {
                        if msg.get("error").is_some() {
                            return Err(AppServerQueryError::RpcError);
                        }
                        sent_loaded_list = true;
                        let notif = json!({
                            "jsonrpc": "2.0",
                            "method": "initialized"
                        });
                        write_ws_text_frame(
                            &mut stream,
                            notif.to_string().as_bytes(),
                            deadline,
                        )?;
                        let list_req = json!({
                            "jsonrpc": "2.0",
                            "id": 2,
                            "method": "thread/loaded/list",
                            "params": {}
                        });
                        write_ws_text_frame(
                            &mut stream,
                            list_req.to_string().as_bytes(),
                            deadline,
                        )?;
                    } else if msg_id == Some(2) && sent_loaded_list && loaded_ids.is_none() {
                        if msg.get("error").is_some() {
                            return Err(AppServerQueryError::RpcError);
                        }
                        let result = msg.get("result").ok_or(AppServerQueryError::Protocol)?;
                        let ids = parse_loaded_thread_ids(result)?;
                        for id in &ids {
                            if pending_reads.len() >= MAX_THREAD_READ_LOOKUPS {
                                break;
                            }
                            if needs_thread_read(id) {
                                pending_reads.push_back(id.clone());
                            }
                        }
                        if pending_reads.is_empty() {
                            return Ok(LoadedThreadsQuery { ids, thread_reads });
                        }
                        loaded_ids = Some(ids);
                        if let Some(thread_id) = pending_reads.pop_front() {
                            let request_id = next_request_id;
                            next_request_id += 1;
                            send_thread_read_request(
                                &mut stream,
                                request_id,
                                &thread_id,
                                deadline,
                            )?;
                            current_read = Some((request_id, thread_id));
                        }
                    } else if let Some((request_id, thread_id)) = current_read.clone()
                        && msg_id == Some(request_id)
                    {
                        if let Some(error) = msg.get("error") {
                            let message = error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if message.to_ascii_lowercase().contains("thread not loaded") {
                                thread_reads.insert(
                                    thread_id_cache_key(&thread_id),
                                    ThreadReadOutcome::StaleNotLoaded,
                                );
                            } else {
                                return Err(AppServerQueryError::RpcError);
                            }
                        } else {
                            let result = msg.get("result").ok_or(AppServerQueryError::Protocol)?;
                            let thread = result
                                .get("thread")
                                .filter(|value| value.is_object())
                                .unwrap_or(result);
                            if !thread.is_object() {
                                return Err(AppServerQueryError::Protocol);
                            }
                            thread_reads.insert(
                                thread_id_cache_key(&thread_id),
                                ThreadReadOutcome::Thread(thread.clone()),
                            );
                        }
                        if let Some(next_thread_id) = pending_reads.pop_front() {
                            let next_id = next_request_id;
                            next_request_id += 1;
                            send_thread_read_request(
                                &mut stream,
                                next_id,
                                &next_thread_id,
                                deadline,
                            )?;
                            current_read = Some((next_id, next_thread_id));
                        } else {
                            let ids = loaded_ids
                                .take()
                                .ok_or(AppServerQueryError::Protocol)?;
                            return Ok(LoadedThreadsQuery { ids, thread_reads });
                        }
                    }
                }
                0x8 => return Err(AppServerQueryError::Protocol),
                0x9 => {
                    // Reply to WebSocket ping so a live app-server keeps the connection open.
                    write_ws_frame(&mut stream, 0xA, &payload, deadline)?;
                }
                _ => {}
            }
        }
    }
    Err(AppServerQueryError::Timeout)
}

// -----------------------------------------------------------------------------
// Safe per-process caches (short TTL loaded-thread queries + rollout dir index)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct LoadedCacheEntry {
    fetched_at: Instant,
    result: Result<LoadedThreadsQuery, AppServerQueryError>,
}

#[derive(Debug)]
struct RolloutIndex {
    built_at: Instant,
    by_sid: HashMap<String, Vec<PathBuf>>,
    unindexed: Vec<PathBuf>,
}

impl RolloutIndex {
    fn lookup(&self, sid: &str) -> Option<PathBuf> {
        let key = sid.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        if let Some(paths) = self.by_sid.get(&key) {
            let existing: Vec<PathBuf> = paths
                .iter()
                .filter(|p| p.is_file())
                .cloned()
                .collect();
            if let Some(found) = select_latest_rollout(existing) {
                return Some(found);
            }
        }
        let matches: Vec<PathBuf> = self
            .unindexed
            .iter()
            .filter(|p| p.is_file() && codex_rollout_matches_session(p, sid))
            .cloned()
            .collect();
        select_latest_rollout(matches)
    }
}

fn codex_rollout_matches_session(path: &Path, sid: &str) -> bool {
    let sid = sid.trim();
    if sid.is_empty() {
        return false;
    }
    if let Some(thread) = ovis_codex_rollout_parser::rollout_thread(&path.to_string_lossy()) {
        return thread.eq_ignore_ascii_case(sid);
    }
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower_name = name.to_ascii_lowercase();
        let lower_sid = sid.to_ascii_lowercase();
        if let Some(pos) = lower_name.find(&lower_sid) {
            let before_ok = pos == 0 || !lower_name.as_bytes()[pos - 1].is_ascii_alphanumeric();
            let after = pos + lower_sid.len();
            let after_ok = after == lower_name.len()
                || !lower_name.as_bytes()[after].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return true;
            }
        }
    }
    let Ok(Some(header)) = ovis_codex_rollout_parser::rollout_header(path) else {
        return false;
    };
    ["id", "session_id"].iter().any(|key| {
        header
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|value| value.eq_ignore_ascii_case(sid))
    })
}

fn codex_rollout_sort_key(path: &Path) -> (std::time::SystemTime, PathBuf) {
    let mtime = fs::metadata(path)
        .and_then(|meta| meta.modified())
        .unwrap_or(std::time::UNIX_EPOCH);
    (mtime, path.to_path_buf())
}

fn select_latest_rollout(mut paths: Vec<PathBuf>) -> Option<PathBuf> {
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .max_by(|a, b| codex_rollout_sort_key(a).cmp(&codex_rollout_sort_key(b)))
}

fn build_rollout_index(sessions_dir: &Path) -> RolloutIndex {
    let mut by_sid: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut unindexed: Vec<PathBuf> = Vec::new();
    let mut stack = vec![sessions_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let mut indexed = false;
            if let Some(thread) = ovis_codex_rollout_parser::rollout_thread(&path.to_string_lossy())
            {
                by_sid
                    .entry(thread.trim().to_ascii_lowercase())
                    .or_default()
                    .push(path.clone());
                indexed = true;
            } else if let Ok(Some(header)) = ovis_codex_rollout_parser::rollout_header(&path) {
                let id = ["id", "session_id"].iter().find_map(|key| {
                    header
                        .get(*key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                });
                if let Some(id) = id {
                    by_sid.entry(id.to_ascii_lowercase()).or_default().push(path.clone());
                    indexed = true;
                }
            }
            if !indexed {
                unindexed.push(path);
            }
        }
    }
    RolloutIndex {
        built_at: Instant::now(),
        by_sid,
        unindexed,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub struct CodexBindingCacheStats {
    pub loaded_queries: u64,
    pub loaded_cache_hits: u64,
    pub dir_scans: u64,
    pub index_hits: u64,
}

/// Per-process-hub cache shared across chat polls:
/// - `thread/loaded/list` per Unix socket with a short TTL and per-socket serialization
///   (concurrent requests coalesce onto one query);
/// - recursive `sessions` directory index with a longer TTL and single refresh on miss.
#[derive(Debug, Default)]
pub struct CodexBindingCache {
    loaded: Mutex<HashMap<PathBuf, LoadedCacheEntry>>,
    loaded_locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    indexes: Mutex<HashMap<PathBuf, RolloutIndex>>,
    index_locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    loaded_queries: AtomicU64,
    loaded_cache_hits: AtomicU64,
    dir_scans: AtomicU64,
    index_hits: AtomicU64,
}

impl CodexBindingCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn stats(&self) -> CodexBindingCacheStats {
        CodexBindingCacheStats {
            loaded_queries: self.loaded_queries.load(Ordering::Relaxed),
            loaded_cache_hits: self.loaded_cache_hits.load(Ordering::Relaxed),
            dir_scans: self.dir_scans.load(Ordering::Relaxed),
            index_hits: self.index_hits.load(Ordering::Relaxed),
        }
    }

    fn socket_lock(&self, key: &Path) -> Arc<Mutex<()>> {
        let mut locks = self
            .loaded_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            locks
                .entry(key.to_path_buf())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn index_lock(&self, key: &Path) -> Arc<Mutex<()>> {
        let mut locks = self
            .index_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            locks
                .entry(key.to_path_buf())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Cached `thread/loaded/list` query (plus bounded `thread/read` classification for ids
    /// selected by `needs_thread_read`). Concurrent callers for the same socket serialize on a
    /// per-socket lock and the second caller reuses the first caller's fresh result.
    pub fn query_loaded_threads_resolved(
        &self,
        sock_path: &Path,
        timeout: Duration,
        needs_thread_read: &mut dyn FnMut(&str) -> bool,
    ) -> Result<LoadedThreadsQuery, AppServerQueryError> {
        let key = sock_path.to_path_buf();
        let lock = self.socket_lock(&key);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let guard = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get(&key)
                && entry.fetched_at.elapsed() < LOADED_THREADS_CACHE_TTL
            {
                self.loaded_cache_hits.fetch_add(1, Ordering::Relaxed);
                return entry.result.clone();
            }
        }
        let result = query_private_app_server_loaded_threads_with_reads(
            sock_path,
            timeout,
            needs_thread_read,
        );
        self.loaded_queries.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            key,
            LoadedCacheEntry {
                fetched_at: Instant::now(),
                result: result.clone(),
            },
        );
        result
    }

    /// Looks up a rollout for `sid` under `sessions_dir` using the cached recursive index.
    /// Missing ids trigger one immediate rebuild so newly created rollout files are found.
    pub fn find_rollout_for_session(&self, sessions_dir: &Path, sid: &str) -> Option<PathBuf> {
        self.find_rollout_for_session_inner(sessions_dir, sid, true)
    }

    /// Same lookup without the miss-triggered rebuild: used while deciding whether a loaded
    /// thread id needs `thread/read` so recurring ephemeral/stale ids do not rescan the tree.
    pub fn find_rollout_for_session_cached(
        &self,
        sessions_dir: &Path,
        sid: &str,
    ) -> Option<PathBuf> {
        self.find_rollout_for_session_inner(sessions_dir, sid, false)
    }

    fn find_rollout_for_session_inner(
        &self,
        sessions_dir: &Path,
        sid: &str,
        refresh_on_miss: bool,
    ) -> Option<PathBuf> {
        if sid.trim().is_empty() || !sessions_dir.is_dir() {
            return None;
        }
        let key = fs::canonicalize(sessions_dir).unwrap_or_else(|_| sessions_dir.to_path_buf());
        let lock = self.index_lock(&key);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        let mut built_now = false;
        {
            let mut indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
            let expired = indexes
                .get(&key)
                .is_none_or(|idx| idx.built_at.elapsed() >= ROLLOUT_INDEX_CACHE_TTL);
            if expired {
                indexes.insert(key.clone(), build_rollout_index(sessions_dir));
                self.dir_scans.fetch_add(1, Ordering::Relaxed);
                built_now = true;
            }
        }
        let cached = {
            let indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
            indexes.get(&key).and_then(|idx| idx.lookup(sid))
        };
        if cached.is_some() {
            if !built_now {
                self.index_hits.fetch_add(1, Ordering::Relaxed);
            }
            return cached;
        }
        if refresh_on_miss && !built_now {
            // New rollout likely landed since the last scan: refresh once and retry.
            let rebuilt = build_rollout_index(sessions_dir);
            self.dir_scans.fetch_add(1, Ordering::Relaxed);
            let found = rebuilt.lookup(sid);
            let mut indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
            indexes.insert(key, rebuilt);
            return found;
        }
        None
    }
}
