//! Mail office records and DTOs, modelled on the real on-disk store
//! (1,500+ records scanned for Stage 185: `local_standard`, `external_reply`
//! and `external_dispatch` shapes) plus `scripts/protocol.mjs`,
//! `scripts/mail.mjs`, `scripts/mail-admin.mjs`, `core/l2/send.mjs`,
//! `core/l3/methods.mjs` and `initializer/src/server.mjs` portal endpoints.
//!
//! One [`MailRecord`] type losslessly covers all three on-disk shapes:
//! unknown mail types/states/dead-reasons stay intact via the extensible
//! enums, unknown fields land in `extra`, and every optional field uses
//! `double_option` to distinguish absent vs explicit `null` vs a value.

use crate::common::{ExtraFields, SignedValue, TimestampValue, double_option};
use crate::extensible_string_enum;
use serde::{Deserialize, Serialize};
use serde_json::Value;

extensible_string_enum! {
    /// Mail letter types (`scripts/protocol.mjs` type catalogue plus every
    /// type observed on disk). Unknown types are preserved verbatim as
    /// `Other` instead of erroring.
    pub enum MailType {
        Ask => "ask",
        Reply => "reply",
        Query => "query",
        Response => "response",
        Notify => "notify",
        StageDispatch => "stage_dispatch",
        StageDone => "stage_done",
        StagePass => "stage_pass",
        StageReject => "stage_reject",
        VerifyStart => "verify_start",
        VerifyDone => "verify_done",
        Nudge => "nudge",
        MailDead => "mail_dead",
        MailStuck => "mail_stuck",
        MailCircuitOpen => "mail_circuit_open",
        ScheduleTrigger => "schedule_trigger",
        SubcliDone => "subcli_done",
        RotateFirstSentence => "rotate_first_sentence",
        RotateInstruct => "rotate_instruct",
        WatchdogAlert => "watchdog_alert",
        WatchdogInquiry => "watchdog_inquiry",
        WatchdogRevived => "watchdog_revived",
        RotateRequire => "rotate_require",
        System => "system"
    }
}

extensible_string_enum! {
    /// Mailbox letter states (`scripts/mail.mjs` state machine). On-disk
    /// transition states such as `sending`/`escalated`/`claimed` and any
    /// future state are preserved as `Other`.
    pub enum MailState {
        Queued => "queued",
        Delivered => "delivered",
        Dead => "dead",
        ManualClear => "manual_clear"
    }
}

extensible_string_enum! {
    /// Dead-letter reasons (`scripts/mail.mjs` settle paths; on-disk values
    /// include `superseded`, `unhandled`, `recalled`, `rotate_cancelled`,
    /// `superseded_by_rotate`, `no_route`). Unknown reasons preserved.
    pub enum DeadReason {
        NoRoute => "no_route",
        Recalled => "recalled",
        RotateCancelled => "rotate_cancelled",
        Superseded => "superseded",
        SupersededByRotate => "superseded_by_rotate",
        Unhandled => "unhandled",
        Expired => "expired"
    }
}

/// One delivery-channel attempt inside `fallbackTrail`
/// (`scripts/mail.mjs:861-864`; every on-disk entry has exactly this shape).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FallbackAttempt {
    /// Delivery channel name.
    pub channel: String,
    /// Whether the attempt succeeded.
    pub ok: bool,
    /// Failure reason (empty on success).
    pub reason: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// In-flight delivery marker on a queued letter (`attemptInFlight`,
/// observed 4x on disk with exactly `{at, pid}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AttemptInFlight {
    /// Attempt timestamp (ms).
    pub at: i64,
    /// Courier process pid.
    pub pid: u32,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// A mail record as stored under `work/mail/<role>/{queue,delivered,dead}`.
