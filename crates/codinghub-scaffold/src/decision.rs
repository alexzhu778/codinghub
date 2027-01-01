//! Locked decision ledger (`ledger/decisions.md`) — Rust port of
//! `scripts/decision.mjs` (806 lines, baseline `4678645`), with the
//! `I-509` role-resolution bug fixed at the root.
//!
//! # `I-509` root cause and fix
//!
//! The legacy CLI called the *async* `resolveCallerRole(rosterText, ...)`
//! at `scripts/decision.mjs:402` without `await`, and passed the raw
//! `roster.md` **text** where an object with a `members` array was
//! expected (`scripts/identity.mjs:151-157`: `roster?.members`).
//! The returned value was therefore a pending Promise whose `position`
//! was always empty, so every legitimate `leader`/`architect` caller
//! was misclassified as `unknown` and rejected with
//! `DECISION_FORBIDDEN`.
//!
//! This module eliminates both halves of the bug structurally:
//!
//! * [`authorize_caller`] is a plain **synchronous** function over a
//!   strong-typed [`DecisionCaller`] — there is no `async`/`await` to
//!   forget and no un-awaited future to read a position from.
//! * [`authorize_from_roster`] parses the Markdown `roster.md` text
//!   itself ([`parse_roster_members`]) instead of expecting a
//!   pre-parsed member object, so passing roster *text* is the
//!   intended, correct input shape.
//!
//! # Behaviour parity with `scripts/decision.mjs`
//!
//! * Exclusive lock `ledger/.decision-id.lock` created with
//!   `O_CREAT | O_EXCL` (0600), 30 s stale detection requiring both
//!   timeout **and** a dead holder pid, inode verification before
//!   unlinking a stale lock, 5 s wait timeout (`LOCK_CONFLICT`/5).
//! * Monotonic `D-###` allocation scanning `decisions.md` headings,
//!   `ledger/.decision-seq` and `ledger/.decision-claims/D-###.json`.
//! * [`append_decision`] atomically appends a new `## D-###` section
//!   (temp + fsync + rename), validating pre-claimed ids
//!   (`CLAIM_MISMATCH`, `ID_TAKEN`, `ID_NOT_MONOTONIC`).
//! * [`amend_decision`] only *inserts* an addendum block at the end of
//!   the target section — not a single existing byte is modified.
//!
//! Error codes use the short RPC-facing strings mandated for this
//! port (`ID_TAKEN`, `CLAIM_MISMATCH`, `LOCK_CONFLICT`, ...); the
//! original JS code (`DECISION_ID_TAKEN`, ...) is preserved in the
//! `jsCode` detail of [`DecisionError::to_rpc_error`] and via
//! [`DecisionError::js_code`].

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use codinghub_project::roster::{
    ParseRosterOptions, member_name, member_position, parse_roster_content,
};
use codinghub_rpc_types::{
    CoreRpcError, DecisionClaimFile, DecisionLockFile, DecisionWriteResult, codes,
};
use regex::Regex;
use serde_json::Value;

/// Relative path of the exclusive decision lock file.
pub const LOCK_REL_PATH: &str = "ledger/.decision-id.lock";
/// Relative path of the decision ledger.
pub const DECISIONS_REL_PATH: &str = "ledger/decisions.md";
/// Relative path of the monotonic sequence file.
pub const SEQ_REL_PATH: &str = "ledger/.decision-seq";
/// Relative directory of pre-claim files (`D-###.json`).
pub const CLAIMS_REL_DIR: &str = "ledger/.decision-claims";
/// Stale-lock threshold in milliseconds (age **and** dead pid required).
pub const STALE_LOCK_MS: u64 = 30_000;
/// Maximum lock-acquisition wait in milliseconds.
pub const LOCK_TIMEOUT_MS: u64 = 5_000;
/// First-line prefixes a valid amendment body must start with.
pub const AMEND_PREFIXES: [&str; 3] = ["- **【增补", "- **【修订", "- **【勘误"];

/// Allowed caller positions for decision-ledger mutation.
pub const ALLOWED_ROLES: [&str; 3] = ["leader", "architect", "human"];

// --- RPC-facing error code strings (primary `DecisionError.code`) ---

/// Decision caller forbidden (exit 2).
pub const CODE_DECISION_FORBIDDEN: &str = codes::DECISION_FORBIDDEN;
/// Caller inside a subcli task (exit 2; C1398 erratum 9).
pub const CODE_SUBCLI_FORBIDDEN: &str = codes::SUBCLI_FORBIDDEN;
/// Invalid CLI/argument combination (exit 2).
pub const CODE_DECISION_INVALID_ARGS: &str = "DECISION_INVALID_ARGS";
/// Invalid `--date` value (exit 2; JS: `DECISION_INVALID_DATE`).
pub const CODE_INVALID_DATE: &str = "INVALID_DATE";
/// Invalid decision id shape (exit 2; JS: `DECISION_ID_INVALID`).
pub const CODE_ID_INVALID: &str = "ID_INVALID";
/// Decision id already present in the ledger (exit 2; JS: `DECISION_ID_TAKEN`).
pub const CODE_ID_TAKEN: &str = "ID_TAKEN";
/// Pre-claimed id owned by a different caller (exit 2; JS: `DECISION_CLAIM_MISMATCH`).
pub const CODE_CLAIM_MISMATCH: &str = "CLAIM_MISMATCH";
/// Explicit id not greater than the current maximum (exit 2; JS: `DECISION_ID_NOT_MONOTONIC`).
pub const CODE_ID_NOT_MONOTONIC: &str = "ID_NOT_MONOTONIC";
/// Amendment body invalid (exit 2; JS: `DECISION_AMEND_INVALID`).
pub const CODE_AMEND_INVALID: &str = "AMEND_INVALID";
/// Decisions ledger / target section not found (exit 2; JS: `DECISION_NOT_FOUND`).
pub const CODE_NOT_FOUND: &str = codes::NOT_FOUND;
/// Requested body file not found (exit 2; JS: `DECISION_BODY_NOT_FOUND`).
pub const CODE_BODY_NOT_FOUND: &str = "BODY_NOT_FOUND";
/// Timed out waiting for the decision lock (exit 5; JS: `DECISION_LOCK_TIMEOUT`/1).
pub const CODE_LOCK_CONFLICT: &str = codes::LOCK_CONFLICT;

// --- Original JS error code strings (kept for compatibility) ---

