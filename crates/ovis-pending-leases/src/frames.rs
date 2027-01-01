//! Wire frames, validation, and SHA-256 request fingerprinting for `pendingFrames`
//! (`submit` and `pending-action`) in `server/core/pending.ts`.

use std::collections::BTreeMap;

use ovis_core_terminals::is_valid_receipt_resume_id;
use ovis_pending_queue::{PendingMessage, RemovalOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Maximum JS safe integer (`Number.MAX_SAFE_INTEGER`).
pub const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Minimum JS safe integer (`Number.MIN_SAFE_INTEGER`).
pub const MIN_SAFE_INTEGER: i64 = -9_007_199_254_740_991;

/// Delivery mode on a `submit` frame (`message.delivery`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    #[default]
    Immediate,
    Queue,
    Hold,
}

impl DeliveryMode {
    /// Returns the wire string representation (`"immediate"`, `"queue"`, `"hold"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Immediate => "immediate",
            Self::Queue => "queue",
            Self::Hold => "hold",
        }
    }

    /// Returns `true` for `queue` or `hold` (`waits`).
    #[must_use]
    pub const fn waits(self) -> bool {
        matches!(self, Self::Queue | Self::Hold)
    }
}

/// Incoming client `submit` frame (`Frame<"submit">`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitFrame {
    pub id: i64,
    pub pane_id: String,
    pub text: String,
    pub payload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_draft: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_anyway: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resend_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resend_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_key: Option<String>,
}

impl SubmitFrame {
    /// Constructs a minimal immediate or queued/held `SubmitFrame`.
    #[must_use]
    pub fn new(
        id: i64,
        pane_id: impl Into<String>,
        text: impl Into<String>,
        payload: impl Into<String>,
        delivery: Option<DeliveryMode>,
    ) -> Self {
        Self {
            id,
            pane_id: pane_id.into(),
            text: text.into(),
            payload: payload.into(),
            delivery: delivery.map(|d| d.as_str().to_owned()),
            typed: None,
            clear_draft: None,
            send_anyway: None,
            resend_id: None,
            resend_generation: None,
            agent_only: None,
            command_key: None,
        }
    }
}

/// Action kind on a `pending-action` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingActionKind {
    Steer,
    Discard,
}

/// Incoming client `pending-action` frame (`Frame<"pending-action">`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingActionFrame {
    pub id: i64,
    pub pane_id: String,
    pub pending_id: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resend_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawal_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_ended: Option<bool>,
}

impl PendingActionFrame {
    /// Constructs a `steer` or `discard` action frame.
    #[must_use]
    pub fn new(
        id: i64,
        pane_id: impl Into<String>,
        pending_id: impl Into<String>,
        action: PendingActionKind,
    ) -> Self {
        Self {
            id,
            pane_id: pane_id.into(),
            pending_id: pending_id.into(),
            action: match action {
                PendingActionKind::Steer => "steer".to_owned(),
                PendingActionKind::Discard => "discard".to_owned(),
            },
            resend_generation: None,
            withdrawal_only: None,
            launch_ended: None,
        }
    }
}

/// Removal notice sent on `pending-messages` frames (`PendingRemoval`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRemovalFrame {
    pub id: String,
    pub outcome: RemovalOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed: Option<bool>,
}

/// Held-receipt resume payload attached to `pending-messages` (`heldPart`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldPart {
    pub held: Vec<String>,
    pub held_ms: BTreeMap<String, u64>,
    pub held_until: BTreeMap<String, u64>,
    pub server_time: u64,
}

/// Outgoing server frames emitted by `PendingController`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum PendingServerFrame {
    PendingMessages {
        pane_id: String,
        messages: Vec<PendingMessage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        removed: Option<Vec<PendingRemovalFrame>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        held: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        held_ms: Option<BTreeMap<String, u64>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        held_until: Option<BTreeMap<String, u64>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_time: Option<u64>,
    },
    SubmitResult {
        id: i64,
        pane_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending: Option<PendingMessage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        typed_now: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replayed: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sending_at: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        draft: Option<String>,
        #[serde(default, rename = "box", skip_serializing_if = "Option::is_none")]
        box_content: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<Map<String, Value>>,
    },
    PendingResult {
        id: i64,
        pane_id: String,
        pending_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sending_at: Option<String>,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Computes lowercase hex SHA-256 of `input` using `sha2::Sha256`.
#[must_use]
pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Computes the idempotency fingerprint for a `submit` frame (`requestFingerprint`).
#[must_use]
pub fn request_fingerprint(frame: &SubmitFrame, agent_only: bool) -> String {
    let delivery = frame.delivery.as_deref().unwrap_or("immediate");
    let tuple = serde_json::json!([
        frame.pane_id,
        frame.text,
        frame.payload,
        delivery,
        agent_only,
    ]);
    sha256_hex(&tuple.to_string())
}

/// Returns `true` when `key` matches `RECEIPT_RESUME_ID` (lowercase UUID v4).
#[must_use]
pub fn is_valid_command_key(key: &str) -> bool {
    is_valid_receipt_resume_id(key)
}

/// Returns `true` when `n` is within JavaScript's `Number.isSafeInteger` bounds.
#[must_use]
pub const fn is_safe_integer(n: i64) -> bool {
    n >= MIN_SAFE_INTEGER && n <= MAX_SAFE_INTEGER
}

/// Result of validating a `SubmitFrame`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitValidationError {
    /// Emits `{ type: "error", code: "invalid_submit", message }`.
    InvalidSubmit(String),
    /// Emits `{ type: "submit-result", ok: false, code: "invalid_delivery", message }`.
    InvalidDelivery(String),
}

