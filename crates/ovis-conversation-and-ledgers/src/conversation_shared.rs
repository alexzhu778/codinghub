//! Port of `ovis/server/conversation-shared.ts`.

use std::cell::RefCell;
use std::fs::{File, Metadata, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::protocol::{ConversationMetadata, ConversationTurn, TurnRole};

/// Maximum bytes read per transcript page (16 MiB).
pub const TRANSCRIPT_WINDOW_BYTES: usize = 16 * 1024 * 1024;

pub const COPILOT_STORE_DIAGNOSTICS: &[&str] = &[
    "copilot_store_unproved",
    "copilot_process_unproved",
    "copilot_reader_capacity",
    "copilot_log_unreadable",
    "copilot_log_missing",
    "copilot_log_ambiguous",
    "copilot_log_replaced",
    "copilot_log_truncated",
    "copilot_log_gap",
    "copilot_log_metadata_changed",
    "copilot_log_rewritten",
    "copilot_log_limit",
    "copilot_log_read_raced",
    "copilot_log_partial",
    "copilot_session_unregistered",
    "copilot_marker_unreadable",
    "copilot_marker_missing",
    "copilot_marker_ambiguous",
    "copilot_session_directory_unproved",
];

pub const COPILOT_UNAVAILABLE_REASONS: &[&str] = &[
    "copilot_store_unproved",
    "copilot_process_unproved",
    "copilot_reader_capacity",
    "copilot_log_unreadable",
    "copilot_log_missing",
    "copilot_log_ambiguous",
    "copilot_log_replaced",
    "copilot_log_truncated",
    "copilot_log_gap",
    "copilot_log_metadata_changed",
    "copilot_log_rewritten",
    "copilot_log_limit",
    "copilot_log_read_raced",
    "copilot_log_partial",
    "copilot_session_unregistered",
    "copilot_marker_unreadable",
    "copilot_marker_missing",
    "copilot_marker_ambiguous",
    "copilot_session_directory_unproved",
    "copilot_report_invalid",
    "copilot_process_lookup_failed",
    "copilot_process_set_unproved",
    "copilot_peer_process_replaced",
    "copilot_handoff_unproved",
    "copilot_peer_conflict",
    "copilot_foreground_unproved",
    "copilot_resume_unproved",
    "copilot_report_missing",
    "copilot_report_mismatch",
    "copilot_transcript_unreadable",
    "copilot_api_unsupported_platform",
    "copilot_api_process_unproved",
    "copilot_api_endpoint_unproved",
    "copilot_api_process_changed",
    "copilot_api_rpc_failed",
    "copilot_api_rpc_timeout",
    "copilot_api_malformed_rpc",
    "copilot_api_rpc_rejected",
    "copilot_api_unsupported_protocol",
    "copilot_api_foreground_changed",
    "copilot_api_no_foreground",
    "copilot_api_transcript_unproved",
];

const COPILOT_SETTLED: &[&str] = &[
    "copilot_session_unregistered",
    "copilot_peer_conflict",
    "copilot_report_mismatch",
    "copilot_api_no_foreground",
    "copilot_api_foreground_changed",
    "copilot_api_unsupported_protocol",
];

pub const UNAVAILABLE_DIAGNOSTICS: &[&str] = &[
    "copilot_store_unproved",
    "copilot_process_unproved",
    "copilot_reader_capacity",
    "copilot_log_unreadable",
    "copilot_log_missing",
    "copilot_log_ambiguous",
    "copilot_log_replaced",
    "copilot_log_truncated",
    "copilot_log_gap",
    "copilot_log_metadata_changed",
    "copilot_log_rewritten",
    "copilot_log_limit",
    "copilot_log_read_raced",
    "copilot_log_partial",
    "copilot_session_unregistered",
    "copilot_marker_unreadable",
    "copilot_marker_missing",
    "copilot_marker_ambiguous",
    "copilot_session_directory_unproved",
    "copilot_report_invalid",
    "copilot_process_lookup_failed",
    "copilot_process_set_unproved",
    "copilot_peer_process_replaced",
    "copilot_handoff_unproved",
    "copilot_peer_conflict",
    "copilot_foreground_unproved",
    "copilot_resume_unproved",
    "copilot_report_missing",
    "copilot_report_mismatch",
    "copilot_transcript_unreadable",
    "copilot_api_unsupported_platform",
    "copilot_api_process_unproved",
    "copilot_api_endpoint_unproved",
    "copilot_api_process_changed",
    "copilot_api_rpc_failed",
    "copilot_api_rpc_timeout",
    "copilot_api_malformed_rpc",
    "copilot_api_rpc_rejected",
    "copilot_api_unsupported_protocol",
    "copilot_api_foreground_changed",
    "copilot_api_no_foreground",
    "copilot_api_transcript_unproved",
    "agent_cwd_missing",
    "devin_current_session_unverified",
];

#[must_use]
pub fn copilot_recoverable(diagnostic: Option<&str>) -> bool {
    match diagnostic {
        Some(d) => d.starts_with("copilot_") && !COPILOT_SETTLED.contains(&d),
        None => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{reason}")]
pub struct ConversationUnavailable {
    pub reason: String,
    pub screen: Option<ConversationMetadata>,
    pub diagnostic: Option<String>,
    pub hint: Option<String>,
}

impl ConversationUnavailable {
    #[must_use]
    pub fn new(
        reason: impl Into<String>,
        screen: Option<ConversationMetadata>,
        diagnostic: Option<String>,
        hint: Option<String>,
    ) -> Self {
        Self {
            reason: reason.into(),
            screen,
            diagnostic,
            hint,
        }
    }
}

#[must_use]
pub fn unavailable_reason(error: &ConversationUnavailable) -> Option<&'static str> {
    if error.diagnostic.as_deref() == Some("agent_cwd_missing") {
        return Some("no_folder");
    }
    if error.diagnostic.is_some() {
        return None;
    }
    match error.reason.as_str() {
        "no_session_id" | "no_session_path" => Some("not_found"),
        "no_recognized_transcript" => Some("no_reader"),
        "transcript_missing" | "transcript_unreadable" | "branch_unreadable" => Some("unreadable"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("The conversation could not be read; try again shortly.")]
pub struct ConversationReadPending;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationNotStarted {
    pub session_id: String,
    pub source: String,
    pub identity: String,
}

impl std::fmt::Display for ConversationNotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session_not_written")
    }
}

impl std::error::Error for ConversationNotStarted {}

impl ConversationNotStarted {
    #[must_use]
    pub fn new(
        session_id: impl Into<String>,
        source: Option<String>,
        identity: Option<String>,
    ) -> Self {
        let session_id = session_id.into();
        let identity = identity.unwrap_or_else(|| session_id.clone());
        let source = source.unwrap_or_else(|| "omp-transcript".to_string());
        Self {
            session_id,
            source,
            identity,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the conversation's transcript changed; reload it from its newest turns")]
pub struct HistoryChanged;

#[derive(Debug, Error)]
pub enum OpenBoundError {
    #[error(transparent)]
    Pending(#[from] ConversationReadPending),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// A device or inode value as reported by either a 64-bit unsigned/signed bigint stat or an IEEE-754 number stat.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum FileIdValue {
    Unsigned(u64),
    Signed(i64),
    Float(f64),
}

impl FileIdValue {
    #[must_use]
    pub const fn from_u64(v: u64) -> Self {
        Self::Unsigned(v)
    }

    #[must_use]
    pub const fn from_i64(v: i64) -> Self {
        Self::Signed(v)
    }

    #[must_use]
    pub const fn from_f64(v: f64) -> Self {
        Self::Float(v)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FileIdentity {
    pub dev: FileIdValue,
    pub ino: FileIdValue,
}

impl FileIdentity {
    #[must_use]
    pub const fn new(dev: FileIdValue, ino: FileIdValue) -> Self {
        Self { dev, ino }
    }

    #[cfg(unix)]
    #[must_use]
    pub fn from_metadata(meta: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: FileIdValue::Unsigned(meta.dev()),
            ino: FileIdValue::Unsigned(meta.ino()),
        }
    }
}

#[must_use]
fn same_id_value(a: FileIdValue, b: FileIdValue) -> bool {
    let norm = |v: FileIdValue| match v {
        FileIdValue::Signed(s) => FileIdValue::Unsigned(s as u64),
        other => other,
    };
    match (norm(a), norm(b)) {
        (FileIdValue::Unsigned(l), FileIdValue::Unsigned(r)) => l == r,
        (FileIdValue::Unsigned(l), FileIdValue::Float(r)) => (l as f64) == r,
        (FileIdValue::Float(l), FileIdValue::Unsigned(r)) => l == (r as f64),
        (FileIdValue::Float(l), FileIdValue::Float(r)) => l == r,
        // Signed is normalized to Unsigned above.
        _ => false,
    }
}

#[must_use]
pub fn same_file(identity: FileIdentity, opened: FileIdentity) -> bool {
    same_id_value(identity.dev, opened.dev) && same_id_value(identity.ino, opened.ino)
}

type BoundMap = IndexMap<PathBuf, FileIdentity>;

thread_local! {
    static BOUND_FILES: RefCell<Option<BoundMap>> = const { RefCell::new(None) };
}

struct RestoreBoundGuard {
    outer: Option<BoundMap>,
}

impl Drop for RestoreBoundGuard {
    fn drop(&mut self) {
        let outer = self.outer.take();
        BOUND_FILES.with(|cell| {
            *cell.borrow_mut() = outer;
        });
    }
}

/// Runs `read` with the given `(path, identity)` bindings added on top of any active bindings.
/// Existing bindings for the same path take precedence (first binding wins).
pub fn read_bound<T>(files: &[(PathBuf, FileIdentity)], read: impl FnOnce() -> T) -> T {
    let outer = BOUND_FILES.with(|cell| cell.borrow_mut().take());
    let next = outer.clone().unwrap_or_default();
    BOUND_FILES.with(|cell| {
        *cell.borrow_mut() = Some(next);
    });
    let _guard = RestoreBoundGuard { outer };
    for (path, identity) in files {
        bind_file(path, *identity);
    }
    read()
}

/// A saved file-binding scope that can be re-entered across interleaved steps without leaking
/// bindings between concurrent lookups (Rust equivalent of TS `boundSteps`).
#[derive(Debug, Clone)]
pub struct BoundScope {
    bound: BoundMap,
}

impl BoundScope {
    #[must_use]
    pub fn new(files: &[(PathBuf, FileIdentity)]) -> Self {
        let bound = read_bound(files, || {
            BOUND_FILES.with(|cell| cell.borrow().clone().unwrap_or_default())
        });
        Self { bound }
    }

    /// Runs a single step with this scope's exact binding table active, restoring whatever
    /// outer binding table was active when the step returns (or unwinds).
    pub fn step<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let outer = BOUND_FILES.with(|cell| cell.borrow_mut().take());
        let active = std::mem::take(&mut self.bound);
        BOUND_FILES.with(|cell| {
            *cell.borrow_mut() = Some(active);
        });
        struct StepGuard<'a> {
            scope: &'a mut BoundMap,
            outer: Option<BoundMap>,
        }
        impl Drop for StepGuard<'_> {
            fn drop(&mut self) {
                let updated = BOUND_FILES.with(|cell| cell.borrow_mut().take());
                if let Some(map) = updated {
                    *self.scope = map;
                }
                let outer = self.outer.take();
                BOUND_FILES.with(|cell| {
                    *cell.borrow_mut() = outer;
                });
            }
        }
        let _guard = StepGuard {
            scope: &mut self.bound,
            outer,
        };
        f()
    }
}

/// Binds `path` to `identity` inside the currently active `read_bound` scope if not already bound.
pub fn bind_file(path: &Path, identity: FileIdentity) {
    BOUND_FILES.with(|cell| {
        if let Some(map) = cell.borrow_mut().as_mut()
            && !map.contains_key(path)
        {
            map.insert(path.to_path_buf(), identity);
        }
    });
}

/// Refuses `opened` when `path` is bound to another file identity in the current scope.
pub fn check_bound_file(path: &Path, opened: FileIdentity) -> Result<(), ConversationReadPending> {
    BOUND_FILES.with(|cell| {
        if let Some(map) = cell.borrow().as_ref()
            && let Some(identity) = map.get(path)
            && !same_file(*identity, opened)
        {
            return Err(ConversationReadPending);
        }
        Ok(())
    })
}

/// Refuses `file` opened from `path` when `path` is bound to another file in the current scope.
#[cfg(unix)]
pub fn check_bound(path: &Path, file: &File) -> Result<(), OpenBoundError> {
    let is_bound = BOUND_FILES.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|map| map.contains_key(path))
    });
    if is_bound {
        let meta = file.metadata()?;
        check_bound_file(path, FileIdentity::from_metadata(&meta))?;
    }
    Ok(())
}

/// Opens `path` read-only with `O_NONBLOCK | O_NOFOLLOW` and verifies it matches any active binding for `path`.
#[cfg(unix)]
pub fn open_bound(path: &Path) -> Result<File, OpenBoundError> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    check_bound(path, &file)?;
    Ok(file)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbandonedBranches {
    pub count: usize,
    pub branches: usize,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecognizedConversation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    pub source: String,
    pub turns: Vec<ConversationTurn>,
    pub metadata: ConversationMetadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen: Option<bool>,
    pub cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abandoned: Option<AbandonedBranches>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_bytes: Option<u64>,
    pub history_id: String,
    pub version: String,
}

static PROCESS_VERSION: OnceLock<String> = OnceLock::new();

fn process_version() -> &'static str {
    PROCESS_VERSION.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u128, |d| d.as_nanos());
        let pid = std::process::id();
        let mut hasher = Sha256::new();
        hasher.update(format!("ovis-proc:{pid}:{nanos}"));
        let digest = hasher.finalize();
        format!(
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]),
            u16::from_be_bytes([digest[4], digest[5]]),
            u16::from_be_bytes([digest[6], digest[7]]),
            u16::from_be_bytes([digest[8], digest[9]]),
            u64::from_be_bytes([
                0, 0, digest[10], digest[11], digest[12], digest[13], digest[14], digest[15]
            ]),
        )
    })
}