///
/// Covers the three real on-disk shapes in one lossless type:
/// `local_standard` (signed string + epoch-ms timestamps), `external_reply`
/// (adds `origin`/`created_at`/`summary`/`body`/`idempotency_key`) and
/// `external_dispatch` (boolean `signed: false`, ISO-string `deliveredAt`/
/// `readAt`, snake_case external fields, no `system`).
///
/// Required/shared fields come first; every other field is optional and
/// uses `double_option` so that absent vs explicit `null` vs a value all
/// round-trip exactly.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailRecord {
    /// Record schema version.
    pub v: u32,
    /// Mail id.
    pub id: String,
    /// Enqueue timestamp (ms).
    pub ts: i64,
    /// Sender role/name.
    pub from: String,
    /// Recipient mailbox role.
    pub to: String,
    /// SHA-256 of the letter body.
    pub sha256: String,
    /// Signed letter text, or boolean flag on external dispatch records.
    pub signed: SignedValue,
    /// Letter state (unknown states preserved as `Other`).
    pub state: MailState,
    /// Letter type (`type`); absent vs `null` vs a value are distinct.
    #[serde(
        rename = "type",
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub type_field: Option<Option<MailType>>,
    /// Whether this is a system letter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<bool>,
    /// System letter code (e.g. rotate/watchdog codes).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub system_code: Option<Option<String>>,
    /// Delivery attempt count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<u32>,
    /// Expiry timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<Option<i64>>,
    /// Hold reason while delivery is paused.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hold_reason: Option<Option<String>>,
    /// Hold start timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hold_since: Option<Option<i64>>,
    /// Delivery channel that succeeded.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub via: Option<Option<String>>,
    /// Delivered-at timestamp: epoch ms locally, ISO string on external records.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivered_at: Option<Option<TimestampValue>>,
    /// Read-at timestamp: epoch ms locally, ISO string on external records.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_at: Option<Option<TimestampValue>>,
    /// Dead-letter reason when `state` is `dead`.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub dead_reason: Option<Option<DeadReason>>,
    /// Related stash id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stash_id: Option<Option<String>>,
    /// Target terminal for directed delivery.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub target_term: Option<Option<String>>,
    /// Target engine for directed delivery.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub target_engine: Option<Option<String>>,
    /// Terminal that actually delivered the letter.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivered_term: Option<Option<String>>,
    /// Engine that actually delivered the letter.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivered_engine: Option<Option<String>>,
    /// Escalation timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub escalated_at: Option<Option<i64>>,
    /// In-flight delivery attempt marker.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub attempt_in_flight: Option<Option<AttemptInFlight>>,
    /// Fallback-log write timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub fallback_logged_at: Option<Option<i64>>,
    /// Channel attempt trail, newest last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_trail: Option<Vec<FallbackAttempt>>,
    /// First notification timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub first_notified_at: Option<Option<i64>>,
    /// Last notify attempt timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_notify_attempt_at: Option<Option<i64>>,
    /// Notification count.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub notification_count: Option<Option<u32>>,
    /// Notification id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub notification_id: Option<Option<String>>,
    /// Last notified timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub notified_at: Option<Option<i64>>,
    /// Engine used for the last notification.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub notified_engine: Option<Option<String>>,
    /// Terminal used for the last notification.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub notified_term: Option<Option<String>>,
    /// Channel used for the last notification.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub notified_via: Option<Option<String>>,
    /// Native session id the letter is bound to.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub bound_native_id: Option<Option<String>>,
    /// Whether delivery is scoped to the bound session.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_scoped: Option<Option<bool>>,
    /// Whether the letter is urgent.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub urgent: Option<Option<bool>>,
    /// Fresh pre-captured native id (rotate pre-capture path).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub fresh_pre_captured_id: Option<Option<String>>,
    /// Stuck-counter reset timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stuck_reset_at: Option<Option<i64>>,
    /// Previous native id replaced by a rotate supersede.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub superseded_old_native_id: Option<Option<String>>,
    /// Replacement native id from a rotate supersede.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub superseded_new_native_id: Option<Option<String>>,
    /// Delivery sub-state (free-form on disk).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivery_state: Option<Option<String>>,
    /// External origin marker (`external` on external replies).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub origin: Option<Option<String>>,
    /// External creation timestamp (ISO string, snake_case wire key).
    #[serde(
        rename = "created_at",
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub created_at: Option<Option<String>>,
    /// One-line summary (external records).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub summary: Option<Option<String>>,
    /// Letter body (external records).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub body: Option<Option<String>>,
    /// External idempotency key (snake_case wire key).
    #[serde(
        rename = "idempotency_key",
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub idempotency_key: Option<Option<String>>,
    /// External mail id (snake_case wire key).
    #[serde(
        rename = "mail_id",
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mail_id: Option<Option<String>>,
    /// External message id (snake_case wire key).
    #[serde(
        rename = "msg_id",
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub msg_id: Option<Option<String>>,
    /// External sequence number.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub seq: Option<Option<i64>>,
    /// External kind (`dispatch`/`amend` on disk).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub kind: Option<Option<String>>,
    /// External task id (snake_case wire key).
    #[serde(
        rename = "task_id",
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub task_id: Option<Option<String>>,
    /// External artifact path (snake_case wire key).
    #[serde(
        rename = "artifact_path",
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub artifact_path: Option<Option<String>>,
    /// External patches directory (snake_case wire key).
    #[serde(
        rename = "patches_dir",
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub patches_dir: Option<Option<String>>,
    /// Unknown fields preserved verbatim, in wire order.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Stash metadata sidecar (`work/mail/<role>/.stash/<stashId>.json`),