/// JS code for [`CODE_INVALID_DATE`].
pub const JS_CODE_INVALID_DATE: &str = "DECISION_INVALID_DATE";
/// JS code for [`CODE_ID_INVALID`].
pub const JS_CODE_ID_INVALID: &str = "DECISION_ID_INVALID";
/// JS code for [`CODE_ID_TAKEN`].
pub const JS_CODE_ID_TAKEN: &str = "DECISION_ID_TAKEN";
/// JS code for [`CODE_CLAIM_MISMATCH`].
pub const JS_CODE_CLAIM_MISMATCH: &str = "DECISION_CLAIM_MISMATCH";
/// JS code for [`CODE_ID_NOT_MONOTONIC`].
pub const JS_CODE_ID_NOT_MONOTONIC: &str = "DECISION_ID_NOT_MONOTONIC";
/// JS code for [`CODE_AMEND_INVALID`].
pub const JS_CODE_AMEND_INVALID: &str = "DECISION_AMEND_INVALID";
/// JS code for [`CODE_NOT_FOUND`].
pub const JS_CODE_NOT_FOUND: &str = "DECISION_NOT_FOUND";
/// JS code for [`CODE_BODY_NOT_FOUND`].
pub const JS_CODE_BODY_NOT_FOUND: &str = "DECISION_BODY_NOT_FOUND";
/// JS code for [`CODE_LOCK_CONFLICT`].
pub const JS_CODE_LOCK_CONFLICT: &str = "DECISION_LOCK_TIMEOUT";

fn heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m-u)^## D-(\d{3,})\b").expect("decision heading regex"))
}

fn claim_file_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?-u)^D-(\d{3,})\.json$").expect("claim file regex"))
}

fn date_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?-u)^\d{4}-\d{2}-\d{2}$").expect("date regex"))
}

fn header_injection_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m-u)^##\s+D-\d+").expect("header injection regex"))
}

fn architect_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i-u)\barchitect\b").expect("architect word regex"))
}

fn off_duty_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:离线|离岗|不在岗|已退休|退休|退役|停用|归档|removed|retired|offline|inactive|disabled|archived)",
        )
        .expect("off-duty regex")
    })
}

fn is_off_duty(text: &str) -> bool {
    off_duty_re().is_match(text)
}

/// Error type mirroring the JS `DecisionError` class
/// (`scripts/decision.mjs:53-60`): machine-readable `code`, human
/// `message`, and process `exit_code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionError {
    /// Machine-readable error code (see the `CODE_*` constants).
    pub code: String,
    /// Human-readable error message.
    pub message: String,
    /// Process exit code associated with the error.
    pub exit_code: i32,
}

impl DecisionError {
    /// Builds an error with an explicit code, message and exit code.
    pub fn new(code: impl Into<String>, message: impl Into<String>, exit_code: i32) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            exit_code,
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(codes::INTERNAL_ERROR, message, 1)
    }

    /// `DECISION_FORBIDDEN` (exit 2).
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(CODE_DECISION_FORBIDDEN, message, 2)
    }

    /// `SUBCLI_FORBIDDEN` (exit 2, C1398 erratum 9).
    pub fn subcli_forbidden(message: impl Into<String>) -> Self {
        Self::new(CODE_SUBCLI_FORBIDDEN, message, 2)
    }

    /// `DECISION_INVALID_ARGS` (exit 2).
    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self::new(CODE_DECISION_INVALID_ARGS, message, 2)
    }

    /// `LOCK_CONFLICT` (exit 5).
    pub fn lock_conflict(message: impl Into<String>) -> Self {
        Self::new(CODE_LOCK_CONFLICT, message, 5)
    }

    /// Original `scripts/decision.mjs` code for this error's
    /// RPC-facing code (identical to `code` when already the JS name).
    pub fn js_code(&self) -> String {
        match self.code.as_str() {
            CODE_INVALID_DATE => JS_CODE_INVALID_DATE.to_string(),
            CODE_ID_INVALID => JS_CODE_ID_INVALID.to_string(),
            CODE_ID_TAKEN => JS_CODE_ID_TAKEN.to_string(),
            CODE_CLAIM_MISMATCH => JS_CODE_CLAIM_MISMATCH.to_string(),
            CODE_ID_NOT_MONOTONIC => JS_CODE_ID_NOT_MONOTONIC.to_string(),
            CODE_AMEND_INVALID => JS_CODE_AMEND_INVALID.to_string(),
            CODE_NOT_FOUND => JS_CODE_NOT_FOUND.to_string(),
            CODE_BODY_NOT_FOUND => JS_CODE_BODY_NOT_FOUND.to_string(),
            CODE_LOCK_CONFLICT => JS_CODE_LOCK_CONFLICT.to_string(),
            other => other.to_string(),
        }
    }

    /// Converts to the wire-level [`CoreRpcError`], preserving the
    /// exit code and attaching the original JS code as `jsCode` in
    /// `details` for compatibility with JS-era consumers.
    pub fn to_rpc_error(&self) -> CoreRpcError {
        CoreRpcError::new(self.code.clone(), self.message.clone(), self.exit_code).with_details(
            serde_json::json!({
                "jsCode": self.js_code(),
                "exitCode": self.exit_code,
            }),
        )
    }
}

impl std::fmt::Display for DecisionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for DecisionError {}

impl From<io::Error> for DecisionError {
    fn from(err: io::Error) -> Self {
        Self::internal(format!("{err}"))
    }
}

impl From<serde_json::Error> for DecisionError {
    fn from(err: serde_json::Error) -> Self {
        Self::internal(format!("{err}"))
    }
}

/// Strong-typed decision caller identity (replaces the JS
/// `resolveCallerRole` result object whose `position` was lost to
/// the missing `await` — see the module-level `I-509` note).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecisionCaller {
    /// Caller seat/member name, when resolved.
    pub name: Option<String>,
    /// Caller position/role (`leader`, `architect`, `supervisor`,
    /// `verifier`, `human`, ...), when resolved.
    pub position: Option<String>,
    /// Whether the caller runs inside an `hc` terminal.
    pub in_hc_terminal: bool,
    /// Whether the caller runs inside a subcli task pane/job.
    pub in_subcli: bool,
    /// Whether `roster.md` declares at least one on-duty architect.
    pub roster_has_architect: bool,
}

impl DecisionCaller {
    /// Builds a caller from its resolved parts.
    pub fn new(
        name: Option<String>,
        position: Option<String>,
        in_hc_terminal: bool,
        in_subcli: bool,
        roster_has_architect: bool,
    ) -> Self {
        Self {
            name,
            position,
            in_hc_terminal,
            in_subcli,
            roster_has_architect,
        }
    }

