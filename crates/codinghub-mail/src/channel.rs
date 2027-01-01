//! Unified channel interface shared by `m1c` and `m1d`,
//! mirroring the JS channel plugin contract under
//! `scripts/mail/channels/*.mjs` (`meta`, `validateParams`, `probe`, `deliver`,
//! optional `idle`, `inject`).

use crate::hc::{self, HcGetOutcome, HcResult};
use crate::pty_lock::HcRunner;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// Payload kind passed into a channel (`C1431`).
///
/// Intentionally implements NO `Default`: every caller must explicitly choose
/// [`PayloadKind::MailNotify`] or [`PayloadKind::RawCommand`] when constructing
/// a [`ChannelContext`], preventing silent mis-routing when a field is omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PayloadKind {
    MailNotify,
    RawCommand,
}

impl PayloadKind {
    /// Wire/string name matching legacy JS (`"mail-notify"` / `"raw-command"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MailNotify => "mail-notify",
            Self::RawCommand => "raw-command",
        }
    }
}

/// Cloneable/Debug wrapper around an injectable `m1b` [`HcRunner`].
///
/// Tests inject a fake `hc` here (mirroring JS `deps.hc`); production leaves
/// [`ChannelContext::hc_runner`] as `None` so channels call real [`hc::hc`] /
/// [`hc::hc_get`] directly.
#[derive(Clone)]
pub struct HcHook(pub Arc<dyn HcRunner>);

impl fmt::Debug for HcHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HcHook(..)")
    }
}

/// Parameter value type declared in a channel's `meta.params`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamType {
    Boolean,
    Number,
    String,
    Array,
}

/// Schema entry for one channel parameter (mirrors JS `meta.params.<key>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelParamSpec {
    pub param_type: ParamType,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub allowed_values: Vec<String>,
    pub default: Value,
}

/// Static metadata declared by each channel plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChannelMeta {
    pub name: &'static str,
    /// Required pre-steps (e.g. `["screen", "stash"]`, `["screen", "stash", "slashProbe"]`).
    pub needs: &'static [&'static str],
}

/// Input context passed into `probe` / `deliver` / `idle` / `inject`.
///
/// Intentionally has NO `Default` impl because [`Self::payload_kind`] must be
/// supplied explicitly (`C1431`). Use [`ChannelContext::new`] for ergonomic
/// construction.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelContext {
    pub project_root: Option<PathBuf>,
    pub seat: Option<String>,
    pub role: Option<String>,
    pub engine: String,
    pub terminal: Option<String>,
    pub native_id: Option<String>,
    pub cwd: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub account_dir: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub payload: String,
    /// Required payload kind — no default (`C1431`).
    pub payload_kind: PayloadKind,
    pub letter_id: Option<String>,
    pub notification_id: Option<String>,
    pub mail_ids: Vec<String>,
    pub launch_path: Option<String>,
    pub is_rotate_first_sentence: bool,
    pub fresh_pre_captured_id: Option<String>,
    /// Optional explicit model override passed into channels (`C1436` #5).
    pub model: Option<String>,
    /// Optional foreground argv snapshot for extension checks (`C1436` #5).
    pub fg_argv: Option<Vec<String>>,
    pub is_busy: bool,
    pub is_urgent: bool,
    /// Optional explicit `/proc` root override for socket discovery (`C1455` #4).
    pub proc_root: Option<PathBuf>,
    /// Optional explicit `XDG_RUNTIME_DIR` override (`C1455` #4).
    pub xdg_runtime_dir: Option<PathBuf>,
    /// Optional explicit `cc-socks` directory override (`C1455` #4).
    pub cc_socks_dir: Option<PathBuf>,
    /// Optional explicit channel asset path override (`C1455` #4).
    pub asset_path: Option<PathBuf>,
    /// Optional explicit busy hint (`Some(true)` busy, `Some(false)` idle) when
    /// no live terminal is queried (`C1455` #4).
    pub busy_override: Option<bool>,
    /// Optional explicit terminal status string (`working`/`idle`/etc.) (`C1455` #4).
    pub status_hint: Option<String>,
    /// Explicit idle flag when no status string is present (`C1455` #4).
    pub definite_idle: bool,
    /// Permit `claude-stop-hook` `probe()` even when the turn is idle (`C1455` #4).
    pub allow_idle_probe: bool,
    pub params: serde_json::Map<String, Value>,
    /// Residual untyped bag kept only for test/channel-specific hooks that do
    /// not belong on the shared struct. Prefer explicit fields above (`C1431`).
    pub extra: serde_json::Map<String, Value>,
    /// Optional injectable `hc` runner for tests; `None` calls real `m1b` `hc`.
    #[serde(skip)]
    pub hc_runner: Option<HcHook>,
    /// Cooperative cancellation flag set when a dispatcher timeout expires (`C1469` §一.2).
    /// Channels must check [`Self::is_cancelled`] before every irreversible write.
    #[serde(skip)]
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Cooperative absolute deadline for the current channel call (`C1469` §一.2).
    #[serde(skip)]
    pub deadline: Option<std::time::Instant>,
}