/// Validates a `SubmitFrame` identically to `pendingFrames.submit` in `server/core/pending.ts`.
///
/// # Errors
/// Returns [`SubmitValidationError::InvalidSubmit`] or [`SubmitValidationError::InvalidDelivery`].
pub fn validate_submit_frame(frame: &SubmitFrame) -> Result<DeliveryMode, SubmitValidationError> {
    if !is_safe_integer(frame.id) || frame.pane_id.is_empty() {
        return Err(SubmitValidationError::InvalidSubmit(
            "id must be an integer, pane_id, text and payload strings".to_owned(),
        ));
    }

    let mode = match frame.delivery.as_deref() {
        None | Some("immediate") => DeliveryMode::Immediate,
        Some("queue") => DeliveryMode::Queue,
        Some("hold") => DeliveryMode::Hold,
        Some(_) => {
            return Err(SubmitValidationError::InvalidDelivery(
                "Use immediate delivery, or queue or hold a chat message".to_owned(),
            ));
        }
    };
    let waits = mode.waits();

    if let Some(ref key) = frame.command_key
        && (!is_valid_command_key(key) || frame.typed == Some(true) || frame.resend_id.is_some())
    {
        return Err(SubmitValidationError::InvalidDelivery(
            "Use a command key only for a chat draft, as a UUID".to_owned(),
        ));
    }

    if waits && frame.typed.is_some_and(|t| t) {
        return Err(SubmitValidationError::InvalidDelivery(
            "Use immediate delivery, or queue or hold a chat message".to_owned(),
        ));
    }

    if let Some(ref clear) = frame.clear_draft
        && (clear.is_empty() || waits || frame.typed.is_some_and(|t| t))
    {
        return Err(SubmitValidationError::InvalidDelivery(
            "Clear a terminal draft only for a chat message sent at once".to_owned(),
        ));
    }

    if let Some(send_anyway) = frame.send_anyway
        && (!send_anyway || waits || frame.clear_draft.is_some() || frame.typed.is_some_and(|t| t))
    {
        return Err(SubmitValidationError::InvalidDelivery(
            "Send anyway only a chat message sent at once, without clearing a draft".to_owned(),
        ));
    }

    if let Some(ref resend_id) = frame.resend_id
        && (resend_id.is_empty()
            || resend_id.len() > 128
            || waits
            || frame.typed == Some(true)
            || frame.clear_draft.is_some()
            || frame.send_anyway.is_some())
    {
        return Err(SubmitValidationError::InvalidDelivery(
            "Use a held-copy resend id only for an immediate chat message".to_owned(),
        ));
    }

    if let Some(generation) = frame.resend_generation
        && (!is_safe_integer(generation) || generation < 0 || frame.resend_id.is_none())
    {
        return Err(SubmitValidationError::InvalidDelivery(
            "A resend generation must be a nonnegative integer with a held-copy id".to_owned(),
        ));
    }

    if let Some(agent_only) = frame.agent_only
        && (!agent_only || frame.typed == Some(true))
    {
        return Err(SubmitValidationError::InvalidDelivery(
            "Only a chat message can be for an agent alone, with agent_only true".to_owned(),
        ));
    }

    Ok(mode)
}

/// Validates a `PendingActionFrame` identically to `pendingFrames["pending-action"]`.
///
/// # Errors
/// Returns `(code, message)` on invalid frame fields.
pub fn validate_pending_action_frame(
    frame: &PendingActionFrame,
) -> Result<PendingActionKind, (&'static str, &'static str)> {
    let kind = match frame.action.as_str() {
        "steer" => PendingActionKind::Steer,
        "discard" => PendingActionKind::Discard,
        _ => {
            return Err((
                "invalid_pending_action",
                "Use steer or discard with a pending-message id",
            ));
        }
    };
    if !is_safe_integer(frame.id) || frame.pane_id.is_empty() || frame.pending_id.is_empty() {
        return Err((
            "invalid_pending_action",
            "Use steer or discard with a pending-message id",
        ));
    }
    if let Some(generation) = frame.resend_generation
        && (!is_safe_integer(generation) || generation < 0)
    {
        return Err((
            "invalid_pending_action",
            "A resend generation must be a nonnegative integer",
        ));
    }
    if let Some(w) = frame.withdrawal_only
        && (!w || kind != PendingActionKind::Discard)
    {
        return Err((
            "invalid_pending_action",
            "Withdrawal-only applies to discarding unsent input",
        ));
    }
    Ok(kind)
}