    /// Host-side human caller (not in any `hc` terminal).
    pub fn human() -> Self {
        Self {
            name: Some("human".to_string()),
            position: Some("human".to_string()),
            in_hc_terminal: false,
            in_subcli: false,
            roster_has_architect: false,
        }
    }

    /// `leader` caller inside its `hc` terminal.
    pub fn leader(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            position: Some("leader".to_string()),
            in_hc_terminal: true,
            in_subcli: false,
            roster_has_architect: false,
        }
    }

    /// `architect` caller; `roster_has_architect` must reflect the
    /// on-duty-architect roster rule for authorization to pass.
    pub fn architect(name: impl Into<String>, roster_has_architect: bool) -> Self {
        Self {
            name: Some(name.into()),
            position: Some("architect".to_string()),
            in_hc_terminal: true,
            in_subcli: false,
            roster_has_architect,
        }
    }

    /// `supervisor` caller (always forbidden from decision writes).
    pub fn supervisor(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            position: Some("supervisor".to_string()),
            in_hc_terminal: true,
            in_subcli: false,
            roster_has_architect: false,
        }
    }

    /// `verifier` caller (always forbidden from decision writes).
    pub fn verifier(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            position: Some("verifier".to_string()),
            in_hc_terminal: true,
            in_subcli: false,
            roster_has_architect: false,
        }
    }

    /// Owner identity used for claim files and lock ownership:
    /// the member name when present, else the position, else
    /// `"unknown"`.
    pub fn owner_name(&self) -> String {
        if let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return name.to_string();
        }
        if let Some(position) = self
            .position
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return position.to_string();
        }
        "unknown".to_string()
    }
}

fn resolved_owner(caller: &DecisionCaller, fallback: &str) -> String {
    if let Some(name) = caller
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    fallback.to_string()
}

/// Authorizes a decision-ledger caller, returning the owner identity
/// string on success. Synchronous by construction — this is the
/// `I-509` fix: no `async` callee, no forgotten `await`, and the
/// position comes from the strong-typed [`DecisionCaller`] instead
/// of an (unresolved) JS return value.
///
/// Rules (aligned with `scripts/decision.mjs` + C1398 erratum 9):
/// subcli callers are always rejected (`SUBCLI_FORBIDDEN`/2);
/// `leader` and on-duty `architect` are allowed; a host-side caller
/// with no specified restricted role is treated as `human`; every
/// other position (`supervisor`, `verifier`, `unknown`, `unmapped`,
/// empty, ...) is rejected (`DECISION_FORBIDDEN`/2).
pub fn authorize_caller(caller: &DecisionCaller) -> Result<String, DecisionError> {
    if caller.in_subcli {
        return Err(DecisionError::subcli_forbidden(
            "subcli 任务内禁止调用 decision（SUBCLI_FORBIDDEN）",
        ));
    }

    let Some(raw_position) = caller.position.as_deref() else {
        // No position specified: only a host-side (non-hc) caller may
        // fall back to `human`; inside hc this is an unmapped caller.
        if caller.in_hc_terminal {
            return Err(DecisionError::forbidden(
                "[DECISION_FORBIDDEN] Unable to verify caller role (unknown/unmapped)",
            ));
        }
        return Ok(resolved_owner(caller, "human"));
    };

    let position = raw_position.trim().to_lowercase();
    if position.is_empty() {
        return Err(DecisionError::forbidden(
            "[DECISION_FORBIDDEN] Role \"unknown\" is not allowed to mutate decision ledger (allowed: leader, architect, human)",
        ));
    }

    match position.as_str() {
        "leader" => Ok(resolved_owner(caller, "leader")),
        "architect" => {
            if caller.roster_has_architect {
                Ok(resolved_owner(caller, "architect"))
            } else {
                Err(DecisionError::forbidden(
                    "[DECISION_FORBIDDEN] Cannot execute as architect when roster.md has no on-duty architect",
                ))
            }
        }
        "human" => Ok(resolved_owner(caller, "human")),
        _ => Err(DecisionError::forbidden(format!(
            "[DECISION_FORBIDDEN] Role \"{position}\" is not allowed to mutate decision ledger (allowed: {})",
            ALLOWED_ROLES.join(", ")
        ))),
    }
}

/// One parsed member-table row of `roster.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterMember {
    /// Member name (名字 column; legacy tables: the position value).
    pub name: String,
    /// Member position (职位 column).
    pub position: String,
}

/// Parses the member table(s) of a `roster.md` text into
/// `(name, position)` pairs by delegating to the shared
/// `codinghub_project::roster` parser (`scripts/roster.mjs`
/// `parseRosterContent`, incl. its legacy-table branch) instead of a
/// local duplicate markdown-table parser (C1414 #7). The human row is
/// kept so `human` seat resolution behaves as before; no engine
/// requirement is applied.
pub fn parse_roster_members(roster_md: &str) -> Vec<RosterMember> {
    let opts = ParseRosterOptions {
        include_human: true,
        require_engine: false,
        ..Default::default()
    };
    let parsed = parse_roster_content(roster_md, &opts);
    parsed
        .members
        .iter()
        .map(|m| RosterMember {
            name: member_name(m),
            position: member_position(m),
        })
        .filter(|m| !m.name.is_empty())
        .collect()
}

/// Whether `roster.md` text declares at least one on-duty architect
/// member (faithful port of `hasOnDutyArchitect`). Member-table rows
/// are resolved through the shared `codinghub_project::roster` parser
/// (C1414 #7); prose (non-table) mentions of `architect` keep the JS
/// behaviour.
pub fn has_on_duty_architect(roster_md: &str) -> bool {
    let opts = ParseRosterOptions {
        include_human: true,
        require_engine: false,
        ..Default::default()
    };
    let parsed = parse_roster_content(roster_md, &opts);
    let row_off_duty = |m: &codinghub_project::roster::RosterMember| {
        is_off_duty(m.status.as_deref().unwrap_or(""))
            || is_off_duty(&m.note)
            || is_off_duty(&m.runtime)
    };
    if parsed
        .members
        .iter()
        .any(|m| member_position(m).eq_ignore_ascii_case("architect") && !row_off_duty(m))
    {
        return true;
    }
    for raw_line in roster_md.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('|') {
            continue;
        }
        if architect_word_re().is_match(line) && !is_off_duty(line) {
            return true;
        }
    }
    false
}

