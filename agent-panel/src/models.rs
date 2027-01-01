use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Codex,
    #[serde(alias = "agy")]
    Antigravity,
    Gemini,
    Zcode,
    Grok,
    Copilot,
    Kimi,
    Pi,
    Omp,
    Devin,
    Muse,
    Opencode,
}

impl AgentKind {
    pub const ALL: [AgentKind; 13] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Antigravity,
        AgentKind::Gemini,
        AgentKind::Zcode,
        AgentKind::Grok,
        AgentKind::Copilot,
        AgentKind::Kimi,
        AgentKind::Pi,
        AgentKind::Omp,
        AgentKind::Devin,
        AgentKind::Muse,
        AgentKind::Opencode,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Antigravity => "antigravity",
            AgentKind::Gemini => "gemini",
            AgentKind::Zcode => "zcode",
            AgentKind::Grok => "grok",
            AgentKind::Copilot => "copilot",
            AgentKind::Kimi => "kimi",
            AgentKind::Pi => "pi",
            AgentKind::Omp => "omp",
            AgentKind::Devin => "devin",
            AgentKind::Muse => "muse",
            AgentKind::Opencode => "opencode",
        }
    }

    pub fn default_binary(&self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Antigravity => "agy",
            AgentKind::Gemini => "gemini",
            AgentKind::Zcode => "zcode",
            AgentKind::Grok => "grok",
            AgentKind::Copilot => "copilot",
            AgentKind::Kimi => "kimi",
            AgentKind::Pi => "pi",
            AgentKind::Omp => "omp",
            AgentKind::Devin => "devin",
            AgentKind::Muse => "muse",
            AgentKind::Opencode => "opencode",
        }
    }

    /// Whether the platform accepts third-party API preset injection ("新建 API 预设").
    /// `zcode` / `devin` / `antigravity` / `gemini` / `opencode` only support official
    /// auth / live-snapshot login (stage-049: opencode 收口为官方鉴权).
    /// D4（088 S2）：`omp` 已退出配置体系，仅保留历史档案展示与已有实例启动。
    pub fn supports_api_preset(&self) -> bool {
        !matches!(
            self,
            AgentKind::Zcode
                | AgentKind::Devin
                | AgentKind::Antigravity
                | AgentKind::Gemini
                | AgentKind::Opencode
                | AgentKind::Omp
        )
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AgentKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(AgentKind::Claude),
            "codex" => Ok(AgentKind::Codex),
            "antigravity" | "agy" => Ok(AgentKind::Antigravity),
            "gemini" => Ok(AgentKind::Gemini),
            "zcode" | "zcode-cli" => Ok(AgentKind::Zcode),
            "grok" => Ok(AgentKind::Grok),
            "copilot" | "github-copilot" | "github_copilot" | "gh-copilot" => {
                Ok(AgentKind::Copilot)
            }
            "kimi" | "kimi-cli" | "kimi-code" => Ok(AgentKind::Kimi),
            "pi" | "pi-coding-agent" => Ok(AgentKind::Pi),
            "omp" | "oh-my-pi" => Ok(AgentKind::Omp),
            "devin" | "devin-cli" => Ok(AgentKind::Devin),
            "muse" | "muse-code" => Ok(AgentKind::Muse),
            "opencode" | "opencode-cli" => Ok(AgentKind::Opencode),
            other => anyhow::bail!("unsupported agent kind: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    LiveSnapshot,
    #[serde(rename = "oauth")]
    OAuth,
    ApiKey,
}

impl AuthKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AuthKind::LiveSnapshot => "live_snapshot",
            AuthKind::OAuth => "oauth",
            AuthKind::ApiKey => "api_key",
        }
    }
}

impl fmt::Display for AuthKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AuthKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "live_snapshot" => Ok(AuthKind::LiveSnapshot),
            "oauth" => Ok(AuthKind::OAuth),
            "api_key" => Ok(AuthKind::ApiKey),
            other => anyhow::bail!("unsupported auth kind: {other}"),
        }
    }
}

/// Encrypted secret payload stored on disk. Never serialized directly to API responses.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretPayload {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub extra_env: HashMap<String, String>,
    /// Relative path -> UTF-8 content or `"base64:<encoded>"` for binary snapshots.
    #[serde(default)]
    pub files: HashMap<String, String>,
    /// Non-secret structured platform options (auth mode, model slots, wire_api, etc.).
    #[serde(default)]
    pub provider_options: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub group: Option<String>,
    pub remaining_percent: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub reset_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub balance_text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    pub supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_email: Option<String>,
    #[serde(default)]
    pub windows: Vec<QuotaWindow>,
    #[serde(default)]
    pub is_forbidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshQuotasRequest {
    pub agent: Option<AgentKind>,
    pub profile_ids: Option<Vec<String>>,
}