/// Deterministic version computation using an explicit process version salt.
#[must_use]
pub fn answer_version_with_salt(salt: &str, key: &str, signature: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(salt.as_bytes());
    hasher.update(b"\0");
    hasher.update(key.as_bytes());
    hasher.update(b"\0");
    hasher.update(signature.as_bytes());
    let encoded = URL_SAFE_NO_PAD.encode(hasher.finalize());
    encoded.chars().take(22).collect()
}

#[must_use]
pub fn answer_version(key: &str, signature: &str) -> String {
    answer_version_with_salt(process_version(), key, signature)
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConversationPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct PaginateTurnsOptions<'a> {
    pub source: String,
    pub turns: &'a [ConversationTurn],
    pub history: &'a str,
    pub metadata: ConversationMetadata,
    pub text_digest: &'a str,
    pub page: ConversationPage,
    pub default_window: usize,
    pub supports_prompts: bool,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn paginate_turns(
    options: PaginateTurnsOptions<'_>,
) -> Result<RecognizedConversation, HistoryChanged> {
    let PaginateTurnsOptions {
        source,
        turns,
        history,
        metadata,
        text_digest,
        page,
        default_window,
        supports_prompts,
    } = options;

    let make_cursor = |index: usize| -> String {
        let json = serde_json::to_string(&turns[..index]).unwrap_or_default();
        let hex = sha256_hex(json.as_bytes());
        format!("{history}:{index}:{}", &hex[..16])
    };

    let parse_cursor = |value: Option<&str>, fallback: usize| -> Result<usize, HistoryChanged> {
        let Some(v) = value else {
            return Ok(fallback);
        };
        let mut parts = v.split(':');
        let _ = parts.next();
        let Some(idx_str) = parts.next() else {
            return Err(HistoryChanged);
        };
        let Ok(index) = idx_str.parse::<usize>() else {
            return Err(HistoryChanged);
        };
        if index > turns.len() || v != make_cursor(index) {
            return Err(HistoryChanged);
        }
        Ok(index)
    };

    let end = parse_cursor(page.before.as_deref(), turns.len())?;
    let since = parse_cursor(page.since.as_deref(), 0)?;
    let mut back = since.max(end.saturating_sub(default_window));

    if supports_prompts
        && let Some(prompts) = page.prompts
        && prompts.is_finite()
    {
        let floored = prompts.floor();
        let clamped = floored.clamp(1.0, default_window as f64) as usize;
        back = since;
        let mut users = 0usize;
        for index in (since..end).rev() {
            if turns[index].role == TurnRole::User {
                users += 1;
                if users == clamped {
                    back = index;
                    break;
                }
            }
        }
    }

    let from = parse_cursor(page.from.as_deref(), back)?;
    let start = since.max(from.min(end));
    let cursor = if start > 0 {
        Some(make_cursor(start))
    } else {
        None
    };

    Ok(RecognizedConversation {
        activity: None,
        source,
        turns: turns
            .get(start..end)
            .map(<[ConversationTurn]>::to_vec)
            .unwrap_or_default(),
        metadata,
        screen: None,
        cursor,
        abandoned: None,
        transcript_bytes: None,
        history_id: history.to_string(),
        version: answer_version(history, &format!("{text_digest}\0{start}\0{end}")),
    })
}