impl ChannelContext {
    /// Creates a new context with the required `engine`, `payload_kind`, and `payload`.
    pub fn new(
        engine: impl Into<String>,
        payload_kind: PayloadKind,
        payload: impl Into<String>,
    ) -> Self {
        Self {
            project_root: None,
            seat: None,
            role: None,
            engine: engine.into(),
            terminal: None,
            native_id: None,
            cwd: None,
            home_dir: None,
            account_dir: None,
            env: BTreeMap::new(),
            payload: payload.into(),
            payload_kind,
            letter_id: None,
            notification_id: None,
            mail_ids: Vec::new(),
            launch_path: None,
            is_rotate_first_sentence: false,
            fresh_pre_captured_id: None,
            model: None,
            fg_argv: None,
            is_busy: false,
            is_urgent: false,
            proc_root: None,
            xdg_runtime_dir: None,
            cc_socks_dir: None,
            asset_path: None,
            busy_override: None,
            status_hint: None,
            definite_idle: false,
            allow_idle_probe: false,
            params: serde_json::Map::new(),
            extra: serde_json::Map::new(),
            hc_runner: None,
            cancel: None,
            deadline: None,
        }
    }

    /// Returns `true` if the cooperative cancellation flag is set or the deadline has passed.
    pub fn is_cancelled(&self) -> bool {
        if self
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
        {
            return true;
        }
        if let Some(dl) = self.deadline
            && std::time::Instant::now() >= dl
        {
            return true;
        }
        false
    }

    /// Returns remaining milliseconds until [`Self::deadline`], or `fallback_ms` if unset.
    pub fn remaining_ms(&self, fallback_ms: u64) -> u64 {
        match self.deadline {
            Some(dl) => dl
                .saturating_duration_since(std::time::Instant::now())
                .as_millis() as u64,
            None => fallback_ms,
        }
    }

    /// Calls the injected fake `hc` runner (if any), else real `m1b` [`hc::hc`].
    pub fn hc(&self, args: &[String], timeout_ms: u64) -> HcResult {
        match &self.hc_runner {
            Some(hook) => hook.0.hc(args, timeout_ms),
            None => hc::hc(args, timeout_ms),
        }
    }

    /// Queries terminal metadata via `m1b` `hc get <term>` (respecting [`Self::hc_runner`]).
    pub fn hc_get(&self, term: &str) -> HcGetOutcome {
        let raw = self.hc(&["get".to_string(), term.to_string()], 20_000);
        hc::parse_hc_get_result(raw)
    }
}

/// Result of `probe(ctx)` — whether the channel is currently reachable/ready.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelProbe {
    pub available: bool,
    pub reason: Option<String>,
    pub details: Option<Value>,
}

impl ChannelProbe {
    pub fn available() -> Self {
        Self {
            available: true,
            reason: None,
            details: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            available: false,
            reason: Some(reason.into()),
            details: None,
        }
    }
}

/// Outcome of `deliver(ctx)`.
///
/// Mirrors legacy JS `scripts/mail/steps/dispatch.mjs:833-899` (`C1430`,
/// contract erratum 22) — three states only:
/// - `queued` (`ok=true, delivered=true, uncertain=false`): ack confirmed.
/// - `rejected` (`ok=false, delivered=false, uncertain=false`): definitely not
///   delivered; dispatcher immediately tries the next channel.
/// - `unknown` (`ok=false, delivered=false, uncertain=true`): written out but
///   no ack arrived or connection dropped mid-way. Dispatcher waits full
///   `ackTimeoutMs` (accepting late ack if it arrives), then **tries the next
///   channel while keeping the lock** (`cleanupSiblingSpools` clears leftovers
///   after another channel succeeds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelOutcome {
    pub ok: bool,
    pub channel: String,
    pub delivered: bool,
    /// Equivalent to legacy `unknown`: written without confirmed ack or broke
    /// mid-write. Dispatcher waits `ackTimeoutMs`, then falls through to the
    /// next channel while holding the lock (`C1430`). Field name unchanged.
    pub uncertain: bool,
    pub reason: Option<String>,
    pub ack: Option<Value>,
    pub details: Option<Value>,
}

impl ChannelOutcome {
    pub fn delivered(channel: impl Into<String>, ack: Option<Value>) -> Self {
        Self {
            ok: true,
            channel: channel.into(),
            delivered: true,
            uncertain: false,
            reason: None,
            ack,
            details: None,
        }
    }

    pub fn failed(channel: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            channel: channel.into(),
            delivered: false,
            uncertain: false,
            reason: Some(reason.into()),
            ack: None,
            details: None,
        }
    }

    pub fn uncertain(channel: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            channel: channel.into(),
            delivered: false,
            uncertain: true,
            reason: Some(reason.into()),
            ack: None,
            details: None,
        }
    }
}

/// Unified trait implemented by all 9 delivery channels (`m1c` + `m1d`).
pub trait MailChannel: Send + Sync {
    /// Static metadata (`name` and required `needs`).
    fn meta(&self) -> ChannelMeta;

    /// Validate merged channel parameters from `engines.json`.
    fn validate_params(&self, params: &serde_json::Map<String, Value>) -> Result<(), String> {
        let _ = params;
        Ok(())
    }

    /// Check whether this channel can currently reach the target seat.
    fn probe(&self, ctx: &ChannelContext) -> ChannelProbe;

    /// Deliver `ctx.payload` over this channel.
    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome;

    /// Optional channel-native idle check (`None` if channel doesn't implement `idle`).
    fn idle(&self, ctx: &ChannelContext) -> Option<bool> {
        let _ = ctx;
        None
    }

    /// Optional launch-time injection descriptor (mirrors JS `inject`).
    /// Returns `Ok(None)` when this channel does not inject at launch,
    /// `Ok(Some(desc))` on success, or `Err(reason)` on failure (never swallowed, `C1431`).
    fn inject(&self, ctx: &ChannelContext) -> Result<Option<Value>, String> {
        let _ = ctx;
        Ok(None)
    }
}