/// Per-profile non-secret runtime tunables persisted in `profiles.runtime_settings_json`.
/// Field names / types / serde attributes are the stage-026 S2/S3 wire contract:
/// camelCase on the wire; both maps default to empty and are omitted when empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileRuntimeSettings {
    pub default_model: Option<String>,
    pub default_thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub model_thinking_levels: HashMap<String, String>,
    pub subagent_model: Option<String>,
    pub subagent_thinking_level: Option<String>,
    pub auto_compact_enabled: Option<bool>,
    pub auto_compact_trigger_tokens: Option<u64>,
    pub auto_compact_keep_recent_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub model_compact_overrides: HashMap<String, u64>,
    /// Stage-088 (C158): symbolic compact trigger expression such as `"80%"`,
    /// `"800K"`, `"0.5M"` or a plain numeric string. Consumed by `agy` and
    /// `opencode`; legacy archives without this field deserialize to `None`
    /// and keep using `auto_compact_trigger_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_trigger_expr: Option<String>,
    /// Stage-088 (C158): per-model `keepRecentTokens` overrides, keyed by
    /// provider-qualified model id for Pi's
    /// `compaction.modelOverrides.<provider/id>.keepRecentTokens`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub model_keep_recent_overrides: HashMap<String, u64>,
    /// Stage-088 (C158): Claude "include built-in subagents" switch
    /// (`CLAUDE_CODE_SUBAGENT_MODEL_FORCE`). `None` means "not explicitly
    /// overridden" and is treated as enabled — see
    /// [`Self::effective_subagent_model_force`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_model_force: Option<bool>,
    /// Stage-028 S1: authoritative enabled-model list (order-sensitive).
    /// `None` keeps the provider's model catalog untouched (stage-027
    /// behavior); `Some(vec)` rebuilds the third-party catalog in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_models: Option<Vec<RuntimeModelOption>>,
}

impl ProfileRuntimeSettings {
    /// True when every tunable is unset (nothing for providers to apply).
    pub fn is_empty(&self) -> bool {
        self.default_model.is_none()
            && self.default_thinking_level.is_none()
            && self.model_thinking_levels.is_empty()
            && self.subagent_model.is_none()
            && self.subagent_thinking_level.is_none()
            && self.auto_compact_enabled.is_none()
            && self.auto_compact_trigger_tokens.is_none()
            && self.auto_compact_keep_recent_tokens.is_none()
            && self.model_compact_overrides.is_empty()
            && self.auto_compact_trigger_expr.is_none()
            && self.model_keep_recent_overrides.is_empty()
            && self.subagent_model_force.is_none()
            && self.enabled_models.is_none()
    }

    /// Claude's built-in subagents are included unless explicitly disabled:
    /// a missing `subagentModelForce` reads back as `true`.
    pub fn effective_subagent_model_force(&self) -> bool {
        self.subagent_model_force.unwrap_or(true)
    }
}

/// A selectable model entry offered to the runtime-settings editor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeModelOption {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_levels: Option<Vec<String>>,
}

/// I-029 (S1 → S4 contract): one model entry inside the read-only
/// rotate-capabilities list. Field names/casing are frozen — the `:7320`
/// three-level cascade popup consumes this JSON verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateModelCapability {
    pub id: String,
    pub label: String,
    /// Empty array = the model has no thinking levels.
    #[serde(default)]
    pub efforts: Vec<String>,
    /// `null` when the model declares no default effort.
    pub default_effort: Option<String>,
}

/// I-029 (S1 → S4 contract): read-only capability entry for one orchestration
/// platform. Emitted only for agents that are installed AND have an active
/// default profile; strictly zero secrets.
/// Stage 165 (B3): 每个可用环境/profile 独立携带其所属环境目录的精确模型列表，
/// 供前端换引擎弹窗按选中 `profileId` 即时切换模型下拉项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateProfileCapability {
    pub profile_id: String,
    pub profile_name: String,
    pub auth_kind: String,
    pub is_active_default: bool,
    pub is_host_default: bool,
    pub authed: bool,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub models: Vec<RotateModelCapability>,
}

/// Stage 165 (C3): 零密钥环境目录元数据缓存条目（严禁落盘任何密钥/Token）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvMetaCacheEntry {
    pub agent: String,
    pub profile_id: String,
    pub env_dir: String,
    pub authed: bool,
    pub models: Vec<String>,
    pub scanned_at: String,
    pub mtime_digest: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvMetaCacheFile {
    pub updated_at: String,
    #[serde(default)]
    pub entries: HashMap<String, EnvMetaCacheEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateAgentCapability {
    pub agent: AgentKind,
    /// Fixed orchestration engine id (`claude`/`codex`/`agy`/`pi`/`kimi`).
    pub engine: String,
    pub label: String,
    pub binary: String,
    pub installed: bool,
    pub profile_id: Option<String>,
    pub profile_name: Option<String>,
    pub auth_kind: String,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    /// `kimi` is `false`: the Kimi CLI takes no effort flag.
    pub supports_effort_cli: bool,
    pub models: Vec<RotateModelCapability>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<RotateProfileCapability>,
}

/// I-029 (S1 → S4 contract): `GET /api/v1/system/rotate-capabilities` and the
/// atomically-written `<data_dir>/rotate-capabilities.json` snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateCapabilitiesResponse {
    pub updated_at: String,
    pub agents: Vec<RotateAgentCapability>,
}

