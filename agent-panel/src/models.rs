use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Codex,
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
    pub fn supports_api_preset(&self) -> bool {
        !matches!(
            self,
            AgentKind::Zcode
                | AgentKind::Devin
                | AgentKind::Antigravity
                | AgentKind::Gemini
                | AgentKind::Opencode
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub remaining_percent: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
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

/// 阶段 035 S1：Antigravity 隐藏 tmux 额度监控会话的运行状态条目。
/// 064 S1（D-018）：`tmux_socket`/`tmux_session` 语义升级为 CodingHub 私有
/// 四级树前两级（`-L codinghub` → session `quota`），并新增第三/四级坐标
/// `tmux_window`（恒 `"agy"`）与可选 `tmux_pane`（`"%0"` 等，未建 pane 时
/// 缺省）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgyQuotaMonitorSession {
    pub profile_id: String,
    pub profile_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_email: Option<String>,
    pub account_home: String,
    pub is_host_default: bool,
    pub is_active_default: bool,
    pub tmux_socket: String,
    pub tmux_session: String,
    pub tmux_window: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_pane: Option<String>,
    pub logged_in: bool,
    pub alive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub status: String, // "running" | "stopped" | "not_logged_in" | "unavailable"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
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
            && self.enabled_models.is_none()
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

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProfileRequest {
    pub name: Option<String>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub extra_env: Option<HashMap<String, String>>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_levels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning_level: Option<String>,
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

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchInstanceRequest {
    pub agent: AgentKind,
    pub profile_id: String,
    pub name: String,
    pub cwd: String,
    pub extra_args: Option<Vec<String>>,
    pub initial_prompt: Option<String>,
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
}
