//! Self-contained 1:1 aligned type definitions for `ovis-approvals-ext`.
//!
//! Covers shared protocol, conversation-delta, approval-hub, pane-model, and
//! version-comparison types pruned to the 9 supported Ovis engines.

use serde::{Deserialize, Serialize, Serializer};

use crate::js_blank::js_trim;

/// The 9 supported Ovis engine kinds (unsupported engines such as `omo`, `copilot`,
/// and `hermes` are intentionally pruned).
pub const SUPPORTED_ENGINES: [&str; 9] = [
    "agy", "claude", "codex", "grok", "kimi", "omp", "opencode", "pi", "zcode",
];

/// Supported Ovis engine identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    Agy,
    Claude,
    Codex,
    Grok,
    Kimi,
    Omp,
    Opencode,
    Pi,
    Zcode,
}

impl EngineKind {
    /// Returns the canonical lowercase engine name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Kimi => "kimi",
            Self::Omp => "omp",
            Self::Opencode => "opencode",
            Self::Pi => "pi",
            Self::Zcode => "zcode",
        }
    }

    /// Parses a canonical engine name, returning `None` for unsupported engines.
    #[must_use]
    pub fn parse(kind: &str) -> Option<Self> {
        match kind {
            "agy" => Some(Self::Agy),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "grok" => Some(Self::Grok),
            "kimi" => Some(Self::Kimi),
            "omp" => Some(Self::Omp),
            "opencode" => Some(Self::Opencode),
            "pi" => Some(Self::Pi),
            "zcode" => Some(Self::Zcode),
            _ => None,
        }
    }
}

/// Returns `true` if `kind` is one of the 9 supported Ovis engines.
#[must_use]
pub fn is_supported_engine(kind: &str) -> bool {
    EngineKind::parse(kind).is_some()
}

/// Maximum exact integer representable in IEEE-754 double precision (`Number.MAX_SAFE_INTEGER`).
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Serializes an `f64` as an integer when it is a non-negative safe integer,
/// matching JavaScript `JSON.stringify` output.
pub(crate) fn serialize_js_number<S>(value: &f64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let v = if *value == 0.0 { 0.0 } else { *value };
    if v.is_finite() && v >= 0.0 && v.fract() == 0.0 && v <= MAX_SAFE_INTEGER as f64 {
        serializer.serialize_u64(v as u64)
    } else {
        serializer.serialize_f64(v)
    }
}

pub(crate) fn serialize_opt_js_number<S>(
    value: &Option<f64>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        Some(v) => serialize_js_number(v, serializer),
        None => serializer.serialize_none(),
    }
}

/// How much of its context an agent pane's last request filled (`shared/protocol.ts`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneContext {
    #[serde(serialize_with = "serialize_js_number")]
    pub used: f64,
    #[serde(serialize_with = "serialize_opt_js_number")]
    pub window: Option<f64>,
}

/// Kind of live assistant conversation delta (`server/conversation-delta.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeltaKind {
    Text,
    Thinking,
}

/// A live assistant text/thinking delta or reset (`server/conversation-delta.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ConversationDeltaEvent {
    Reset {
        reset: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        kind: Option<DeltaKind>,
        #[serde(rename = "final", skip_serializing_if = "Option::is_none")]
        is_final: Option<bool>,
    },
    Delta {
        kind: DeltaKind,
        delta: String,
        #[serde(rename = "itemId", skip_serializing_if = "Option::is_none")]
        item_id: Option<String>,
    },
}

/// Decision for a held approval request (`server/approvals/hub.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalDecision {
    Allow,
    Deny,
}

/// One approval an agent asks, as a card shows it (`server/approvals/hub.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub command: String,
    pub description: Option<String>,
}

/// Lifecycle phase of a turn reported by an extension hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnPhase {
    Began,
    Ended,
}

/// A turn an extension told began or ended (`server/approvals/hub.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEvent {
    pub turn: TurnPhase,
    pub prompt: Option<String>,
}

/// Command and arguments executed by an extension hook relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookCommand {
    pub command: String,
    pub args: Vec<String>,
}

/// Supported model-control transports (`shared/pane-model.ts`, pruned to the 9 engines).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneModelVia {
    Acp,
    Codex,
    Claude,
    Pi,
}

/// One model or effort the agent offers (`shared/pane-model.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneModelChoice {
    pub id: String,
    pub label: String,
}

/// A reasoning effort the agent offers (`shared/pane-model.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneModelEffort {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
}

/// What the agent says it runs, by the choices' ids (`shared/pane-model.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneModelSelection {
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Parses a string using ECMAScript `Number(s)` semantics for version-segment comparison.
#[must_use]
pub(crate) fn parse_js_number(raw: &str) -> f64 {
    let trimmed = js_trim(raw);
    if trimmed.is_empty() {
        return 0.0;
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return f64::NAN;
        }
        return u128::from_str_radix(hex, 16)
            .map(|v| v as f64)
            .unwrap_or(f64::INFINITY);
    }
    if let Some(bin) = trimmed
        .strip_prefix("0b")
        .or_else(|| trimmed.strip_prefix("0B"))
    {
        if bin.is_empty() || !bin.bytes().all(|b| b == b'0' || b == b'1') {
            return f64::NAN;
        }
        return u128::from_str_radix(bin, 2)
            .map(|v| v as f64)
            .unwrap_or(f64::INFINITY);
    }
    if let Some(oct) = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
    {
        if oct.is_empty() || !oct.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            return f64::NAN;
        }
        return u128::from_str_radix(oct, 8)
            .map(|v| v as f64)
            .unwrap_or(f64::INFINITY);
    }
    // Reject Rust-only forms like "inf", "NaN" (case-insensitive) that JS Number() rejects
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("inf") || lower.contains("nan") {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// Compares dot-separated version strings identically to `shared/agent-catalog.ts::meetsMinVersion`.
#[must_use]
pub fn meets_min_version(version: &str, min: &str) -> bool {
    let have: Vec<f64> = version.split('.').map(parse_js_number).collect();
    let need: Vec<f64> = min.split('.').map(parse_js_number).collect();
    let len = have.len().max(need.len());
    for index in 0..len {
        let left = have.get(index).copied().unwrap_or(0.0);
        let right = need.get(index).copied().unwrap_or(0.0);
        if left != right {
            return left > right;
        }
    }
    true
}