/// Which runtime settings a given agent / auth kind can actually honor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRuntimeCapabilities {
    pub supported: bool,
    #[serde(default)]
    pub supports_default_model: bool,
    #[serde(default)]
    pub supports_global_thinking: bool,
    #[serde(default)]
    pub supports_per_model_thinking: bool,
    #[serde(default)]
    pub thinking_levels: Vec<String>,
    #[serde(default)]
    pub per_model_thinking_levels: Vec<String>,
    #[serde(default)]
    pub supports_subagent_model: bool,
    #[serde(default)]
    pub supports_subagent_thinking: bool,
    #[serde(default)]
    pub subagent_thinking_levels: Vec<String>,
    #[serde(default)]
    pub supports_auto_compact_toggle: bool,
    #[serde(default)]
    pub supports_auto_compact_trigger: bool,
    #[serde(default)]
    pub supports_per_model_compact: bool,
    #[serde(default)]
    pub supports_keep_recent_tokens: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_compact_tokens: Option<u64>,
    /// Stage-088 S8 / D2.2: per-setting `partial_note` hints, keyed by the
    /// TOML setting name (`default_thinking`, `subagent_model`, …).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub setting_notes: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Response for `GET /profiles/{id}/runtime-settings`: current settings,
/// the profile-specific model options and the agent capability matrix
/// (S2 `get_profile_runtime_settings` / S3 editor panel).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileRuntimeSettingsResponse {
    pub runtime_settings: ProfileRuntimeSettings,
    #[serde(default)]
    pub available_models: Vec<RuntimeModelOption>,
    pub capabilities: AgentRuntimeCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_fallback: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_model_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_models: Vec<String>,
}