/// Authorizes a caller by seat name against raw `roster.md` text.
///
/// This is the direct `I-509` regression fix: the legacy JS passed
/// the roster **text** into the async `resolveCallerRole` (which
/// expected a parsed `{members}` object) and never awaited it, so
/// the resolved position was always empty/`unknown`. Here the
/// Markdown is parsed synchronously by [`parse_roster_members`]
/// and the member's real position drives [`authorize_caller`].
pub fn authorize_from_roster(
    roster_md: &str,
    seat_name: Option<&str>,
    in_hc_terminal: bool,
    in_subcli: bool,
) -> Result<String, DecisionError> {
    let members = parse_roster_members(roster_md);
    let seat = seat_name.map(str::trim).filter(|s| !s.is_empty());
    let found = seat.and_then(|seat| {
        members
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(seat))
            .or_else(|| {
                members
                    .iter()
                    .find(|m| m.position.eq_ignore_ascii_case(seat))
            })
    });
    let caller = DecisionCaller {
        name: found
            .map(|m| m.name.clone())
            .or_else(|| seat.map(str::to_string)),
        position: found.map(|m| m.position.clone()),
        in_hc_terminal,
        in_subcli,
        roster_has_architect: has_on_duty_architect(roster_md),
    };
    authorize_caller(&caller)
}

/// Converts a core-verified caller (`codinghub_rpc_types::VerifiedCaller`)
/// into a [`DecisionCaller`], failing closed when `caller` is `None` or
/// represents an external caller or nested `subcli` job.
pub fn decision_caller_from_verified(
    caller: Option<&codinghub_rpc_types::VerifiedCaller>,
    roster_has_architect: bool,
) -> Result<DecisionCaller, DecisionError> {
    let Some(verified) = caller else {
        return Err(DecisionError::new(
            codes::CALLER_UNVERIFIED,
            "缺少核心已验证的调用者身份（VerifiedCaller），拒绝执行 decision",
            4,
        ));
    };
    if verified.is_subcli {
        return Err(DecisionError::subcli_forbidden(
            "subcli 任务内禁止调用 decision（SUBCLI_FORBIDDEN）",
        ));
    }
    if verified.is_external {
        return Err(DecisionError::forbidden(
            "[DECISION_FORBIDDEN] External callers are not allowed to mutate decision ledger",
        ));
    }
    if verified.is_verified_host_human() {
        return Ok(DecisionCaller::human());
    }
    Ok(DecisionCaller {
        name: verified.seat.clone(),
        position: verified.position.clone(),
        in_hc_terminal: verified.hc_term.is_some() || verified.seat.is_some() || verified.position.is_some(),
        in_subcli: false,
        roster_has_architect,
    })
}

/// Authorizes a core-verified caller for decision ledger mutations.
pub fn authorize_verified_caller(
    caller: Option<&codinghub_rpc_types::VerifiedCaller>,
    roster_has_architect: bool,
) -> Result<String, DecisionError> {
    let dc = decision_caller_from_verified(caller, roster_has_architect)?;
    authorize_caller(&dc)
}

/// Alias for [`authorize_from_roster`].
pub fn authorize_caller_from_roster(
    roster_md: &str,
    seat_name: Option<&str>,
    in_hc_terminal: bool,
    in_subcli: bool,
) -> Result<String, DecisionError> {
    authorize_from_roster(roster_md, seat_name, in_hc_terminal, in_subcli)
}

/// Reads `ledger/roster.md` (falling back to a legacy root
/// `roster.md`) when present, else returns an empty string.
pub fn read_roster_text(project_root: &Path) -> String {
    let ledger_path = project_root.join("ledger").join("roster.md");
    if let Ok(text) = fs::read_to_string(&ledger_path) {
        return text;
    }
    let legacy_path = project_root.join("roster.md");
    fs::read_to_string(legacy_path).unwrap_or_default()
}

/// Formats a sequence number as a decision id (`D-001`, `D-1234`, ...).
pub fn format_decision_id(num: i64) -> Result<String, DecisionError> {
    if num < 1 {
        return Err(DecisionError::new(
            CODE_ID_INVALID,
            format!("Invalid decision number: {num}"),
            2,
        ));
    }
    Ok(format!("D-{num:03}"))
}

/// Parses a `D-###` id into its numeric part, else `None`.
pub fn parse_decision_number(id: &str) -> Option<i64> {
    let digits = id.trim().strip_prefix("D-")?;
    if digits.len() < 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<i64>().ok()
}