/// from `scripts/mail.mjs:createStash` and `scripts/mail/steps/stash.mjs:25-32`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailStashMeta {
    /// Schema version.
    pub v: u32,
    /// Stash id.
    pub stash_id: String,
    /// Owning mailbox role.
    pub role: String,
    /// Target terminal (explicit `null` for role-default stashes).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub term: Option<Option<String>>,
    /// Target engine (explicit `null` when unset).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub engine: Option<Option<String>>,
    /// Creation timestamp (ms).
    pub created_at: i64,
    /// Stash state (`stashed`/`pending_restore`/`manual_clear`/`card`, plus
    /// any future value preserved as `Other`).
    #[serde(default)]
    pub state: MailState,
    /// Bound mail id (explicit `null` for unbound drafts).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mail_id: Option<Option<String>>,
    /// Draft text length in characters.
    pub chars: i64,
    /// SHA-256 of the draft text.
    pub sha256: String,
    /// Whether the draft was confirmed typed (present only when recorded).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub confirmed_draft: Option<Option<bool>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One stuck-mail reminder entry in `work/status/mail-stuck.json`
/// (real file: `key, event, role, reason, ids, at, via, term?, osc?,
/// lastOscAt?, oscReason?`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailStuckReminder {
    /// Dedup key.
    pub key: String,
    /// Reminder event name.
    pub event: String,
    /// Seat role the reminder targets.
    pub role: String,
    /// Reminder reason.
    pub reason: String,
    /// Stuck mail ids covered by this reminder.
    #[serde(default)]
    pub ids: Vec<String>,
    /// Reminder timestamp (ms).
    pub at: i64,
    /// Notification channel.
    pub via: String,
    /// Target terminal, when known.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub term: Option<Option<String>>,
    /// Whether an OSC notification was sent.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub osc: Option<Option<bool>>,
    /// Last OSC notification timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_osc_at: Option<Option<i64>>,
    /// Last OSC failure reason.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub osc_reason: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The `work/status/mail-stuck.json` ledger file.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailStuckLedger {
    /// Schema version.
    pub v: u32,
    /// Reminder entries.
    #[serde(default)]
    pub reminders: Vec<MailStuckReminder>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Per-letter last-event entry inside `.letter-state.json`
/// (`scripts/mail.mjs` letter-state maintenance: `{event, reason, seq}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailLogLetterState {
    /// Last log event name for the letter.
    pub event: String,
    /// Last log event reason.
    pub reason: String,
    /// Log sequence number of the last event.
    pub seq: i64,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The `log/.letter-state.json` file (`{v, seq, letters}`),