/// Stage-049: response for the Pi-family global runtime-settings endpoints
/// (`GET|PUT /api/v1/agents/{agent}/global-runtime-settings`, `{agent}` only
/// `pi` / `omp`). One shared runtime configuration per agent directory —
/// `active_providers` mirrors the providers currently live in the agent's
/// `auth.json`, and `available_models` only ever contains candidates from
/// those providers, every id qualified `<provider_id>/<model_id>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalRuntimeSettingsResponse {
    pub runtime_settings: ProfileRuntimeSettings,
    pub available_models: Vec<RuntimeModelOption>,
    pub capabilities: AgentRuntimeCapabilities,
    pub active_providers: Vec<String>,
    pub max_enabled_models: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveProjectEntry {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveProjectsResponse {
    pub projects: Vec<ActiveProjectEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSummary {
    pub id: String,
    pub agent: AgentKind,
    pub name: String,
    pub auth_kind: AuthKind,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub credential_hint: Option<String>,
    pub tags: Vec<String>,
    pub notes: Option<String>,
    pub is_active_default: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_checked_at: Option<String>,
    pub last_check_status: Option<String>,
    pub last_check_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<QuotaSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_settings: Option<ProfileRuntimeSettings>,
    /// I-029 / I-047: last non-empty runtime model list persisted by
    /// `refresh_profile_runtime_models` (`cached_models_json`; ids/names/
    /// context windows/effort levels only — never secrets). Survives restarts
    /// so the read-only rotate-capabilities snapshot can be rebuilt with zero
    /// network access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_models: Option<Vec<RuntimeModelOption>>,
    /// I-064: Pi-only live annotation resolved per request against the host
    /// `~/.pi/agent/auth.json`. `None` (omitted on the wire) for every non-Pi
    /// card and for Pi cards that are not API-key cards; `Some(provider_id)`
    /// for every Pi API-key card (I-064 same-provider mutex: at most one card
    /// per provider id carries `pi_live_enabled == Some(true)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_live_enabled: Option<bool>,
    /// 074 S1 (T256) / D-021 补记：运行态派生的宿主默认目录标注。非 DB 字段
    /// （零迁移、写路径恒默认 `None`），读路径统一由
    /// `api::profiles::annotate_host_default_metadata_one` 实时重算：仅五家
    /// 零拷贝平台的 OAuth 卡在命中内置坑位 id（`builtin-host-*`）或解密零
    /// token 指针解析为宿主默认目录时为 `Some(true)`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_host_default: Option<bool>,
    /// 074 S1：运行态派生的宿主默认目录旧第三方 API 残留清单（D-021 口径
    /// `inspect_host_api_remnants`，纯只读零网络）。仅当 `is_host_default ==
    /// Some(true)` 且残留非空时填充；绝不含任何密钥内容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_api_remnants: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDetail {
    #[serde(flatten)]
    pub summary: ProfileSummary,
    pub has_api_key: bool,
    pub extra_env_keys: Vec<String>,
    pub snapshot_files: Vec<String>,
    #[serde(default)]
    pub provider_options: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateProfileRequest {
    pub agent: AgentKind,
    pub name: String,
    pub auth_kind: Option<AuthKind>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub extra_env: Option<HashMap<String, String>>,
    pub tags: Option<Vec<String>>,
    pub notes: Option<String>,
    pub files: Option<HashMap<String, String>>,
    pub provider_options: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportLiveRequest {
    pub agent: AgentKind,
    pub name: String,
    pub tags: Option<Vec<String>>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthStartRequest {
    pub agent: AgentKind,
    pub name: Option<String>,
    pub tags: Option<Vec<String>>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthStartResponse {
    pub session_id: String,
    pub agent: AgentKind,
    pub auth_url: String,
    pub redirect_uri: String,
    pub mode: String,
    pub instructions: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthCompleteRequest {
    pub callback_input: String,
    pub name: Option<String>,
    pub tags: Option<Vec<String>>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthSessionStatusResponse {
    pub session_id: String,
    pub agent: AgentKind,
    pub status: String,
    pub error: Option<String>,
    pub profile: Option<ProfileSummary>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportOAuthRequest {
    pub agent: AgentKind,
    pub name: Option<String>,
    pub raw_json: Option<String>,
    pub tags: Option<Vec<String>>,
    pub notes: Option<String>,
}

/// D-015 方案 A1：新建 Antigravity 账号卡（零 token 入库）。
/// `mode` 仅支持 `"host-default"`（宿主主号，HOME 指向宿主）与 `"isolated"`
/// （独立副号，在 `antigravity_accounts_dir()` 下创建专属账号目录）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAntigravityAccountRequest {
    pub name: String,
    pub mode: String,
    pub tags: Option<Vec<String>>,
    pub notes: Option<String>,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProfileRequest {
    pub name: Option<String>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub extra_env: Option<HashMap<String, String>>,
    #[serde(default)]
    pub extra_env_patch: Option<BTreeMap<String, Option<String>>>,
    #[serde(default)]
    pub clear_api_key: Option<bool>,
    pub tags: Option<Vec<String>>,
    pub notes: Option<String>,
    pub provider_options: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestEndpointRequest {
    pub agent: AgentKind,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub profile_id: Option<String>,
    #[serde(default)]
    pub provider_options: HashMap<String, String>,
    /// Optional explicit `/models` URL probed first by `fetch-models`
    /// (e.g. DeepSeek Anthropic endpoint -> `https://api.deepseek.com/models`).
    #[serde(default)]
    pub models_url_override: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestEndpointResponse {
    pub ok: bool,
    pub status_code: Option<u16>,
    pub latency_ms: u64,
    pub endpoint_url: String,
    pub message: String,
    #[serde(default)]
    pub models_sample: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

/// Per-model metadata extracted from an upstream `/models` listing.
/// All metadata fields are optional: vendors expose varying subsets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchedModelDetail {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub reasoning_levels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub default_reasoning_level: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub supported_endpoints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchModelsResponse {
    pub ok: bool,
    pub status_code: Option<u16>,
    pub latency_ms: u64,
    pub endpoint_url: String,
    pub message: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub model_details: Vec<FetchedModelDetail>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileCheckResult {
    pub ok: bool,
    pub status: String,
    pub message: String,
    pub details: HashMap<String, String>,
    pub checked_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRecord {
    pub id: String,
    pub agent: AgentKind,
    pub reason: String,
    pub backup_dir: String,
    pub files: Vec<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_base_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliStatus {
    pub name: String,
    pub binary: String,
    pub installed: bool,
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HerdrStatus {
    pub connected: bool,
    pub socket_path: String,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveDefaultInfo {
    pub profile_id: Option<String>,
    pub profile_name: Option<String>,
    pub detected_live: bool,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemCounts {
    pub profiles_total: usize,
    pub profiles_by_agent: HashMap<AgentKind, usize>,
    pub running_instances: usize,
    pub backups_total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkInfo {
    pub bind_host: String,
    pub port: u16,
    pub allowed_cidrs: Vec<String>,
    pub access_urls: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemOverview {
    pub version: String,
    pub data_dir: String,
    pub clis: Vec<CliStatus>,
    pub herdr: HerdrStatus,
    pub counts: SystemCounts,
    pub active_defaults: HashMap<AgentKind, ActiveDefaultInfo>,
    pub network: NetworkInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineLaunchMeta {
    pub binary: String,
    pub full_access_flags: Vec<String>,
    pub full_access_hint: String,
    pub supports_resume: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemEnginesResponse {
    pub engines: HashMap<AgentKind, EngineLaunchMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredSession {
    pub agent: AgentKind,
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_instance_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_instance_address: Option<String>,
    #[serde(default)]
    pub project_active: bool,
    /// 会话新生（rotate）对外状态：`rotating` / `rotating_blocked`，正常态为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<String>,
    /// 鉴权 Profile 名称（I-155）：运行中会话取所在实例的 Profile；历史会话按零拷贝
    /// 账号目录反查，宿主默认登录为 "宿主默认"，无法确定或非零拷贝平台为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    /// 零拷贝副号归属账号卡 id：仅当历史会话被无歧义归属到某个零拷贝副号账号目录
    /// 时填充（供前端删除/恢复时透传定位副号根目录）；宿主发现与无法确定归属时为
    /// `None`（省略序列化）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    /// D-112：是否允许从历史会话列表恢复（Codex 第三方 API 历史会话为 `false`，其余为 `true`）。
    #[serde(default = "default_true")]
    pub resumable: bool,
    /// D-112：不可恢复时的只读提示文案。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresumable_reason: Option<String>,
    /// D-112 (D-103 修订)：Claude 历史会话曾使用第三方 API 时为 `true`，
    /// 前端点击「恢复会话」前弹出原生账号额度确认框。
    #[serde(default)]
    pub resume_uses_native_account: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeSessionRequest {
    pub agent: AgentKind,
    pub session_id: String,
    #[serde(default)]
    pub profile_id: Option<String>,
    pub cwd: String,
    pub name: Option<String>,
    #[serde(default)]
    pub full_access: bool,
    pub extra_args: Option<Vec<String>>,
    pub initial_prompt: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchInstanceProfileRequest {
    pub profile_id: String,
    pub session_id: Option<String>,
    #[serde(default)]
    pub full_access: bool,
}

/// D-112：运行中活会话「原壳换号」单个可选官方环境条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchOptionItem {
    pub profile_id: String,
    pub name: String,
    pub is_native: bool,
    pub is_current: bool,
    pub selectable: bool,
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
}

/// D-112：`GET /api/v1/instances/{target}/switch-options` 响应体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchOptionsResponse {
    pub agent: AgentKind,
    pub allowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_profile_name: Option<String>,
    pub is_api_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<String>,
    pub options: Vec<SwitchOptionItem>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartInstanceRequest {
    pub session_id: Option<String>,
    #[serde(default = "default_true")]
    pub full_access: bool,
}

impl Default for RestartInstanceRequest {
    fn default() -> Self {
        Self {
            session_id: None,
            full_access: true,
        }
    }
}

/// D2：subcli 子代理池的只读聚合条目（tmux 字段 + 按任务号关联的 meta 字段）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubcliPoolEntry {
    pub session: String,
    pub window: String,
    pub pane_id: String,
    pub pane_pid: u32,
    pub pane_dead: bool,
    /// tmux `@codinghub_job` 标签原值；无标签时为空字符串。
    pub job: String,
    pub meta_found: bool,
    pub project_dir: Option<String>,
    pub project_name: Option<String>,
    pub subcli: Option<String>,
    pub parent_name: Option<String>,
    pub parent_term: Option<String>,
    pub parent_native_id: Option<String>,
    pub cli: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub role: Option<String>,
    pub status: Option<String>,
    pub title: Option<String>,
    pub started_at: Option<String>,
    pub attempts: Option<u64>,
    pub review_resumes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceView {
    pub name: String,
    pub address: String,
    pub agent: Option<AgentKind>,
    pub profile_id: Option<String>,
    pub profile_name: Option<String>,
    pub managed_by_panel: bool,
    pub cwd: String,
    pub state: String,
    pub status: Option<String>,
    pub turn: Option<u64>,
    pub attach_command: String,
    pub labels: HashMap<String, String>,
    pub profile_dir: Option<String>,
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_shell: Option<bool>,
    /// 会话新生（rotate）对外状态：`rotating` / `rotating_blocked`，正常态为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StoredInstanceRecord {
    pub name: String,
    pub herdr_address: Option<String>,
    pub agent: AgentKind,
    pub profile_id: String,
    pub profile_name: String,
    pub cwd: String,
    pub profile_dir: String,
    pub extra_args: Vec<String>,
    pub created_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_kind_all_and_aliases_roundtrip() {
        assert_eq!(AgentKind::ALL.len(), 13);
        for kind in AgentKind::ALL {
            assert_eq!(AgentKind::from_str(kind.as_str()).unwrap(), kind);
            assert!(!kind.default_binary().is_empty());
        }
        assert_eq!(
            AgentKind::from_str("opencode-cli").unwrap(),
            AgentKind::Opencode
        );
        assert_eq!(
            AgentKind::from_str("github-copilot").unwrap(),
            AgentKind::Copilot
        );
        assert_eq!(
            AgentKind::from_str("github_copilot").unwrap(),
            AgentKind::Copilot
        );
        assert_eq!(
            AgentKind::from_str("gh-copilot").unwrap(),
            AgentKind::Copilot
        );
        assert_eq!(AgentKind::from_str("kimi-cli").unwrap(), AgentKind::Kimi);
        assert_eq!(AgentKind::from_str("kimi-code").unwrap(), AgentKind::Kimi);
        assert_eq!(
            AgentKind::from_str("pi-coding-agent").unwrap(),
            AgentKind::Pi
        );
        assert_eq!(AgentKind::from_str("oh-my-pi").unwrap(), AgentKind::Omp);
        assert_eq!(AgentKind::from_str("devin-cli").unwrap(), AgentKind::Devin);
        assert_eq!(AgentKind::from_str("muse-code").unwrap(), AgentKind::Muse);
    }

    #[test]
    fn secret_payload_deserializes_legacy_json_without_provider_options() {
        let legacy_json = r#"{
            "apiKey": "sk-legacy-1234",
            "baseUrl": "https://api.example.com/v1",
            "model": "gpt-4o",
            "extraEnv": {"FOO": "bar"},
            "files": {"auth.json": "{}"}
        }"#;
        let payload: SecretPayload = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(payload.api_key.as_deref(), Some("sk-legacy-1234"));
        assert_eq!(
            payload.base_url.as_deref(),
            Some("https://api.example.com/v1")
        );
        assert_eq!(payload.model.as_deref(), Some("gpt-4o"));
        assert_eq!(
            payload.extra_env.get("FOO").map(String::as_str),
            Some("bar")
        );
        assert!(payload.provider_options.is_empty());

        let with_opts_json = r#"{
            "apiKey": "sk-new-1234",
            "providerOptions": {"claudeAuthMode": "auth_token", "presetId": "deepseek"}
        }"#;
        let payload2: SecretPayload = serde_json::from_str(with_opts_json).unwrap();
        assert_eq!(
            payload2
                .provider_options
                .get("claudeAuthMode")
                .map(String::as_str),
            Some("auth_token")
        );
        assert_eq!(
            payload2
                .provider_options
                .get("presetId")
                .map(String::as_str),
            Some("deepseek")
        );
    }

    #[test]
    fn profile_runtime_settings_wire_contract_is_camel_case_and_lenient() {
        assert!(ProfileRuntimeSettings::default().is_empty());
        let settings = ProfileRuntimeSettings {
            default_model: Some("gpt-5".into()),
            default_thinking_level: Some("high".into()),
            model_thinking_levels: HashMap::from([("gpt-5".to_string(), "medium".to_string())]),
            subagent_model: Some("pi/explore".into()),
            subagent_thinking_level: Some("low".into()),
            auto_compact_enabled: Some(true),
            auto_compact_trigger_tokens: Some(600_000),
            auto_compact_keep_recent_tokens: Some(20_000),
            model_compact_overrides: HashMap::from([("small-model".to_string(), 120_000)]),
            ..Default::default()
        };
        assert!(!settings.is_empty());

        let json = serde_json::to_value(&settings).unwrap();
        assert_eq!(json["defaultModel"], "gpt-5");
        assert_eq!(json["defaultThinkingLevel"], "high");
        assert_eq!(json["modelThinkingLevels"]["gpt-5"], "medium");
        assert_eq!(json["subagentModel"], "pi/explore");
        assert_eq!(json["subagentThinkingLevel"], "low");
        assert_eq!(json["autoCompactEnabled"], true);
        assert_eq!(json["autoCompactTriggerTokens"], 600_000);
        assert_eq!(json["autoCompactKeepRecentTokens"], 20_000);
        assert_eq!(json["modelCompactOverrides"]["small-model"], 120_000);

        // Empty maps are omitted from serialization and default on deserialization.
        let sparse = ProfileRuntimeSettings {
            default_model: Some("gpt-5".into()),
            ..Default::default()
        };
        let sparse_json = serde_json::to_value(&sparse).unwrap();
        assert!(sparse_json.get("modelThinkingLevels").is_none());
        assert!(sparse_json.get("modelCompactOverrides").is_none());
        let partial: ProfileRuntimeSettings =
            serde_json::from_str(r#"{"defaultModel": "gpt-5"}"#).unwrap();
        assert_eq!(partial.default_model.as_deref(), Some("gpt-5"));
        assert!(partial.model_thinking_levels.is_empty());
        assert!(partial.model_compact_overrides.is_empty());
        assert!(!partial.is_empty());

        let response = ProfileRuntimeSettingsResponse {
            runtime_settings: settings.clone(),
            available_models: vec![RuntimeModelOption {
                id: "gpt-5".into(),
                name: Some("GPT-5".into()),
                context_window: Some(400_000),
                reasoning_levels: Some(vec!["low".into(), "high".into()]),
            }],
            capabilities: AgentRuntimeCapabilities {
                supported: true,
                supports_default_model: true,
                supports_per_model_thinking: true,
                thinking_levels: vec!["low".into(), "medium".into(), "high".into()],
                ..Default::default()
            },
            is_fallback: None,
            cached_at: None,
            stale_model_warning: None,
            suggested_models: Vec::new(),
        };
        let response_json = serde_json::to_value(&response).unwrap();
        assert_eq!(response_json["availableModels"][0]["id"], "gpt-5");
        assert_eq!(response_json["availableModels"][0]["contextWindow"], 400_000);
        assert_eq!(response_json["capabilities"]["supportsPerModelThinking"], true);
        assert!(response_json["capabilities"].get("note").is_none());
        assert_eq!(response_json["runtimeSettings"], serde_json::to_value(&settings).unwrap());
    }

    #[test]
    fn profile_runtime_settings_enabled_models_serde_roundtrip() {
        // `None` is the stage-027 default: the key is omitted on the wire and
        // missing keys deserialize back to `None`.
        let none = ProfileRuntimeSettings::default();
        assert!(none.enabled_models.is_none());
        assert!(none.is_empty());
        let none_json = serde_json::to_value(&none).unwrap();
        assert!(none_json.get("enabledModels").is_none());
        let none_back: ProfileRuntimeSettings = serde_json::from_value(none_json).unwrap();
        assert!(none_back.enabled_models.is_none());

        // `Some(vec)` serializes as camelCase `enabledModels` with each
        // `RuntimeModelOption` keeping its optional metadata; the roundtrip
        // is value-identical and makes `is_empty()` false.
        let with_models = ProfileRuntimeSettings {
            enabled_models: Some(vec![
                RuntimeModelOption {
                    id: "glm-5.4".into(),
                    name: Some("GLM 5.4".into()),
                    context_window: Some(1_048_576),
                    reasoning_levels: Some(vec!["low".into(), "high".into()]),
                },
                RuntimeModelOption {
                    id: "glm-new".into(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        assert!(!with_models.is_empty());
        let json = serde_json::to_value(&with_models).unwrap();
        let enabled = json["enabledModels"].as_array().unwrap();
        assert_eq!(enabled.len(), 2);
        assert_eq!(enabled[0]["id"], "glm-5.4");
        assert_eq!(enabled[0]["name"], "GLM 5.4");
        assert_eq!(enabled[0]["contextWindow"], 1_048_576);
        assert_eq!(enabled[0]["reasoningLevels"], serde_json::json!(["low", "high"]));
        // Sparse entries omit their optional fields on the wire.
        assert_eq!(enabled[1]["id"], "glm-new");
        assert!(enabled[1].get("name").is_none());
        assert!(enabled[1].get("contextWindow").is_none());
        assert!(enabled[1].get("reasoningLevels").is_none());

        let back: ProfileRuntimeSettings = serde_json::from_value(json).unwrap();
        assert_eq!(back, with_models);
        assert_eq!(back.enabled_models, with_models.enabled_models);
    }

    // Stage-088 S2b：旧存档（stage-026 S2/S3 时代）没有任何新字段，必须照旧
    // 反序列化成功：新字段全部落到默认值，且「包括内置子代理」缺省视为开启。
    #[test]
    fn profile_runtime_settings_legacy_archive_without_stage_088_fields() {
        let legacy_json = r#"{
            "defaultModel": "gpt-5",
            "autoCompactTriggerTokens": 600000,
            "modelCompactOverrides": {"small-model": 120000}
        }"#;
        let parsed: ProfileRuntimeSettings = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.default_model.as_deref(), Some("gpt-5"));
        // Legacy integer trigger keeps deserializing into the old field.
        assert_eq!(parsed.auto_compact_trigger_tokens, Some(600_000));
        assert_eq!(
            parsed.model_compact_overrides.get("small-model"),
            Some(&120_000)
        );
        // Stage-088 fields default in.
        assert!(parsed.auto_compact_trigger_expr.is_none());
        assert!(parsed.model_keep_recent_overrides.is_empty());
        assert!(parsed.subagent_model_force.is_none());
        // Missing `subagentModelForce` = include built-in subagents.
        assert!(parsed.effective_subagent_model_force());
        assert!(!parsed.is_empty());
    }

    // Stage-088 S2b：新字段的 camelCase 序列化 / 反序列化往返，且三字段各自
    // 都能让 `is_empty()` 变为 false；default 实例的 stage-088 键全部省略。
    #[test]
    fn profile_runtime_settings_stage_088_fields_roundtrip() {
        let json = r#"{
            "autoCompactTriggerExpr": "80%",
            "modelKeepRecentOverrides": {"zai-coding-global/glm-5.4": 20000},
            "subagentModelForce": false
        }"#;
        let parsed: ProfileRuntimeSettings = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.auto_compact_trigger_expr.as_deref(), Some("80%"));
        assert_eq!(
            parsed
                .model_keep_recent_overrides
                .get("zai-coding-global/glm-5.4"),
            Some(&20_000)
        );
        assert_eq!(parsed.subagent_model_force, Some(false));
        assert!(!parsed.effective_subagent_model_force());
        assert!(!parsed.is_empty());

        let value = serde_json::to_value(&parsed).unwrap();
        assert_eq!(value["autoCompactTriggerExpr"], "80%");
        assert_eq!(
            value["modelKeepRecentOverrides"]["zai-coding-global/glm-5.4"],
            20_000
        );
        assert_eq!(value["subagentModelForce"], false);
        let back: ProfileRuntimeSettings = serde_json::from_value(value).unwrap();
        assert_eq!(back, parsed);

        let expr_only = ProfileRuntimeSettings {
            auto_compact_trigger_expr: Some("800K".into()),
            ..Default::default()
        };
        assert!(!expr_only.is_empty());
        let keep_only = ProfileRuntimeSettings {
            model_keep_recent_overrides: HashMap::from([("gpt-5".to_string(), 5_000)]),
            ..Default::default()
        };
        assert!(!keep_only.is_empty());
        let force_only = ProfileRuntimeSettings {
            subagent_model_force: Some(true),
            ..Default::default()
        };
        assert!(!force_only.is_empty());
        assert!(force_only.effective_subagent_model_force());

        // The default instance carries no stage-088 settings at all: every new
        // key is omitted from the wire, so a default archive adds nothing new.
        // (Pre-existing stage-026 `Option` fields keep their frozen `null`
        // representation, hence the object is not literally empty.)
        let default = ProfileRuntimeSettings::default();
        assert!(default.is_empty());
        let default_json = serde_json::to_value(&default).unwrap();
        let default_obj = default_json.as_object().unwrap();
        assert!(default_obj.get("autoCompactTriggerExpr").is_none());
        assert!(default_obj.get("modelKeepRecentOverrides").is_none());
        assert!(default_obj.get("subagentModelForce").is_none());
        let default_back: ProfileRuntimeSettings = serde_json::from_value(default_json).unwrap();
        assert_eq!(default_back, ProfileRuntimeSettings::default());
        assert!(default_back.is_empty());
    }

    #[test]
    fn antigravity_serde_alias_agy_deserializes() {
        let parsed: AgentKind = serde_json::from_str(r#""agy""#).unwrap();
        assert_eq!(parsed, AgentKind::Antigravity);
        let canonical: AgentKind = serde_json::from_str(r#""antigravity""#).unwrap();
        assert_eq!(canonical, AgentKind::Antigravity);
        // Serialization keeps the canonical lowercase name.
        assert_eq!(serde_json::to_string(&parsed).unwrap(), r#""antigravity""#);
    }

    #[test]
    fn update_profile_request_new_fields_are_backward_compatible() {
        // Legacy payload without the new fields still deserializes.
        let legacy: UpdateProfileRequest =
            serde_json::from_str(r#"{"name":"n","extraEnv":{"FOO":"bar"}}"#).unwrap();
        assert_eq!(
            legacy.extra_env.as_ref().unwrap().get("FOO").map(String::as_str),
            Some("bar")
        );
        assert!(legacy.extra_env_patch.is_none());
        assert!(legacy.clear_api_key.is_none());

        let patched: UpdateProfileRequest = serde_json::from_str(
            r#"{"extraEnvPatch":{"KEEP":"v","DROP":null},"clearApiKey":true}"#,
        )
        .unwrap();
        let patch = patched.extra_env_patch.expect("patch present");
        assert_eq!(patch.get("KEEP"), Some(&Some("v".to_string())));
        assert_eq!(patch.get("DROP"), Some(&None));
        assert_eq!(patched.clear_api_key, Some(true));
    }

    #[test]
    fn backup_record_restore_base_dir_legacy_and_new_json() {
        let legacy = r#"{
            "id": "b-legacy",
            "agent": "claude",
            "reason": "activate",
            "backupDir": "/data/backups/claude/ts",
            "files": ["settings.json"],
            "createdAt": "2026-01-01T00:00:00Z"
        }"#;
        let old: BackupRecord = serde_json::from_str(legacy).unwrap();
        assert!(old.restore_base_dir.is_none());
        let old_json = serde_json::to_value(&old).unwrap();
        assert!(old_json.get("restoreBaseDir").is_none());

        let mut newer = old.clone();
        newer.restore_base_dir = Some("/data/claude-accounts/account-api".to_string());
        let new_json = serde_json::to_value(&newer).unwrap();
        assert_eq!(new_json["restoreBaseDir"], "/data/claude-accounts/account-api");
        let back: BackupRecord = serde_json::from_value(new_json).unwrap();
        assert_eq!(
            back.restore_base_dir.as_deref(),
            Some("/data/claude-accounts/account-api")
        );
    }

    #[test]
    fn discovered_session_profile_id_serde_roundtrip_and_legacy_absence() {
        let legacy = r#"{
            "agent": "claude",
            "sessionId": "s-1",
            "title": "t",
            "cwd": "/tmp",
            "updatedAt": "2026-01-01T00:00:00Z",
            "projectActive": false
        }"#;
        let old: DiscoveredSession = serde_json::from_str(legacy).unwrap();
        assert!(old.profile_id.is_none());
        let old_json = serde_json::to_value(&old).unwrap();
        assert!(
            old_json.get("profileId").is_none(),
            "None profile_id must be omitted on the wire"
        );

        let mut newer = old;
        newer.profile_id = Some("profile-iso-1".to_string());
        let new_json = serde_json::to_value(&newer).unwrap();
        assert_eq!(new_json["profileId"], "profile-iso-1");
        let back: DiscoveredSession = serde_json::from_value(new_json).unwrap();
        assert_eq!(back.profile_id.as_deref(), Some("profile-iso-1"));
    }
}


/// Stage 166 (D-105 / M3-1): `env_models` SQLite 行模型（零明文密钥）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvModelRecord {
    pub agent: String,
    pub profile_id: String,
    pub env_dir: String,
    pub configured: bool,
    pub source_kind: String,
    pub models: Vec<RuntimeModelOption>,
    pub config_mtime: String,
    pub scanned_at: String,
}

/// Stage 166 (D-105 / M3-1): `env_providers` SQLite 行模型（零明文密钥，仅存 SHA-256 指纹）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvProviderRecord {
    pub agent: String,
    pub profile_id: String,
    pub provider_slot: String,
    pub kind: String,
    pub provider_label: String,
    pub endpoint_origin: String,
    pub key_fingerprint: String,
    pub matched_api_pool_id: Option<String>,
    pub updated_at: String,
}

/// Stage 166 (D-103): `GET /env-summary` & `POST /refresh-env` 统一响应中的模型项。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvSummaryModelItem {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub efforts: Vec<String>,
}

/// Stage 166 (D-103): `GET /env-summary` & `POST /refresh-env` 统一响应中的供应商项（严禁含 key/掩码/指纹）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvSummaryProviderItem {
    pub kind: String,
    pub display_label: String,
    pub raw_provider: String,
    pub matched_api_pool_id: Option<String>,
    pub matched_api_pool_name: Option<String>,
}

/// Stage 166 (D-103): 单个环境目录的汇总条目。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvSummaryEntry {
    pub profile_id: String,
    pub env_dir: String,
    pub is_native: bool,
    pub configured: bool,
    pub source_kind: String,
    pub model_count: usize,
    pub models: Vec<EnvSummaryModelItem>,
    pub providers: Vec<EnvSummaryProviderItem>,
    pub scanned_at: String,
}

/// Stage 166 (D-103): `GET /api/v1/agents/{agent}/env-summary` 与
/// `POST /api/v1/agents/{agent}/refresh-env` 的统一 camelCase 响应体。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentEnvSummaryResponse {
    pub agent: String,
    pub envs: Vec<EnvSummaryEntry>,
}