/// Returns the set of decision ids currently present as
/// `^## D-###\b` headings in `decisions_text`.
pub fn list_existing_decision_ids(decisions_text: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    for captures in heading_re().captures_iter(decisions_text) {
        if let Some(m) = captures.get(1) {
            ids.insert(format!("D-{}", m.as_str()));
        }
    }
    ids
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn iso_now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn today_string() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomic file write in the same directory:
/// write temp (`O_CREAT | O_EXCL`, given mode) -> fsync -> rename.
/// Port of `atomicWriteFile` from `scripts/decision.mjs`.
pub fn atomic_write_file(path: &Path, content: &str, mode: u32) -> Result<(), DecisionError> {
    atomic_write_bytes(path, content.as_bytes(), mode)
}

fn atomic_write_bytes(path: &Path, content: &[u8], mode: u32) -> Result<(), DecisionError> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir)?;
    }
    let file_name = path
        .file_name()
        .map_or("file", |n| n.to_str().unwrap_or("file"));
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.{}.{}.{}.tmp",
        file_name,
        std::process::id(),
        now_ms(),
        counter
    );
    let tmp_path = path
        .parent()
        .map_or_else(|| PathBuf::from(&tmp_name), |p| p.join(&tmp_name));

    let result = (|| -> Result<(), DecisionError> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut file = options.open(&tmp_path)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

#[cfg(unix)]
fn file_ino(metadata: &fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(metadata.ino())
}

#[cfg(not(unix))]
fn file_ino(_metadata: &fs::Metadata) -> Option<u64> {
    None
}

/// Whether `pid` currently refers to a live process (unix:
/// `kill(pid, 0)`; `EPERM` still counts as alive).
#[cfg(unix)]
fn pid_alive(pid: i64) -> bool {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    if pid_i32 <= 0 {
        return false;
    }
    // SAFETY: `kill` with signal 0 only probes existence/permissions.
    let rc = unsafe { libc::kill(pid_i32, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn pid_alive(_pid: i64) -> bool {
    // Conservative on non-unix: never declare a pid dead.
    true
}

fn modified_ms(metadata: &fs::Metadata) -> Option<i64> {
    let modified = metadata.modified().ok()?;
    let duration = modified.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_millis()).ok()
}

/// Reads `(timestamp_ms, pid)` from a lock file, following the JS
/// `readLockTimestampMs`: JSON `ts`, else `createdAt` date, else
/// the file mtime fallback.
fn read_lock_ts_and_pid(lock_path: &Path, fallback_ms: i64) -> (i64, Option<i64>) {
    let Ok(raw) = fs::read_to_string(lock_path) else {
        return (fallback_ms, None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (fallback_ms, None);
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return (fallback_ms, None);
    };
    let pid = value.get("pid").and_then(Value::as_i64);
    if let Some(ts) = value.get("ts").and_then(Value::as_i64) {
        return (ts, pid);
    }
    if let Some(created_at) = value.get("createdAt").and_then(Value::as_str)
        && let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(created_at)
    {
        return (parsed.timestamp_millis(), pid);
    }
    (fallback_ms, pid)
}

/// RAII guard for the exclusive decision lock. Releasing (on drop)
/// unlinks the lock file only when its inode still matches the one
/// created at acquisition, so a stale-recovered successor lock is
/// never removed by its predecessor.
#[derive(Debug)]
pub struct DecisionLock {
    lock_path: PathBuf,
    ino: Option<u64>,
}

impl DecisionLock {
    /// Path of the held lock file.
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// Inode of the lock file at acquisition time (unix; `None`
    /// elsewhere).
    pub fn ino(&self) -> Option<u64> {
        self.ino
    }
}

impl Drop for DecisionLock {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.lock_path)
            && (self.ino.is_none() || file_ino(&metadata) == self.ino)
        {
            let _ = fs::remove_file(&self.lock_path);
        }
    }
}

/// Attempts to clear a stale lock: age beyond `stale_ms` **and**
/// dead (or unparsable) holder pid, with inode re-verification
/// immediately before unlink. Returns `true` when the path is gone
/// and acquisition should retry at once.
fn try_clear_stale_lock(lock_path: &Path, stale_ms: u64) -> bool {
    let Ok(metadata1) = fs::symlink_metadata(lock_path) else {
        return true;
    };
    let fallback_ms = modified_ms(&metadata1).unwrap_or_else(now_ms);
    let (lock_ts, pid) = read_lock_ts_and_pid(lock_path, fallback_ms);
    let stale_i64 = i64::try_from(stale_ms).unwrap_or(i64::MAX);
    if now_ms().saturating_sub(lock_ts) <= stale_i64 {
        return false;
    }
    if let Some(pid) = pid
        && pid_alive(pid)
    {
        return false;
    }
    let Ok(metadata2) = fs::symlink_metadata(lock_path) else {
        return true;
    };
    if file_ino(&metadata2) != file_ino(&metadata1) {
        return false;
    }
    match fs::remove_file(lock_path) {
        Ok(()) => true,
        Err(err) => err.kind() == io::ErrorKind::NotFound,
    }
}

/// Acquires the exclusive decision lock with default stale/timeout
/// parameters (30 s / 5 s).
pub fn acquire_decision_lock(
    project_root: &Path,
    owner: &str,
) -> Result<DecisionLock, DecisionError> {
    acquire_decision_lock_with_timeouts(project_root, owner, STALE_LOCK_MS, LOCK_TIMEOUT_MS)
}

/// Acquires the exclusive decision lock with explicit stale/timeout
/// parameters. Creates `ledger/.decision-id.lock` with
/// `O_CREAT | O_EXCL` (0600) and resolves contention by stale-lock
/// recovery plus bounded backoff; on timeout returns
/// `LOCK_CONFLICT` (exit 5).
pub fn acquire_decision_lock_with_timeouts(
    project_root: &Path,
    owner: &str,
    stale_ms: u64,
    timeout_ms: u64,
) -> Result<DecisionLock, DecisionError> {
    let lock_path = project_root.join(LOCK_REL_PATH);
    if let Some(dir) = lock_path.parent() {
        fs::create_dir_all(dir)?;
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut backoff_ms: u64 = 15;

    loop {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&lock_path) {
            Ok(mut file) => {
                let ino = file.metadata().ok().and_then(|m| file_ino(&m));
                let payload = DecisionLockFile {
                    pid: i64::from(std::process::id()),
                    owner: owner.to_string(),
                    ts: now_ms(),
                    created_at: iso_now(),
                    extra: Default::default(),
                };
                let text = format!("{}\n", serde_json::to_string(&payload)?);
                let write_result = file
                    .write_all(text.as_bytes())
                    .and_then(|()| file.sync_all());
                drop(file);
                if let Err(err) = write_result {
                    let _ = fs::remove_file(&lock_path);
                    return Err(err.into());
                }
                return Ok(DecisionLock {
                    lock_path: lock_path.clone(),
                    ino,
                });
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if try_clear_stale_lock(&lock_path, stale_ms) {
                    continue;
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(DecisionError::lock_conflict(format!(
                        "Timed out waiting for decision ledger lock after {timeout_ms}ms: {}",
                        lock_path.display()
                    )));
                }
                let remaining = deadline.saturating_duration_since(now);
                let sleep_for =
                    Duration::from_millis(backoff_ms).min(remaining.max(Duration::from_millis(1)));
                std::thread::sleep(sleep_for);
                backoff_ms = (backoff_ms * 3 / 2).clamp(1, 200);
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Runs `f` under the exclusive decision lock.
pub fn with_decision_lock<F, R>(project_root: &Path, owner: &str, f: F) -> Result<R, DecisionError>
where
    F: FnOnce() -> Result<R, DecisionError>,
{
    let _lock = acquire_decision_lock(project_root, owner)?;
    f()
}

/// Reads `ledger/.decision-seq` as an integer (0 when absent or
/// malformed). Accepts a bare number, a `D-###` id, or a
/// `{"seq": n}` JSON object.
pub fn read_decision_seq(project_root: &Path) -> i64 {
    let seq_path = project_root.join(SEQ_REL_PATH);
    let Ok(raw) = fs::read_to_string(&seq_path) else {
        return 0;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 0;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed.parse::<i64>().unwrap_or(0);
    }
    if let Some(num) = parse_decision_number(trimmed) {
        return num;
    }
    serde_json::from_str::<Value>(trimmed)
        .ok()
        .and_then(|value| {
            value
                .get("seq")
                .and_then(Value::as_i64)
                .filter(|seq| *seq >= 0)
        })
        .unwrap_or(0)
}

/// Scans the maximum decision number across `decisions.md`
/// headings, `.decision-seq`, and `.decision-claims/D-###.json`
/// filenames. Fails closed if `decisions.md` or `.decision-claims`
/// exists but cannot be read (`C1414` #1).
pub fn scan_max_decision_id(project_root: &Path) -> Result<i64, DecisionError> {
    let mut max = read_decision_seq(project_root);

    let decisions_path = project_root.join(DECISIONS_REL_PATH);
    if decisions_path.exists() {
        let content = fs::read_to_string(&decisions_path)?;
        for captures in heading_re().captures_iter(&content) {
            let Some(m) = captures.get(1) else {
                continue;
            };
            if let Ok(n) = m.as_str().parse::<i64>() {
                max = max.max(n);
            }
        }
    }

    let claims_dir = project_root.join(CLAIMS_REL_DIR);
    if claims_dir.exists() {
        let entries = fs::read_dir(&claims_dir)?;
        for entry in entries {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(captures) = claim_file_re().captures(&name) else {
                continue;
            };
            let Some(m) = captures.get(1) else {
                continue;
            };
            if let Ok(n) = m.as_str().parse::<i64>() {
                max = max.max(n);
            }
        }
    }

    Ok(max)
}

fn write_claim_file(project_root: &Path, id: &str, owner: &str) -> Result<(), DecisionError> {
    let claim_path = project_root.join(CLAIMS_REL_DIR).join(format!("{id}.json"));
    let payload = DecisionClaimFile {
        id: id.to_string(),
        owner: owner.to_string(),
        created_at: Some(Some(iso_now())),
        extra: Default::default(),
    };
    let text = format!("{}\n", serde_json::to_string_pretty(&payload)?);
    atomic_write_file(&claim_path, &text, 0o600)
}

fn corrupt_claim_error(claim_path: &Path, detail: &str) -> DecisionError {
    DecisionError::new(
        CODE_CLAIM_MISMATCH,
        format!("Corrupt decision claim file {}: {detail}", claim_path.display()),
        2,
    )
}

/// Reads the pre-claim file for `id`: `Ok(None)` when no claim file
/// exists. A present-but-corrupt claim (unreadable, invalid JSON, a
/// non-object JSON value, or an embedded id that disagrees with the
/// filename) is rejected cleanly with `CLAIM_MISMATCH` (C1414 #11)
/// instead of being silently treated as "no claim", which could let
/// an explicit `--id` collide with the reserved number. The numeric
/// reservation itself comes from the filename scan in
/// [`scan_max_decision_id`], so a corrupt claim still burns its
/// number monotonically.
fn read_claim_file(
    project_root: &Path,
    id: &str,
) -> Result<Option<DecisionClaimFile>, DecisionError> {
    let claim_path = project_root.join(CLAIMS_REL_DIR).join(format!("{id}.json"));
    let raw = match fs::read_to_string(&claim_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(DecisionError::internal(format!(
                "cannot read claim file {}: {err}",
                claim_path.display()
            )));
        }
    };
    let value: Value = serde_json::from_str(&raw)
        .map_err(|err| corrupt_claim_error(&claim_path, &format!("not valid JSON ({err})")))?;
    if !value.is_object() {
        return Err(corrupt_claim_error(
            &claim_path,
            "must be a JSON object",
        ));
    }
    let claim: DecisionClaimFile = serde_json::from_value(value)
        .map_err(|err| corrupt_claim_error(&claim_path, &format!("invalid claim shape ({err})")))?;
    if !claim.id.is_empty() && claim.id != id {
        return Err(corrupt_claim_error(
            &claim_path,
            &format!("embedded id \"{}\" does not match filename id \"{id}\"", claim.id),
        ));
    }
    Ok(Some(claim))
}

fn write_decision_seq(project_root: &Path, num: i64) -> Result<(), DecisionError> {
    let seq_path = project_root.join(SEQ_REL_PATH);
    atomic_write_file(&seq_path, &format!("{num}\n"), 0o644)
}

/// Outcome of [`next_id`]: the allocated `D-###` id and its number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionNextIdOutcome {
    /// Allocated decision id (`D-###`).
    pub id: String,
    /// Numeric decision sequence.
    pub num: i64,
}

impl DecisionNextIdOutcome {
    /// Converts to a [`DecisionWriteResult`] for RPC responses.
    pub fn to_write_result(&self, owner: &str) -> DecisionWriteResult {
        write_result(&self.id, Some(self.num), None, owner)
    }
}

fn write_result(
    id: &str,
    num: Option<i64>,
    inserted_at: Option<i64>,
    owner: &str,
) -> DecisionWriteResult {
    DecisionWriteResult {
        ok: Some(true),
        id: Some(Some(id.to_string())),
        num,
        inserted_at,
        owner: Some(Some(owner.to_string())),
        extra: Default::default(),
    }
}

/// Allocates the next decision id under the exclusive lock: scans
/// for the current maximum, writes the 0600 claim file and updates
/// `.decision-seq`. The caller must later append with this id
/// (owner-checked) or the number stays burned — allocation is
/// strictly monotonic.
pub fn next_id(
    project_root: &Path,
    caller: &DecisionCaller,
) -> Result<DecisionNextIdOutcome, DecisionError> {
    let owner = authorize_caller(caller)?;
    with_decision_lock(project_root, &owner, || {
        let num = scan_max_decision_id(project_root)? + 1;
        let id = format_decision_id(num)?;
        write_claim_file(project_root, &id, &owner)?;
        write_decision_seq(project_root, num)?;
        Ok(DecisionNextIdOutcome { id, num })
    })
}

/// Alias for [`next_id`] (JS name `allocateNextId`).
pub fn allocate_next_id(
    project_root: &Path,
    caller: &DecisionCaller,
) -> Result<DecisionNextIdOutcome, DecisionError> {
    next_id(project_root, caller)
}

fn assert_no_header_injection(
    title: Option<&str>,
    body: Option<&str>,
) -> Result<(), DecisionError> {
    if let Some(title) = title
        && (title.contains(['\n', '\r']) || title.contains("## D-"))
    {
        return Err(DecisionError::invalid_args(
            "Decision title must not contain newline or \"## D-\" (section header injection)",
        ));
    }
    if let Some(body) = body
        && header_injection_re().is_match(body)
    {
        return Err(DecisionError::invalid_args(
            "Decision body must not contain a line matching /^##\\s+D-\\d+/ (section header injection)",
        ));
    }
    Ok(())
}

/// Options for [`append_decision`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecisionAppendOpts {
    /// Decision title (single line, non-empty).
    pub title: String,
    /// Decision body markdown (non-empty, no `## D-###` heading line).
    pub body: String,
    /// Pre-claimed decision id (`D-###`) from [`next_id`], if any.
    pub id: Option<String>,
    /// Decision date (`YYYY-MM-DD`); defaults to today (local).
    pub date: Option<String>,
}

/// Appends a new decision section to `ledger/decisions.md`
/// atomically under the exclusive lock. Without `opts.id` the next
/// monotonic id is allocated in-lock; with `opts.id` the claim
/// owner and monotonicity are validated (`CLAIM_MISMATCH`,
/// `ID_TAKEN`, `ID_NOT_MONOTONIC`). The section format and the
/// blank-line joining rules match `scripts/decision.mjs` exactly.
pub fn append_decision(
    project_root: &Path,
    caller: &DecisionCaller,
    opts: &DecisionAppendOpts,
) -> Result<DecisionWriteResult, DecisionError> {
    let owner = authorize_caller(caller)?;

    let clean_title = opts.title.trim().to_string();
    if clean_title.is_empty() {
        return Err(DecisionError::invalid_args("--title must be non-empty"));
    }
    let clean_body = opts.body.replace("\r\n", "\n");
    let clean_body = clean_body.trim_end().to_string();
    if clean_body.trim().is_empty() {
        return Err(DecisionError::invalid_args(
            "Decision body must be non-empty",
        ));
    }
    assert_no_header_injection(Some(&clean_title), Some(&clean_body))?;

    let effective_date = match opts.date.as_deref() {
        Some(date) if !date.trim().is_empty() => date.trim().to_string(),
        _ => today_string(),
    };
    if !date_re().is_match(&effective_date) {
        return Err(DecisionError::new(
            CODE_INVALID_DATE,
            format!("Invalid --date format \"{effective_date}\" (expected YYYY-MM-DD)"),
            2,
        ));
    }

    with_decision_lock(project_root, &owner, || {
        let decisions_path = project_root.join(DECISIONS_REL_PATH);
        let existing = if decisions_path.exists() {
            fs::read_to_string(&decisions_path)?
        } else {
            String::new()
        };
        let existing_ids = list_existing_decision_ids(&existing);
        let current_max = scan_max_decision_id(project_root)?;

        let requested = opts.id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let (id, num) = if let Some(requested_id) = requested {
            let num = parse_decision_number(requested_id).ok_or_else(|| {
                DecisionError::new(
                    CODE_ID_INVALID,
                    format!("Invalid --id \"{requested_id}\" (expected D-###)"),
                    2,
                )
            })?;
            if existing_ids.contains(requested_id) {
                return Err(DecisionError::new(
                    CODE_ID_TAKEN,
                    format!("Decision ID {requested_id} already exists in ledger/decisions.md"),
                    2,
                ));
            }
            let claim = read_claim_file(project_root, requested_id)?;
            if let Some(claim_ref) = &claim
                && !claim_ref.owner.is_empty()
                && claim_ref.owner != owner
            {
                return Err(DecisionError::new(
                    CODE_CLAIM_MISMATCH,
                    format!(
                        "Decision ID {requested_id} is claimed by \"{}\", not \"{owner}\"",
                        claim_ref.owner
                    ),
                    2,
                ));
            }
            // Monotonic append-only (C1147): an explicit id must
            // exceed the current max, except the caller's own
            // pre-claimed max id from `--next-id` (which bumps
            // seq/claims ahead of the headings).
            let is_own_pre_claim = claim
                .as_ref()
                .is_some_and(|claim| claim.owner.is_empty() || claim.owner == owner);
            if num <= current_max && !(is_own_pre_claim && num == current_max) {
                let current_max_label = if current_max > 0 {
                    format_decision_id(current_max)?
                } else {
                    "D-000".to_string()
                };
                return Err(DecisionError::new(
                    CODE_ID_NOT_MONOTONIC,
                    format!(
                        "Explicit --id {requested_id} must be greater than current max {current_max_label} (got {requested_id}, currentMax={current_max})"
                    ),
                    2,
                ));
            }
            (requested_id.to_string(), num)
        } else {
            let num = current_max + 1;
            let id = format_decision_id(num)?;
            write_claim_file(project_root, &id, &owner)?;
            (id, num)
        };

        let section = format!("## {id}（{effective_date}）{clean_title}\n\n{clean_body}\n");
        let mut updated = existing;
        if !updated.is_empty() && !updated.ends_with("\n\n") {
            if updated.ends_with('\n') {
                updated.push('\n');
            } else {
                updated.push_str("\n\n");
            }
        }
        updated.push_str(&section);

        atomic_write_file(&decisions_path, &updated, 0o644)?;
        let seq_current = read_decision_seq(project_root);
        write_decision_seq(project_root, seq_current.max(num))?;
        Ok(write_result(&id, Some(num), None, &owner))
    })
}

/// Validates an amendment body: the first non-empty line must start
/// with `- **【增补`, `- **【修订`, or `- **【勘误`, and the body
/// must contain no injected decision heading. Returns the
/// normalized, trim-end body.
pub fn validate_amend_body(body: &str) -> Result<String, DecisionError> {
    let normalized = body.replace("\r\n", "\n");
    let first_non_empty = normalized
        .lines()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| {
            DecisionError::new(CODE_AMEND_INVALID, "Amendment body must not be empty", 2)
        })?;
    if !AMEND_PREFIXES
        .iter()
        .any(|prefix| first_non_empty.starts_with(prefix))
    {
        return Err(DecisionError::new(
            CODE_AMEND_INVALID,
            format!(
                "First non-empty line of amendment must start with one of: {}",
                AMEND_PREFIXES.join(" / ")
            ),
            2,
        ));
    }
    assert_no_header_injection(None, Some(&normalized))?;
    Ok(normalized.trim_end().to_string())
}

/// Options for [`amend_decision`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecisionAmendOpts {
    /// Target decision id (`D-###`).
    pub id: String,
    /// Amendment body markdown (see [`validate_amend_body`]).
    pub body: String,
}

/// Inserts an amendment block at the end of the target `## D-###`
/// section **without modifying any existing byte**: the file is
/// rebuilt as `prefix + amendment + suffix` where prefix/suffix are
/// untouched slices of the original content.
pub fn amend_decision(
    project_root: &Path,
    caller: &DecisionCaller,
    opts: &DecisionAmendOpts,
) -> Result<DecisionWriteResult, DecisionError> {
    let owner = authorize_caller(caller)?;

    let id = opts.id.trim().to_string();
    if parse_decision_number(&id).is_none() {
        return Err(DecisionError::new(
            CODE_ID_INVALID,
            format!("Invalid --id \"{id}\" (expected D-###)"),
            2,
        ));
    }
    let clean_body = validate_amend_body(&opts.body)?;

    with_decision_lock(project_root, &owner, || {
        let decisions_path = project_root.join(DECISIONS_REL_PATH);
        if !decisions_path.exists() {
            return Err(DecisionError::new(
                CODE_NOT_FOUND,
                format!("Decision ledger not found: {}", decisions_path.display()),
                2,
            ));
        }
        let existing = fs::read_to_string(&decisions_path)?;

        let target_re = Regex::new(&format!(r"(?m-u)^## {}\b", regex::escape(&id)))
            .map_err(|err| DecisionError::internal(format!("{err}")))?;
        let target_match = target_re.find(&existing).ok_or_else(|| {
            DecisionError::new(
                CODE_NOT_FOUND,
                format!("Decision section {id} not found in ledger/decisions.md"),
                2,
            )
        })?;

        let search_from = target_match.end();
        let insert_pos = heading_re()
            .find_at(&existing, search_from)
            .map_or(existing.len(), |m| m.start());

        let prefix = &existing[..insert_pos];
        let suffix = &existing[insert_pos..];
        let before_newline = if !prefix.is_empty() && !prefix.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let after_newline = if suffix.is_empty() { "" } else { "\n" };
        let updated = format!("{prefix}{before_newline}{clean_body}\n{after_newline}{suffix}");

        atomic_write_file(&decisions_path, &updated, 0o644)?;
        let inserted_at = i64::try_from(insert_pos).unwrap_or(i64::MAX);
        Ok(write_result(&id, None, Some(inserted_at), &owner))
    })
}

/// CLI mode of the `decision` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionMode {
    /// `--next-id`
    NextId,
    /// `--append`
    Append,
    /// `--amend`
    Amend,
}