/// maintained by `scripts/mail.mjs`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LetterStateFile {
    /// Schema version.
    pub v: u32,
    /// Highest log sequence seen.
    pub seq: i64,
    /// Per-letter last-event entries keyed by mail id.
    #[serde(default)]
    pub letters: indexmap::IndexMap<String, MailLogLetterState>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One volume descriptor inside the mail-log index state file
/// (`scripts/mail.mjs` `volumeFromDisk`: `{name, start, end, count,
/// firstTs, lastTs}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailLogVolume {
    /// Volume file name.
    pub name: String,
    /// First sequence number in the volume.
    pub start: i64,
    /// Last sequence number in the volume.
    pub end: i64,
    /// Entry count in the volume.
    pub count: i64,
    /// First entry timestamp text.
    pub first_ts: String,
    /// Last entry timestamp text.
    pub last_ts: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The mail-log index state file (`{v, volumes}`), written by
/// `scripts/mail.mjs:writeIndexState`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailLogIndexFile {
    /// Schema version.
    pub v: u32,
    /// Volume descriptors in order.
    #[serde(default)]
    pub volumes: Vec<MailLogVolume>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `coord.nextId` params (`core/l3/methods.mjs` `validateCoordNextId`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CoordNextIdParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Idempotency key for replay-safe allocation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `coord.nextId` result (`core/l2/send.mjs:352-357`:
/// `{projectRoot, coordId, owner, replayed}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CoordNextIdResult {
    /// Project root the id was allocated in.
    pub project_root: String,
    /// Allocated coordination id.
    pub coord_id: String,
    /// Owning seat, or explicit `null` for host callers.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub owner: Option<Option<String>>,
    /// Whether this allocation was replayed from the idempotency store.
    #[serde(default)]
    pub replayed: bool,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `mail.send` params (`core/l3/methods.mjs:426-457` full field list, plus
/// `file` for the I-508 file-body source).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailSendParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Recipient mailbox role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Letter type (unknown types preserved as `Other`).
    #[serde(
        rename = "type",
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub type_field: Option<Option<MailType>>,
    /// Stage scalar (`optionalScalar`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stage: Option<Option<crate::common::ScalarValue>>,
    /// Coordination id scalar.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<Option<crate::common::ScalarValue>>,
    /// Round scalar.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub round: Option<Option<crate::common::ScalarValue>>,
    /// Verdict scalar.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub verdict: Option<Option<crate::common::ScalarValue>>,
    /// Pass scalar.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub pass: Option<Option<crate::common::ScalarValue>>,
    /// Fail scalar.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub fail: Option<Option<crate::common::ScalarValue>>,
    /// Block scalar.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub block: Option<Option<crate::common::ScalarValue>>,
    /// Code scalar.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub code: Option<Option<crate::common::ScalarValue>>,
    /// Metric scalar.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub metric: Option<Option<crate::common::ScalarValue>>,
    /// Role scalar.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub role: Option<Option<crate::common::ScalarValue>>,
    /// Sender override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// External sender identity, empty string preserved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_from: Option<String>,
    /// One-line summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Free-text body lines.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub free_text: Option<Option<Vec<String>>>,
    /// Wait for delivery completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait: Option<bool>,
    /// Wait timeout in ms.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub wait_timeout_ms: Option<Option<i64>>,
    /// Bypass the rotate queue gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bypass_rotate_queue: Option<bool>,
    /// Bind delivery to the caller's native session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_scoped: Option<bool>,
    /// Native session id to bind to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bound_native_id: Option<String>,
    /// System letter code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_code: Option<String>,
    /// Mark the letter urgent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub urgent: Option<bool>,
    /// Clear the target draft before delivering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clear_draft: Option<bool>,
    /// Force-send past soft gates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
    /// Idempotency key for replay-safe sending.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Body source file path (I-508).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `mail.send` result (`core/l2/send.mjs:685-699`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailSendResult {
    /// Project root the letter was enqueued in.
    pub project_root: String,
    /// Enqueued mail id.
    pub id: String,
    /// Same mail id under the `mailId` key.
    pub mail_id: String,
    /// Sender role.
    pub from: String,
    /// Recipient role.
    pub to: String,
    /// Whether the send was deduplicated by content.
    #[serde(default)]
    pub deduped: bool,
    /// Same dedupe verdict under the `deduplicated` key.
    #[serde(default)]
    pub deduplicated: bool,
    /// Whether this result was replayed from the idempotency store.
    #[serde(default)]
    pub replayed: bool,
    /// Whether the target terminal is live (explicit `null` when unknown).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub target_live: Option<Option<bool>>,
    /// Whether the letter is held for an in-progress rotate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_for_rotate: Option<bool>,
    /// Wait outcome (`delivered`/`dead`/`timeout`, or explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub wait_status: Option<Option<String>>,
    /// Non-fatal warnings collected while sending.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Human-readable send transcript.
    pub output: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `mail.read` params (`core/l3/methods.mjs:711-719` plus the optional
/// `rearmInstruction`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailReadParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Mailbox role to read (host callers must name one).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Rearm-instruction payload echoed back after reading (opaque).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rearm_instruction: Option<Option<Value>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `mail.read` result (`core/l3/methods.mjs` `handleMailRead`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailReadResult {
    /// Whether the mailbox read succeeded.
    pub ok: bool,
    /// Project root read from.
    pub project_root: String,
    /// Mailbox role read.
    pub role: String,
    /// Number of letters delivered by this read.
    pub count: i64,
    /// Delivered letter ids/records (opaque passthrough).
    #[serde(default)]
    pub delivered: Vec<Value>,
    /// Letters still queued after this read.
    pub remaining: i64,
    /// Rendered mailbox transcript.
    pub output: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `mail.admin.list` params (`scripts/mail-admin.mjs` list command).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailAdminListParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One undelivered-letter row in `mail.admin.list`
/// (`scripts/mail-admin.mjs:72-84` `listUndelivered`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailAdminListItem {
    /// Mail id.
    pub id: String,
    /// Recipient mailbox role.
    pub to: String,
    /// Sender (explicit `null` when unset).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub from: Option<Option<String>>,
    /// Letter type (explicit `null` when unset).
    #[serde(
        rename = "type",
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub type_field: Option<Option<MailType>>,
    /// Whether this is a system letter.
    #[serde(default)]
    pub system: bool,
    /// Letter state (unknown states preserved as `Other`).
    #[serde(default)]
    pub state: MailState,
    /// Hold reason (explicit `null` when not held).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hold: Option<Option<String>>,
    /// Delivery attempt count.
    #[serde(default)]
    pub attempts: i64,
    /// Last notification timestamp, or explicit `null`.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub notified_at: Option<Option<i64>>,
    /// Milliseconds since enqueue.
    #[serde(default)]
    pub waits_ms: i64,
    /// Directed target terminal (explicit `null` for role-default).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub target_term: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `mail.admin.list` result (`scripts/mail-admin.mjs:285` JSON shape).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailAdminListResult {
    /// Always `true` on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Caller role that listed the letters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// Number of undelivered letters.
    #[serde(default)]
    pub count: i64,
    /// Undelivered letter rows.
    #[serde(default)]
    pub letters: Vec<MailAdminListItem>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `mail.admin.*` action params (retry/dead/clearStash/manualSend/recall/
/// copied; `scripts/mail-admin.mjs:324-330` command surface).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailAdminActionParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Action verb (`retry`/`dead`/`clearStash`/`manualSend`/`recall`/`copied`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Mail id to act on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Mail id alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mail_id: Option<String>,
    /// Explicit mailbox role (skips the cross-mailbox id search).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Stash id for stash-scoped actions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stash_id: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `mail.admin.*` action result (`scripts/mail-admin.mjs:324-330`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailAdminActionResult {
    /// Whether the action succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Executed action verb.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Acted-on mail id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Mailbox role that owns the letter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Letter state after the action (explicit `null` in some failures).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub state: Option<Option<MailState>>,
    /// Dead-letter reason after the action.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub dead_reason: Option<Option<DeadReason>>,
    /// Whether the action was an idempotent no-op replay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent: Option<bool>,
    /// Stash files deleted by the action.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stashes_deleted: Option<i64>,
    /// Failure code/error text when `ok` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Failure error text when `ok` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One stash card inside a portal mail-state pane
/// (`initializer/src/server.mjs` `handlePortalMailState`; watch callers get
/// no `text`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailStateCard {
    /// Stash id.
    pub stash_id: String,
    /// Stash creation timestamp (ms, may be explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub created_at: Option<Option<i64>>,
    /// Draft text (absent for watch callers).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub text: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One stuck-letter card inside a portal mail-state pane
/// (`initializer/src/server.mjs` `handlePortalMailState` stuckCards;
/// never carries body text).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailStateStuckCard {
    /// Stuck mail id.
    pub id: String,
    /// Hold reason.
    pub reason: String,
    /// Hold start timestamp (ms, explicit `null` when unknown).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub held_since: Option<Option<i64>>,
    /// Stuck-ledger reminder timestamp (ms, explicit `null` when absent).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub reminded_at: Option<Option<i64>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Per-pane portal mail state (`initializer/src/server.mjs:4194-4300`
/// `handlePortalMailState`): `{phase, until, manualClear,
/// manualClearStashIds, cards, stuckCards}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailStatePane {
    /// Gate phase for the pane.
    #[serde(default)]
    pub phase: crate::gate::GatePhase,
    /// Phase expiry timestamp (explicit `null` when open-ended).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub until: Option<Option<i64>>,
    /// Whether a manual-clear stash is pending for this pane.
    #[serde(default)]
    pub manual_clear: bool,
    /// Manual-clear stash ids backing `manualClear`.
    #[serde(default)]
    pub manual_clear_stash_ids: Vec<String>,
    /// Carded stash drafts.
    #[serde(default)]
    pub cards: Vec<MailStateCard>,
    /// Escalated stuck letters.
    #[serde(default)]
    pub stuck_cards: Vec<MailStateStuckCard>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `GET /_portal/api/mail/state` result (`initializer/src/server.mjs:4194`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailStateHttpResult {
    /// Always `true` on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Per-pane mail state keyed by pane address.
    #[serde(default)]
    pub panes: indexmap::IndexMap<String, MailStatePane>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `POST /_portal/api/mail/manual-send` params (`{pane_id}`, snake_case on
/// the wire; `initializer/src/server.mjs` `handlePortalMailManualSend`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MailManualSendParams {
    /// Pane address to hand-deliver queued mail to.
    #[serde(rename = "pane_id")]
    pub pane_id: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `POST /_portal/api/mail/recall` params: exactly one of `id` / `stash_id`
/// (`initializer/src/server.mjs` `handlePortalMailRecall`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MailRecallHttpParams {
    /// Mail id to recall.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Stash id whose bound mail to recall (snake_case wire key).
    #[serde(rename = "stash_id", skip_serializing_if = "Option::is_none")]
    pub stash_id: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `POST /_portal/api/mail/copied` params (`{stash_id}`;
/// `initializer/src/server.mjs` `handlePortalMailCopied`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MailCopiedParams {
    /// Stash id whose card text was copied by the user.
    #[serde(rename = "stash_id")]
    pub stash_id: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `POST /_internal/mail/system-now` params
/// (`{root, role, id, awaitMs, engine, term}` only — never body text;
/// `initializer/src/server.mjs` `resolveInternalMailRequest`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InternalSystemNowParams {
    /// Registered project root.
    pub root: String,
    /// Mailbox role.
    pub role: String,
    /// Enqueued mail id to deliver now.
    pub id: String,
    /// Confirmation wait budget (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub await_ms: Option<Option<i64>>,
    /// Engine override validated against `[a-z0-9-]{1,16}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Terminal override.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub term: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}