impl DecisionMode {
    /// Stable (JS-compatible) flag spelling of this mode.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NextId => "next-id",
            Self::Append => "append",
            Self::Amend => "amend",
        }
    }
}

/// Parsed `codinghub decision` CLI arguments (no `main()` here —
/// the CLI/RPC layer drives the operations above).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecisionArgs {
    /// Selected mode (exactly one, unless `help`).
    pub mode: Option<DecisionMode>,
    /// `--id D-###`
    pub id: Option<String>,
    /// `--title <title>`
    pub title: Option<String>,
    /// `--body-file <path>`
    pub body_file: Option<String>,
    /// `--date YYYY-MM-DD`
    pub date: Option<String>,
    /// `--from <role>`
    pub from: Option<String>,
    /// `--project-root <dir>`
    pub project_root: Option<String>,
    /// `-h` / `--help`
    pub help: bool,
}

fn flag_value(argv: &[String], index: usize, flag: &str) -> Result<String, DecisionError> {
    argv.get(index)
        .cloned()
        .ok_or_else(|| DecisionError::invalid_args(format!("{flag} is missing its value")))
}

/// Parses `codinghub decision` argv (port of `parseDecisionArgs`):
/// exactly one of `--next-id | --append | --amend` unless `--help`;
/// supports both `--flag value` and `--flag=value` spellings.
pub fn parse_decision_args(argv: &[String]) -> Result<DecisionArgs, DecisionError> {
    let mut opts = DecisionArgs::default();
    let mut modes: Vec<DecisionMode> = Vec::new();
    let mut index = 0usize;

    while index < argv.len() {
        let arg = argv[index].clone();
        index += 1;
        if arg == "-h" || arg == "--help" {
            opts.help = true;
        } else if arg == "--next-id" {
            modes.push(DecisionMode::NextId);
        } else if arg == "--append" {
            modes.push(DecisionMode::Append);
        } else if arg == "--amend" {
            modes.push(DecisionMode::Amend);
        } else if arg == "--id" {
            opts.id = Some(flag_value(argv, index, "--id")?);
            index += 1;
        } else if let Some(value) = arg.strip_prefix("--id=") {
            opts.id = Some(value.to_string());
        } else if arg == "--title" {
            opts.title = Some(flag_value(argv, index, "--title")?);
            index += 1;
        } else if let Some(value) = arg.strip_prefix("--title=") {
            opts.title = Some(value.to_string());
        } else if arg == "--body-file" {
            opts.body_file = Some(flag_value(argv, index, "--body-file")?);
            index += 1;
        } else if let Some(value) = arg.strip_prefix("--body-file=") {
            opts.body_file = Some(value.to_string());
        } else if arg == "--date" {
            opts.date = Some(flag_value(argv, index, "--date")?);
            index += 1;
        } else if let Some(value) = arg.strip_prefix("--date=") {
            opts.date = Some(value.to_string());
        } else if arg == "--from" {
            opts.from = Some(flag_value(argv, index, "--from")?);
            index += 1;
        } else if let Some(value) = arg.strip_prefix("--from=") {
            opts.from = Some(value.to_string());
        } else if arg == "--project-root" {
            opts.project_root = Some(flag_value(argv, index, "--project-root")?);
            index += 1;
        } else if let Some(value) = arg.strip_prefix("--project-root=") {
            opts.project_root = Some(value.to_string());
        } else {
            return Err(DecisionError::invalid_args(format!(
                "Unknown option or argument: {arg}"
            )));
        }
    }

    if opts.help {
        return Ok(opts);
    }
    if modes.len() != 1 {
        return Err(DecisionError::invalid_args(
            "Specify exactly one mode: --next-id | --append | --amend",
        ));
    }
    opts.mode = Some(modes[0]);
    Ok(opts)
}

/// Usage text for `codinghub decision` (port of `formatHelp`).
pub fn decision_help_text() -> String {
    [
        "Usage:",
        "  codinghub decision --next-id [--from <role>] [--project-root <dir>]",
        "  codinghub decision --append --title <title> --body-file <path> [--id D-###] [--date YYYY-MM-DD] [--from <role>] [--project-root <dir>]",
        "  codinghub decision --amend --id D-### --body-file <path> [--from <role>] [--project-root <dir>]",
        "",
        "Allowed roles: leader, architect (requires on-duty architect in roster.md), human.",
        "Amendment first non-empty line must start with: - **【增补 / - **【修订 / - **【勘误",
    ]
    .join("\n")
}
