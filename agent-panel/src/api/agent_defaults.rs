//! 阶段 135 S3b（C560）：按 Agent 默认运行设置接口。
//!
//! `GET|PUT /api/v1/agents/{agent}/default-runtime-settings`
//!
//! - `pi` / `omp`：直接转调既有 `global-runtime-settings`（`pi` 正常读写、
//!   `omp` 由既有守卫透传 400——D4 omp 已退出配置体系）。转调前先做字段
//!   裁剪，但 `enabledModels` 保留原样，因为它是 pi 全局运行配置的核心键
//!   （全局 PUT 对其有上限与「缺省清空」语义，误清会破坏既有全局配置）。
//! - 其他 Agent：默认值存入 `<data_dir>/agent-default-runtime-settings.json`
//!   （key 为规范 agent 名，如 `claude` / `antigravity`），并批量下发到该
//!   Agent 的全部账户（宿主默认卡、`isolated` 副本卡、活跃 `api-shared`
//!   共享副本卡）。下发前逐账户记录 DB 快照（`runtime_settings_json` /
//!   `model`）与磁盘文件原始字节，并经 `backup::create_backup` 落盘一份
//!   正式备份；任一账户写入失败时立刻把此前所有已改账户的磁盘文件（连同
//!   宿主默认配置文件）逐字节还原、`runtime_settings_json` 与 `model` 列
//!   还原，默认值文件不落脏值，返回含失败账户清单的 500，绝不半途留痕。
//! - 之后新建的账户经播种钩子
//!   [`seed_profile_defaults_if_configured`] 自动带上该 Agent 的默认值
//!   （仅 `runtime_settings.is_none()` 时生效，已显式指定者绝不覆盖）。
//! - C569 勘误：单一 API 接入的 Agent（`pi` / `omp` / `opencode` 之外）
//!   的「设置 → 模型」默认值只下发到原生 / 副本鉴权账户，批量下发、
//!   `accountCount` / `availableModels` 汇总与播种钩子一律跳过一切
//!   `AuthKind::ApiKey` 卡（受管卡与旧卡），绝不写其 DB 与 `api-shared`
//!   磁盘文件。`pi` 则在 GET / PUT 响应追加只读派生字段 `piEffective`
//!   （首选 + 实际生效 + 思考等级降档提示，首选值永不改写）。
//!
//! 字段只留（与 `models.rs::ProfileRuntimeSettings` 真实字段名一一对应）：
//! 默认模型 `defaultModel`、默认思考强度 `defaultThinkingLevel`、subagent
//! 模型与思考强度 `subagentModel` / `subagentThinkingLevel`、compact 开关
//! `autoCompactEnabled` 与触发 token 数 `autoCompactTriggerTokens`。
//! 逐模型思考等级、逐模型 compact 覆盖、保留近期 token、触发表达式、
//! 启用模型上限等精简字段在写入前一律裁剪清零（结构体字段本身保留不删）。

use super::profiles;
use super::{ApiError, AppState};
use crate::account_dirs::{resolve_account_dir, uses_shared_api_replica};
use crate::backup;
use crate::db::ProfileRow;
use crate::models::{
    AgentKind, AgentRuntimeCapabilities, AuthKind, ProfileRuntimeSettings, ProfileSummary,
    RuntimeModelOption,
};
use crate::providers::{provider_for, RuntimeFieldMask};
use axum::{
    extract::{Path, State},
    Json,
};
use chrono::Utc;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path as FsPath, PathBuf};
use std::str::FromStr;

const AGENT_DEFAULTS_FILENAME: &str = "agent-default-runtime-settings.json";
const AGENT_DEFAULTS_BACKUP_REASON: &str = "agent-default-runtime-settings";

/// T582/I-305：每账户面板库 / 磁盘六字段只读视图（GET `accounts[].panel|disk`）。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SixFieldSettingsView {
    pub default_model: Option<String>,
    pub default_thinking_level: Option<String>,
    pub subagent_model: Option<String>,
    pub subagent_thinking_level: Option<String>,
    pub auto_compact_enabled: Option<bool>,
    pub auto_compact_trigger_tokens: Option<u64>,
}

/// T582/I-305：GET `accounts[]` 条目。`disk` 为 `null` 表示该 agent 无磁盘
/// 读取通道（grok / opencode）或该账户读不出磁盘文件。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRuntimeSettingsView {
    pub profile_id: String,
    pub name: String,
    pub is_native: bool,
    pub panel: SixFieldSettingsView,
    pub disk: Option<SixFieldSettingsView>,
}

/// `GET /agents/{agent}/default-runtime-settings`（其他 Agent）响应，
/// 以及 PUT 成功后在同形态上追加 `appliedCount` / `backupId` 的响应。
/// T582/I-305：`runtimeSettings`（与既有 `settings` 同值双写）为原生账户
/// 实际生效值（库值优先、空字段取磁盘现值），并附 `accounts` 每账户视图；
/// `pi` 不返回 `accounts`（走全局通道原样）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDefaultRuntimeSettingsResponse {
    pub agent: AgentKind,
    #[serde(rename = "settings")]
    pub runtime_settings: ProfileRuntimeSettings,
    #[serde(rename = "runtimeSettings")]
    pub runtime_settings_alias: Option<ProfileRuntimeSettings>,
    pub capabilities: AgentRuntimeCapabilities,
    pub available_models: Vec<RuntimeModelOption>,
    /// Stage 166 (M4-1 / D-103): 宿主原生环境是否已配置（来自 `env_models` 原生行）。
    pub native_configured: bool,
    pub account_count: usize,
    pub accounts: Vec<AccountRuntimeSettingsView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_id: Option<String>,
}

/// C569：`pi`「首选 + 实际生效」只读派生视图（GET / PUT 响应顶层
/// `piEffective`，仅 `pi` 出现）。首选值取自 pi 全局运行设置、永不改写；
/// 首选模型被卸下导致不可用时，实际生效自动回落到 `availableModels`
/// 第一个模型并给出提示，接回后自动恢复；思考等级在实际生效模型不
/// 支持首选档位时降到最近支持档（同距离取较低档）并提示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PiEffectiveRuntime {
    pub preferred_default_model: Option<String>,
    pub effective_default_model: Option<String>,
    pub default_model_fallback: bool,
    pub default_model_notice: Option<String>,
    pub preferred_thinking_level: Option<String>,
    pub effective_thinking_level: Option<String>,
    pub thinking_level_downgraded: bool,
    pub thinking_level_notice: Option<String>,
    pub preferred_subagent_model: Option<String>,
    pub effective_subagent_model: Option<String>,
    pub subagent_model_fallback: bool,
    pub subagent_model_notice: Option<String>,
    pub preferred_subagent_thinking_level: Option<String>,
    pub effective_subagent_thinking_level: Option<String>,
    pub subagent_thinking_level_downgraded: bool,
    pub subagent_thinking_level_notice: Option<String>,
}

/// C569 单一 API agent 跳过规则：`pi` / `omp` / `opencode` 之外的 Agent，
/// 模型页默认值只下发到官方鉴权账户，一切 `AuthKind::ApiKey` 卡
/// （受管卡与旧卡）直接跳过（批量下发 / `accountCount` / 播种钩子共用）。
fn should_skip_api_key_card(agent: AgentKind, auth_kind: AuthKind) -> bool {
    !matches!(
        agent,
        AgentKind::Pi | AgentKind::Omp | AgentKind::Opencode
    ) && auth_kind == AuthKind::ApiKey
}

const PI_THINKING_LEVEL_ORDER: [&str; 7] = [
    "off", "minimal", "low", "medium", "high", "xhigh", "max",
];

fn normalized_setting(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let t = s.trim().to_string();
        (!t.is_empty()).then_some(t)
    })
}

fn thinking_level_index(level: &str) -> Option<usize> {
    PI_THINKING_LEVEL_ORDER
        .iter()
        .position(|known| known.eq_ignore_ascii_case(level.trim()))
}

/// pi 首选模型 → 实际生效模型解析（C569）：首选在 `available_models`
/// 中（不区分大小写；裸 id 按裸名匹配）→ 生效 = 首选、无回落；首选
/// 非空但不在候选且候选非空 → 生效 = 候选第一个模型并提示；候选也
/// 为空 → 生效 `None`、仍标记回落并提示。首选未设置 → 无回落。
fn resolve_pi_effective_model(
    preferred: Option<String>,
    available_models: &[RuntimeModelOption],
) -> (Option<String>, bool, Option<String>) {
    let Some(preferred) = preferred else {
        return (None, false, None);
    };
    let present = available_models.iter().any(|option| {
        option.id.eq_ignore_ascii_case(&preferred)
            || (!preferred.contains('/')
                && option
                    .id
                    .rsplit_once('/')
                    .map_or(option.id.as_str(), |(_, bare)| bare)
                    .eq_ignore_ascii_case(&preferred))
    });
    if present {
        return (Some(preferred), false, None);
    }
    match available_models.first() {
        Some(first) => (
            Some(first.id.clone()),
            true,
            Some(format!(
                "首选模型 {preferred} 当前不可用，已自动改用 {}；接回对应 API 后将自动恢复。",
                first.id
            )),
        ),
        None => (
            None,
            true,
            Some(format!(
                "首选模型 {preferred} 当前不可用，暂无可用模型；接回对应 API 后将自动恢复。"
            )),
        ),
    }
}

/// pi 思考等级降档解析（C569）：支持列表优先取实际生效模型的
/// `reasoning_levels`，无则回落能力矩阵对应档位列表；首选档不在
/// 支持列表时按强度阶梯选最近档（同距离取较低档）并提示，首选值
/// 保持不变。无生效模型 / 无支持列表 / 首选不在阶梯内时不降档。
fn resolve_pi_effective_thinking_level(
    preferred: Option<String>,
    effective_model: Option<&str>,
    available_models: &[RuntimeModelOption],
    fallback_levels: &[String],
    subagent: bool,
) -> (Option<String>, bool, Option<String>) {
    let Some(preferred) = preferred else {
        return (None, false, None);
    };
    let Some(effective_model) = effective_model else {
        return (Some(preferred), false, None);
    };
    let supported: Vec<String> = available_models
        .iter()
        .find(|option| option.id.eq_ignore_ascii_case(effective_model))
        .and_then(|option| option.reasoning_levels.clone())
        .filter(|levels| !levels.is_empty())
        .unwrap_or_else(|| fallback_levels.to_vec());
    if supported.is_empty()
        || supported
            .iter()
            .any(|level| level.trim().eq_ignore_ascii_case(&preferred))
    {
        return (Some(preferred), false, None);
    }
    let Some(preferred_idx) = thinking_level_index(&preferred) else {
        return (Some(preferred), false, None);
    };
    let best = supported
        .iter()
        .filter_map(|level| {
            thinking_level_index(level).map(|idx| (idx.abs_diff(preferred_idx), idx, level.clone()))
        })
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    match best {
        Some((_, _, effective)) => {
            let label = if subagent { "subagent 模型" } else { "模型" };
            (
                Some(effective.clone()),
                true,
                Some(format!(
                    "当前{label}不支持 {preferred} 思考等级，已自动降档为 {effective}（首选值已保留）。"
                )),
            )
        }
        None => (Some(preferred), false, None),
    }
}

/// 组装 `piEffective` 派生视图：首选取自 pi 全局运行设置，候选与
/// 思考支持列表取自当前响应（`availableModels` / `capabilities`）。
pub(crate) fn compute_pi_effective(
    settings: &ProfileRuntimeSettings,
    available_models: &[RuntimeModelOption],
    capabilities: &AgentRuntimeCapabilities,
) -> PiEffectiveRuntime {
    let preferred_default_model = normalized_setting(settings.default_model.clone());
    let (effective_default_model, default_model_fallback, default_model_notice) =
        resolve_pi_effective_model(preferred_default_model.clone(), available_models);
    let preferred_thinking_level =
        normalized_setting(settings.default_thinking_level.clone());
    let (effective_thinking_level, thinking_level_downgraded, thinking_level_notice) =
        resolve_pi_effective_thinking_level(
            preferred_thinking_level.clone(),
            effective_default_model.as_deref(),
            available_models,
            &capabilities.thinking_levels,
            false,
        );
    let preferred_subagent_model = normalized_setting(settings.subagent_model.clone());
    let (effective_subagent_model, subagent_model_fallback, subagent_model_notice) =
        resolve_pi_effective_model(preferred_subagent_model.clone(), available_models);
    let preferred_subagent_thinking_level =
        normalized_setting(settings.subagent_thinking_level.clone());
    let subagent_fallback_levels: &[String] =
        if !capabilities.subagent_thinking_levels.is_empty() {
            &capabilities.subagent_thinking_levels
        } else {
            &capabilities.thinking_levels
        };
    let (
        effective_subagent_thinking_level,
        subagent_thinking_level_downgraded,
        subagent_thinking_level_notice,
    ) = resolve_pi_effective_thinking_level(
        preferred_subagent_thinking_level.clone(),
        effective_subagent_model.as_deref(),
        available_models,
        subagent_fallback_levels,
        true,
    );
    PiEffectiveRuntime {
        preferred_default_model,
        effective_default_model,
        default_model_fallback,
        default_model_notice,
        preferred_thinking_level,
        effective_thinking_level,
        thinking_level_downgraded,
        thinking_level_notice,
        preferred_subagent_model,
        effective_subagent_model,
        subagent_model_fallback,
        subagent_model_notice,
        preferred_subagent_thinking_level,
        effective_subagent_thinking_level,
        subagent_thinking_level_downgraded,
        subagent_thinking_level_notice,
    }
}

/// 给 pi 的全局运行设置响应 JSON 追加顶层 `piEffective`（非 pi 原样返回）。
fn attach_pi_effective(
    agent: AgentKind,
    mut value: serde_json::Value,
    settings: &ProfileRuntimeSettings,
    available_models: &[RuntimeModelOption],
    capabilities: &AgentRuntimeCapabilities,
) -> serde_json::Value {
    if agent != AgentKind::Pi {
        return value;
    }
    let effective = compute_pi_effective(settings, available_models, capabilities);
    if let Ok(effective_json) = serde_json::to_value(&effective) {
        if let Some(object) = value.as_object_mut() {
            object.insert("piEffective".to_string(), effective_json);
        }
    }
    value
}

/// 批量下发的内部结局（成功路径），供 handler 组装响应、单测断言使用。
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct AgentDefaultsApplyOutcome {
    pub settings: ProfileRuntimeSettings,
    pub capabilities: AgentRuntimeCapabilities,
    pub available_models: Vec<RuntimeModelOption>,
    pub account_count: usize,
    pub applied_count: usize,
    pub backup_id: String,
}

fn parse_agent(raw: &str) -> Result<AgentKind, ApiError> {
    AgentKind::from_str(raw.trim())
        .map_err(|e| ApiError::bad_request(format!("未知 agent '{raw}': {e}")))
}

fn defaults_file_path(data_dir: &FsPath) -> PathBuf {
    data_dir.join(AGENT_DEFAULTS_FILENAME)
}

/// 读取某 Agent 的已存默认运行设置；文件不存在 / 损坏 / 无该 key 时为 `None`
/// （视作「从未保存」）。纯只读，零写入。
pub(crate) fn load_agent_default_settings(
    data_dir: &FsPath,
    agent: AgentKind,
) -> Option<ProfileRuntimeSettings> {
    let bytes = std::fs::read(defaults_file_path(data_dir)).ok()?;
    let map: HashMap<String, ProfileRuntimeSettings> = serde_json::from_slice(&bytes).ok()?;
    map.get(agent.as_str()).cloned()
}

/// 原子落盘某 Agent 的默认运行设置（0600，同全局配置既有通道）；同文件其他
/// Agent 的条目原样保留，存量损坏文件视作空表重写。
pub(crate) fn save_agent_default_settings(
    data_dir: &FsPath,
    agent: AgentKind,
    settings: &ProfileRuntimeSettings,
) -> anyhow::Result<()> {
    let path = defaults_file_path(data_dir);
    let mut map: HashMap<String, ProfileRuntimeSettings> = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    map.insert(agent.as_str().to_string(), settings.clone());
    let bytes = serde_json::to_vec_pretty(&map)?;
    backup::atomic_write_file(&path, &bytes, true)
}

/// 字段裁剪：清零精简清单之外的逐模型 / 覆盖 / 表达式 / 启用列表类字段，
/// 只保留合同允许的六个键；字符串键顺手规范 trim（空白视作未设置），与既有
/// 写入通道「trim 后判空」的口径一致。
pub fn sanitize_agent_default_settings(settings: &mut ProfileRuntimeSettings) {
    fn norm(value: &mut Option<String>) {
        *value = value
            .take()
            .and_then(|s| {
                let t = s.trim().to_string();
                (!t.is_empty()).then_some(t)
            });
    }
    norm(&mut settings.default_model);
    norm(&mut settings.default_thinking_level);
    norm(&mut settings.subagent_model);
    norm(&mut settings.subagent_thinking_level);

    settings.model_thinking_levels.clear();
    settings.auto_compact_keep_recent_tokens = None;
    settings.model_compact_overrides.clear();
    settings.auto_compact_trigger_expr = None;
    settings.model_keep_recent_overrides.clear();
    settings.enabled_models = None;
    // `subagentModelForce` 不在合同保留字段内：清零后 Claude 按既有语义
    // 回落「包含内置 subagent」（`effective_subagent_model_force`）。
    settings.subagent_model_force = None;
}

/// pi 转调前的裁剪：合同字段之外一律裁剪，但 `enabledModels` 保留原样
/// （pi 全局配置的核心键，误清会触发全局通道「缺省清空」语义）。
/// T582 后 PUT 主路径走补丁合并，本函数仅保留作历史口径参照。
#[allow(dead_code)]
fn sanitize_for_pi_global(original: &ProfileRuntimeSettings) -> ProfileRuntimeSettings {
    let enabled_models = original.enabled_models.clone();
    let mut sanitized = original.clone();
    sanitize_agent_default_settings(&mut sanitized);
    sanitized.enabled_models = enabled_models;
    sanitized
}

/// T582/I-305：六字段视图（空白字符串归一为 `null`）。
fn six_view_from_settings(settings: &ProfileRuntimeSettings) -> SixFieldSettingsView {
    fn norm(value: &Option<String>) -> Option<String> {
        value
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
    SixFieldSettingsView {
        default_model: norm(&settings.default_model),
        default_thinking_level: norm(&settings.default_thinking_level),
        subagent_model: norm(&settings.subagent_model),
        subagent_thinking_level: norm(&settings.subagent_thinking_level),
        auto_compact_enabled: settings.auto_compact_enabled,
        auto_compact_trigger_tokens: settings.auto_compact_trigger_tokens,
    }
}

impl SixFieldSettingsView {
    fn is_all_none(&self) -> bool {
        self.default_model.is_none()
            && self.default_thinking_level.is_none()
            && self.subagent_model.is_none()
            && self.subagent_thinking_level.is_none()
            && self.auto_compact_enabled.is_none()
            && self.auto_compact_trigger_tokens.is_none()
    }

    fn to_settings(&self) -> ProfileRuntimeSettings {
        ProfileRuntimeSettings {
            default_model: self.default_model.clone(),
            default_thinking_level: self.default_thinking_level.clone(),
            subagent_model: self.subagent_model.clone(),
            subagent_thinking_level: self.subagent_thinking_level.clone(),
            auto_compact_enabled: self.auto_compact_enabled,
            auto_compact_trigger_tokens: self.auto_compact_trigger_tokens,
            ..Default::default()
        }
    }
}

/// T582/I-305 补丁解析产物：已提交字段的设置值 + 字段掩码。
/// 出现的键才进掩码（值为 `null` 表示清除），未出现的键不进掩码。
#[derive(Debug, Clone)]
pub(crate) struct ParsedRuntimePatch {
    pub settings: ProfileRuntimeSettings,
    pub mask: RuntimeFieldMask,
}

const PATCH_BASE_KEYS: [&str; 6] = [
    "defaultModel",
    "defaultThinkingLevel",
    "subagentModel",
    "subagentThinkingLevel",
    "autoCompactEnabled",
    "autoCompactTriggerTokens",
];
const PATCH_PI_EXTRA_KEYS: [&str; 2] = ["enabledModels", "modelThinkingLevels"];

/// 解析 PUT 补丁请求体：未知键 → 400 并写明键名；类型错误 → 400。
/// `pi`/`omp` 额外允许 `enabledModels`、`modelThinkingLevels`。
fn parse_runtime_patch(agent: AgentKind, body: &serde_json::Value) -> Result<ParsedRuntimePatch, ApiError> {
    let Some(obj) = body.as_object() else {
        return Err(ApiError::bad_request(
            "请求体必须是 JSON 对象（补丁字段集合）",
        ));
    };
    let is_pi_family = matches!(agent, AgentKind::Pi | AgentKind::Omp);
    let mut allowed: Vec<&str> = PATCH_BASE_KEYS.to_vec();
    if is_pi_family {
        allowed.extend(PATCH_PI_EXTRA_KEYS.iter().copied());
    }
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::bad_request(format!(
                "未知键 '{key}' 不支持：{agent} 默认运行设置仅允许 {}",
                allowed.join("、")
            )));
        }
    }
    // enabledModels 元素至少含非空 id。
    if let Some(enabled_val) = obj.get("enabledModels") {
        if !enabled_val.is_null() {
            let Some(arr) = enabled_val.as_array() else {
                return Err(ApiError::bad_request(
                    "enabledModels 必须是数组（元素至少包含 id）",
                ));
            };
            for (idx, item) in arr.iter().enumerate() {
                let valid = item
                    .as_object()
                    .and_then(|o| o.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty());
                if !valid {
                    return Err(ApiError::bad_request(format!(
                        "enabledModels[{idx}] 必须包含非空 id"
                    )));
                }
            }
        }
    }
    let mut mask = RuntimeFieldMask::none();
    let mut filtered = serde_json::Map::new();
    for (key, value) in obj {
        // C626 #4（pi 矩阵 null 格）：`modelThinkingLevels` 为 HashMap，
        // JSON `null` 直接反序列化会 400，归一为空映射走「null = 清除」语义。
        let value = if key == "modelThinkingLevels" && value.is_null() {
            serde_json::json!({})
        } else {
            value.clone()
        };
        filtered.insert(key.clone(), value);
        match key.as_str() {
            "defaultModel" => mask.default_model = true,
            "defaultThinkingLevel" => mask.default_thinking_level = true,
            "subagentModel" => mask.subagent_model = true,
            "subagentThinkingLevel" => mask.subagent_thinking_level = true,
            "autoCompactEnabled" => mask.auto_compact_enabled = true,
            "autoCompactTriggerTokens" => mask.auto_compact_trigger_tokens = true,
            "modelThinkingLevels" => mask.model_thinking_levels = true,
            "enabledModels" => mask.enabled_models = true,
            _ => {}
        }
    }
    let settings: ProfileRuntimeSettings =
        serde_json::from_value(serde_json::Value::Object(filtered)).map_err(|e| {
            ApiError::bad_request(format!("运行设置请求体字段类型错误: {e}"))
        })?;
    Ok(ParsedRuntimePatch { settings, mask })
}

/// 把补丁（掩码命中字段）合并进基底设置；返回合并结果。仅用于六字段 +
/// pi 两键的纯值合并（能力裁剪由调用方按各自口径另行处理）。
fn apply_patch_onto(
    base: &ProfileRuntimeSettings,
    patch: &ProfileRuntimeSettings,
    mask: &RuntimeFieldMask,
) -> ProfileRuntimeSettings {
    let mut out = base.clone();
    if mask.default_model {
        out.default_model = patch.default_model.clone();
    }
    if mask.default_thinking_level {
        out.default_thinking_level = patch.default_thinking_level.clone();
    }
    if mask.subagent_model {
        out.subagent_model = patch.subagent_model.clone();
    }
    if mask.subagent_thinking_level {
        out.subagent_thinking_level = patch.subagent_thinking_level.clone();
    }
    if mask.auto_compact_enabled {
        out.auto_compact_enabled = patch.auto_compact_enabled;
    }
    if mask.auto_compact_trigger_tokens {
        out.auto_compact_trigger_tokens = patch.auto_compact_trigger_tokens;
    }
    if mask.model_thinking_levels {
        out.model_thinking_levels = patch.model_thinking_levels.clone();
    }
    if mask.enabled_models {
        out.enabled_models = patch.enabled_models.clone();
    }
    out
}

fn load_agent_rows(state: &AppState, agent: AgentKind) -> Result<Vec<ProfileRow>, ApiError> {
    let summaries = state.db.list_profiles(Some(agent))?;
    let mut rows = Vec::with_capacity(summaries.len());
    for summary in &summaries {
        if let Some(row) = state.db.get_profile(&summary.id)? {
            rows.push(row);
        }
    }
    Ok(rows)
}

fn merge_model_options(out: &mut Vec<RuntimeModelOption>, incoming: Vec<RuntimeModelOption>) {
    for option in incoming {
        if !out
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
        {
            out.push(option);
        }
    }
}

/// 汇总某 Agent 的可选模型列表：官方精选目录打底，再逐卡并入既有只读解析链
/// （官方模型缓存 / 卡片缓存模型 / payload 目录）的结果，按 id 去重。逐卡解析
/// 失败只跳过该卡，绝不让 GET 因单卡脏数据整体 500。
#[allow(dead_code)]
fn aggregate_available_models(
    state: &AppState,
    agent: AgentKind,
    rows: &[ProfileRow],
) -> Vec<RuntimeModelOption> {
    let mut out = profiles::official_runtime_model_options_for_paths(
        agent,
        &state.config.data_dir,
        &state.config.user_home,
    );
    for row in rows {
        // C569：单一 API agent 的 availableModels 只汇总官方鉴权目录 /
        // 官方卡，不混入 ApiKey 卡模型。
        if should_skip_api_key_card(agent, row.summary.auth_kind) {
            continue;
        }
        if let Ok(models) = profiles::resolve_profile_available_models(state, row) {
            merge_model_options(&mut out, models);
        }
    }
    out
}

/// T582/I-305：账户是否原生（宿主默认）账户。内置宿主坑位恒原生；其余按
/// 绑定目录解析（宿主默认哨兵/主号目录）判定；无绑定目录的旧卡以活跃默认
/// 卡为准；opencode 等无绑定形态同样以活跃默认卡为准。
fn account_is_native(state: &AppState, row: &ProfileRow) -> bool {
    let summary = &row.summary;
    if crate::api::system::is_builtin_host_profile_id(&summary.id) {
        return true;
    }
    let Ok(payload) = profiles::decrypt_row_payload(state, row) else {
        return false;
    };
    match summary.agent {
        AgentKind::Antigravity => crate::providers::antigravity::resolve_account_home(
            &payload,
            &state.config.user_home,
        )
        .map(|(_, is_host)| is_host)
        .unwrap_or(false),
        AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok => {
            match resolve_account_dir(summary.agent, &payload, &state.config.user_home) {
                Some(Ok((_, is_host))) => is_host,
                Some(Err(_)) => false,
                None => summary.is_active_default,
            }
        }
        _ => summary.is_active_default,
    }
}

/// T582/I-305：只读解析某账户磁盘六字段。grok / opencode 无读取通道返回
/// `None`；其余各家按计划同口径定位该卡实际配置文件后读取，文件不存在 /
/// 定位失败返回 `None`。
fn resolve_account_disk_settings(state: &AppState, row: &ProfileRow) -> Option<ProfileRuntimeSettings> {
    let summary = &row.summary;
    let agent = summary.agent;
    if matches!(agent, AgentKind::Grok | AgentKind::Opencode | AgentKind::Pi | AgentKind::Omp) {
        return None;
    }
    let user_home = &state.config.user_home;
    let read_claude = |dir: &FsPath| -> Option<ProfileRuntimeSettings> {
        let path = dir.join("settings.json");
        path.is_file()
            .then(|| crate::providers::claude::ClaudeProvider::read_runtime_settings_from_file(&path))
    };
    let read_codex = |dir: &FsPath| -> Option<ProfileRuntimeSettings> {
        let path = dir.join("config.toml");
        path.is_file().then(|| {
            crate::providers::codex::CodexProvider::read_runtime_settings_from_config_path(&path)
        })
    };
    let read_kimi = |dir: &FsPath| -> Option<ProfileRuntimeSettings> {
        dir.join("config.toml").is_file()
            .then(|| crate::providers::kimi::read_runtime_settings_from_kimi_dir(dir))
    };
    if agent == AgentKind::Antigravity {
        let payload = profiles::decrypt_row_payload(state, row).ok()?;
        let (home, _) =
            crate::providers::antigravity::resolve_account_home(&payload, user_home).ok()?;
        let app = home.join(".gemini").join("antigravity-cli");
        if app.join("settings.json").is_file() || app.join(".codinghub-env").is_file() {
            return Some(crate::providers::antigravity::read_runtime_settings_from_account_home(&home));
        }
        return None;
    }
    if uses_shared_api_replica(agent, summary.auth_kind) {
        let dir = state.config.agent_api_shared_dir(agent);
        return match agent {
            AgentKind::Claude => read_claude(&dir),
            AgentKind::Codex => read_codex(&dir),
            AgentKind::Kimi => read_kimi(&dir),
            _ => None,
        };
    }
    let payload = profiles::decrypt_row_payload(state, row).ok()?;
    match resolve_account_dir(agent, &payload, user_home) {
        Some(Ok((dir, _))) => match agent {
            AgentKind::Claude => read_claude(&dir),
            AgentKind::Codex => read_codex(&dir),
            AgentKind::Kimi => read_kimi(&dir),
            _ => None,
        },
        Some(Err(_)) => None,
        None => {
            if !summary.is_active_default {
                return None;
            }
            match agent {
                AgentKind::Claude => {
                    let primary = user_home.join(".claude");
                    let secondary = user_home.join(".config").join("claude");
                    read_claude(&primary).or_else(|| read_claude(&secondary))
                }
                AgentKind::Codex => read_codex(&user_home.join(".codex")),
                AgentKind::Kimi => {
                    read_kimi(&crate::providers::kimi::KimiProvider::resolve_live_dir(user_home))
                }
                _ => None,
            }
        }
    }
}

fn build_account_views(state: &AppState, rows: &[ProfileRow]) -> Vec<AccountRuntimeSettingsView> {
    rows.iter()
        .map(|row| {
            let panel = six_view_from_settings(
                &row.summary.runtime_settings.clone().unwrap_or_default(),
            );
            let disk = resolve_account_disk_settings(state, row).map(|s| six_view_from_settings(&s));
            AccountRuntimeSettingsView {
                profile_id: row.summary.id.clone(),
                name: row.summary.name.clone(),
                is_native: account_is_native(state, row),
                panel,
                disk,
            }
        })
        .collect()
}

/// T582/I-305：`runtimeSettings`/`settings` 生效值 = 原生账户面板库值，
/// 某字段为空时取该账户磁盘现值。无原生账户时回落默认值文件（历史口径），
/// 再无则取第一账户的库→磁盘合并。
fn effective_runtime_settings(
    state: &AppState,
    agent: AgentKind,
    accounts: &[AccountRuntimeSettingsView],
) -> ProfileRuntimeSettings {
    let merge_panel_disk = |panel: &SixFieldSettingsView, disk: &Option<SixFieldSettingsView>| {
        let d = disk.as_ref();
        let pick = |panel_v: &Option<String>, disk_v: Option<&String>| -> Option<String> {
            panel_v.clone().or_else(|| disk_v.cloned())
        };
        ProfileRuntimeSettings {
            default_model: pick(&panel.default_model, d.and_then(|x| x.default_model.as_ref())),
            default_thinking_level: pick(
                &panel.default_thinking_level,
                d.and_then(|x| x.default_thinking_level.as_ref()),
            ),
            subagent_model: pick(&panel.subagent_model, d.and_then(|x| x.subagent_model.as_ref())),
            subagent_thinking_level: pick(
                &panel.subagent_thinking_level,
                d.and_then(|x| x.subagent_thinking_level.as_ref()),
            ),
            auto_compact_enabled: panel
                .auto_compact_enabled
                .or_else(|| d.and_then(|x| x.auto_compact_enabled)),
            auto_compact_trigger_tokens: panel
                .auto_compact_trigger_tokens
                .or_else(|| d.and_then(|x| x.auto_compact_trigger_tokens)),
            ..Default::default()
        }
    };
    let native_idx = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| a.is_native)
        .min_by_key(|(idx, a)| {
            (
                !crate::api::system::is_builtin_host_profile_id(&a.profile_id),
                *idx,
            )
        })
        .map(|(idx, _)| idx);
    if let Some(idx) = native_idx {
        let a = &accounts[idx];
        return merge_panel_disk(&a.panel, &a.disk);
    }
    if let Some(defaults) = load_agent_default_settings(&state.config.data_dir, agent) {
        let view = six_view_from_settings(&defaults);
        if !view.is_all_none() {
            return view.to_settings();
        }
    }
    if let Some(first) = accounts.first() {
        return merge_panel_disk(&first.panel, &first.disk);
    }
    ProfileRuntimeSettings::default()
}

fn build_get_response(
    state: &AppState,
    agent: AgentKind,
) -> Result<AgentDefaultRuntimeSettingsResponse, ApiError> {
    let rows = load_agent_rows(state, agent)?;
    // C569：单一 API agent 的 accountCount 只计官方鉴权卡目标，
    // ApiKey 卡（受管卡与旧卡）不计入下发目标数。
    let filtered: Vec<ProfileRow> = rows
        .iter()
        .filter(|row| !should_skip_api_key_card(agent, row.summary.auth_kind))
        .cloned()
        .collect();
    let account_count = filtered.len();
    // Stage 166 (M4-1 / D-103): 仅读取原生 env_models 行（缺行时惰性只读扫描原生目录），
    // 绝不跨隔离副本或 account-api/ 聚合模型。
    let native_env = crate::api::system::ensure_native_env_model_scanned_sync(
        &state.db,
        &state.crypto,
        agent,
        &state.config.user_home,
        Some(&state.config.data_dir),
    );
    let available_models = if agent == AgentKind::Antigravity {
        aggregate_available_models(state, agent, &rows)
    } else {
        native_env.models
    };
    let native_configured = native_env.configured;
    let accounts = build_account_views(state, &filtered);
    let runtime_settings = effective_runtime_settings(state, agent, &accounts);
    Ok(AgentDefaultRuntimeSettingsResponse {
        agent,
        runtime_settings: runtime_settings.clone(),
        runtime_settings_alias: Some(runtime_settings),
        capabilities: profiles::runtime_capabilities_for_paths(
            agent,
            None,
            None,
            &state.config.data_dir,
            &state.config.user_home,
        ),
        available_models,
        native_configured,
        account_count,
        accounts,
        applied_count: None,
        backup_id: None,
    })
}

/// `GET /api/v1/agents/{agent}/default-runtime-settings`。
/// `pi` / `omp` 直接转调既有全局运行配置 GET（`omp` 透传 400）；其他
/// Agent 返回默认值存储 + 能力矩阵 + 汇总可用模型 + 当前账户数。
/// OpenCode 例外（I-291）：只返回已有缓存模型并附
/// `modelsUpdatedAt` / `modelsFromCache: true`，绝不触发
/// `opencode models` 命令等待（实时拉取走 `POST .../refresh-models`）。
pub async fn get_agent_default_runtime_settings(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let agent = parse_agent(&agent_raw)?;
    if matches!(agent, AgentKind::Pi | AgentKind::Omp) {
        let native_env = crate::api::system::ensure_native_env_model_scanned_sync(
            &state.db,
            &state.crypto,
            agent,
            &state.config.user_home,
            Some(&state.config.data_dir),
        );
        let Json(resp) =
            profiles::get_global_runtime_settings(State(state), Path(agent_raw.clone())).await?;
        let mut value =
            serde_json::to_value(&resp).map_err(|e| ApiError::internal(e.to_string()))?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "nativeConfigured".to_string(),
                serde_json::Value::Bool(native_env.configured),
            );
        }
        return Ok(Json(attach_pi_effective(
            agent,
            value,
            &resp.runtime_settings,
            &resp.available_models,
            &resp.capabilities,
        )));
    }
    let mut resp = build_get_response(&state, agent)?;
    if agent == AgentKind::Opencode {
        let cache = profiles::load_opencode_models_cache(&state.config.data_dir);
        let mut models_updated_at: Option<String> = None;
        if let Some(cache) = cache {
            if !cache.models.is_empty() {
                resp.available_models = cache.models;
            }
            models_updated_at = Some(cache.updated_at);
        }
        let mut value = serde_json::to_value(&resp)
            .map_err(|e| ApiError::internal(e.to_string()))?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "modelsUpdatedAt".to_string(),
                match models_updated_at {
                    Some(ts) => serde_json::Value::String(ts),
                    None => serde_json::Value::Null,
                },
            );
            object.insert(
                "modelsFromCache".to_string(),
                serde_json::Value::Bool(true),
            );
        }
        return Ok(Json(value));
    }
    Ok(Json(serde_json::to_value(resp).map_err(|e| {
        ApiError::internal(e.to_string())
    })?))
}

/// `PUT /api/v1/agents/{agent}/default-runtime-settings`（T582/I-305 补丁语义）。
/// 请求体里出现的键才生效（`null` = 清除），未出现的键保留原值；空对象 `{}`
/// 直接返回当前 GET 形态（200、零写盘、零备份）。未知键 → 400 并写明键名。
/// `pi` 转调全局补丁写（`enabledModels` / `modelThinkingLevels` 整键语义），
/// `omp` 透传既有 400；其他 Agent 在 Agent 切换锁下批量下发（见
/// [`apply_agent_defaults_patch_with_hook`]），成功后返回 GET 形态并附
/// `appliedCount` / `backupId`，失败返回含失败账户清单的 500 且全量回滚。
pub async fn put_agent_default_runtime_settings(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let agent = parse_agent(&agent_raw)?;
    let parsed = parse_runtime_patch(agent, &body)?;
    if matches!(agent, AgentKind::Pi | AgentKind::Omp) {
        if agent == AgentKind::Omp {
            // omp 已退出配置体系：透传既有全局入口的 400。
            let Json(resp) = profiles::update_global_runtime_settings(
                State(state),
                Path(agent_raw.clone()),
                Json(parsed.settings),
            )
            .await?;
            let value =
                serde_json::to_value(&resp).map_err(|e| ApiError::internal(e.to_string()))?;
            return Ok(Json(attach_pi_effective(
                agent,
                value,
                &resp.runtime_settings,
                &resp.available_models,
                &resp.capabilities,
            )));
        }
        if !parsed.mask.any() {
            // 空补丁：零写盘零备份，直接回当前全局配置形态。
            let Json(resp) = profiles::get_global_runtime_settings(
                State(state.clone()),
                Path(agent_raw.clone()),
            )
            .await?;
            let value =
                serde_json::to_value(&resp).map_err(|e| ApiError::internal(e.to_string()))?;
            return Ok(Json(attach_pi_effective(
                agent,
                value,
                &resp.runtime_settings,
                &resp.available_models,
                &resp.capabilities,
            )));
        }
        let Json(resp) = profiles::update_global_runtime_settings_patch(
            State(state),
            Path(agent_raw.clone()),
            parsed.settings,
            parsed.mask,
        )
        .await?;
        let value =
            serde_json::to_value(&resp).map_err(|e| ApiError::internal(e.to_string()))?;
        return Ok(Json(attach_pi_effective(
            agent,
            value,
            &resp.runtime_settings,
            &resp.available_models,
            &resp.capabilities,
        )));
    }

    if !parsed.mask.any() {
        // 空对象：200，零写盘、零备份（默认值文件与各卡文件均不触碰）。
        let mut resp = build_get_response(&state, agent)?;
        resp.applied_count = Some(0);
        return Ok(Json(serde_json::to_value(resp).map_err(|e| {
            ApiError::internal(e.to_string())
        })?));
    }

    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _guard = switch_lock.lock().await;
    let outcome = apply_agent_defaults_patch_with_hook(
        &state,
        agent,
        parsed.settings,
        Some(parsed.mask),
        |_id, _idx| Ok(()),
    )?;
    // 成功落盘后 GET 形态经 build_get_response 回读，两端字段口径一致。
    let mut resp = build_get_response(&state, agent)?;
    resp.applied_count = Some(outcome.applied_count);
    resp.backup_id = Some(outcome.backup_id);
    Ok(Json(serde_json::to_value(resp).map_err(|e| {
        ApiError::internal(e.to_string())
    })?))
}

// ============ 批量下发的计划 / 快照 / 回滚 ============

#[derive(Debug, Clone)]
enum ApplyTarget {
    /// 零拷贝绑定目录（宿主默认卡 dir = 宿主默认目录本身）。
    BoundDir {
        dir: PathBuf,
        is_host_default: bool,
    },
    /// Antigravity 账号 home（配置文件在其 `.gemini/antigravity-cli/` 下）。
    AntigravityHome { home: PathBuf },
    /// 活跃 `api-shared` 共享副本目录（D-104：`<agent>-accounts/account-api`，仅 Claude/Codex）。
    SharedApiDir { dir: PathBuf },
    /// 无 per-card 文件的 Agent 走既有宿主通道（仅活跃卡下发时适用）。
    HostOnly,
    /// 只有 DB 落盘（无 per-card 文件、非活跃卡，沿用既有单卡写入语义）。
    NoFileWrite,
}

#[derive(Debug, Clone)]
struct AccountPlan {
    profile_id: String,
    summary: ProfileSummary,
    per_settings: ProfileRuntimeSettings,
    per_caps_supports_default_model: bool,
    snapshot_runtime_settings: Option<ProfileRuntimeSettings>,
    snapshot_model: Option<String>,
    files: Vec<PathBuf>,
    target: ApplyTarget,
    is_host_default: bool,
    /// T582/I-305：本卡写盘掩码（`None` = 全量旧语义）。
    field_mask: Option<RuntimeFieldMask>,
}

#[derive(Debug, Clone)]
struct FileSnapshot {
    exists: bool,
    bytes: Vec<u8>,
}

fn config_path_for_dir(agent: AgentKind, dir: &FsPath) -> PathBuf {
    match agent {
        AgentKind::Claude => dir.join("settings.json"),
        _ => dir.join("config.toml"),
    }
}

fn host_only_files(state: &AppState, agent: AgentKind) -> Vec<PathBuf> {
    provider_for(agent)
        .backup_targets(&state.config.user_home)
        .into_iter()
        .filter(|p| !p.is_dir())
        .collect()
}

fn build_account_plan(
    state: &AppState,
    row: &ProfileRow,
    global_settings: &ProfileRuntimeSettings,
    patch: Option<(&ProfileRuntimeSettings, &RuntimeFieldMask)>,
) -> Result<AccountPlan, ApiError> {
    let summary = row.summary.clone();
    let agent = summary.agent;
    let user_home = &state.config.user_home;

    let per_caps = profiles::runtime_capabilities_for_paths(
        agent,
        Some(summary.auth_kind),
        None,
        &state.config.data_dir,
        user_home,
    );
    // T582/I-305：补丁形态逐卡把提交字段合入该卡库内现值（该家/该卡能力
    // 不支持的已提交字段直接丢弃、保留原值）；全量形态沿用历史整份替换。
    let (per_settings, field_mask) = match patch {
        Some((patch_settings, mask)) => {
            let mut merged = summary.runtime_settings.clone().unwrap_or_default();
            if mask.default_model && per_caps.supports_default_model {
                merged.default_model = patch_settings.default_model.clone();
            }
            if mask.default_thinking_level && per_caps.supports_global_thinking {
                merged.default_thinking_level = patch_settings.default_thinking_level.clone();
            }
            if mask.subagent_model && per_caps.supports_subagent_model {
                merged.subagent_model = patch_settings.subagent_model.clone();
            }
            if mask.subagent_thinking_level && per_caps.supports_subagent_thinking {
                merged.subagent_thinking_level = patch_settings.subagent_thinking_level.clone();
            }
            if mask.auto_compact_enabled && per_caps.supports_auto_compact_toggle {
                merged.auto_compact_enabled = patch_settings.auto_compact_enabled;
            }
            if mask.auto_compact_trigger_tokens && per_caps.supports_auto_compact_trigger {
                merged.auto_compact_trigger_tokens = patch_settings.auto_compact_trigger_tokens;
            }
            let effective = RuntimeFieldMask {
                default_model: mask.default_model && per_caps.supports_default_model,
                default_thinking_level: mask.default_thinking_level
                    && per_caps.supports_global_thinking,
                subagent_model: mask.subagent_model && per_caps.supports_subagent_model,
                subagent_thinking_level: mask.subagent_thinking_level
                    && per_caps.supports_subagent_thinking,
                auto_compact_enabled: mask.auto_compact_enabled
                    && per_caps.supports_auto_compact_toggle,
                auto_compact_trigger_tokens: mask.auto_compact_trigger_tokens
                    && per_caps.supports_auto_compact_trigger,
                ..RuntimeFieldMask::none()
            };
            (merged, Some(effective))
        }
        None => {
            let mut per_settings = global_settings.clone();
            profiles::strip_unsupported_runtime_settings(&mut per_settings, &per_caps);
            (per_settings, None)
        }
    };

    let (target, files, is_host_default) = if agent == AgentKind::Antigravity {
        let payload = profiles::decrypt_row_payload(state, row)?;
        let (home, is_host) = crate::providers::antigravity::resolve_account_home(&payload, user_home)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let only_subagent_model = field_mask.as_ref().is_some_and(|m| {
            m.subagent_model
                && !m.default_model
                && !m.default_thinking_level
                && !m.auto_compact_enabled
                && !m.auto_compact_trigger_tokens
                && !m.auto_compact_trigger_expr
        });
        if only_subagent_model {
            (ApplyTarget::NoFileWrite, Vec::new(), is_host)
        } else {
            let app_dir = home.join(".gemini").join("antigravity-cli");
            (
                ApplyTarget::AntigravityHome { home },
                vec![app_dir.join("settings.json"), app_dir.join(".codinghub-env")],
                is_host,
            )
        }
    } else if matches!(
        agent,
        AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok
    ) && summary.auth_kind != AuthKind::ApiKey
    {
        // 零拷贝直写通道（与 `update_profile_runtime_settings` 同口径）：
        // 解密零 token 指针定位绑定目录，命中与否都只写该卡目录。
        let payload = profiles::decrypt_row_payload(state, row)?;
        match resolve_account_dir(agent, &payload, user_home) {
            Some(Ok((dir, is_host))) => {
                let files = vec![config_path_for_dir(agent, &dir)];
                (
                    ApplyTarget::BoundDir {
                        dir,
                        is_host_default: is_host,
                    },
                    files,
                    is_host,
                )
            }
            Some(Err(e)) => return Err(ApiError::bad_request(e.to_string())),
            None => {
                // 旧快照卡：保持既有语义——仅活跃卡落宿主配置。
                if summary.is_active_default {
                    let files = host_only_files(state, agent);
                    (ApplyTarget::HostOnly, files, false)
                } else {
                    (ApplyTarget::NoFileWrite, Vec::new(), false)
                }
            }
        }
    } else if uses_shared_api_replica(agent, summary.auth_kind) {
        let dir = state.config.agent_api_shared_dir(agent);
        let files = vec![config_path_for_dir(agent, &dir)];
        (ApplyTarget::SharedApiDir { dir }, files, false)
    } else if summary.is_active_default {
        let files = host_only_files(state, agent);
        (ApplyTarget::HostOnly, files, false)
    } else {
        (ApplyTarget::NoFileWrite, Vec::new(), false)
    };

    Ok(AccountPlan {
        profile_id: summary.id.clone(),
        snapshot_runtime_settings: summary.runtime_settings.clone(),
        snapshot_model: summary.model.clone(),
        per_caps_supports_default_model: per_caps.supports_default_model,
        summary,
        per_settings,
        files,
        target,
        is_host_default,
        field_mask,
    })
}

fn snapshot_file(path: &FsPath) -> Result<FileSnapshot, ApiError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(FileSnapshot {
            exists: true,
            bytes,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FileSnapshot {
            exists: false,
            bytes: Vec::new(),
        }),
        Err(e) => Err(ApiError::internal(format!(
            "failed to snapshot {}: {e}",
            path.display()
        ))),
    }
}

fn restore_file_snapshot(path: &FsPath, snapshot: &FileSnapshot) -> Result<(), String> {
    if snapshot.exists {
        backup::atomic_write_file(path, &snapshot.bytes, true)
            .map_err(|e| format!("failed to restore {}: {e:#}", path.display()))
    } else {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!(
                "failed to remove created {}: {e}",
                path.display()
            )),
        }
    }
}

/// 对已尝试的账户做全量回滚：DB 的 `runtime_settings_json` 与 `model` 列逐卡
/// 还原（无论下发时该卡是否同步了 model 列，还原都写回快照原值）；磁盘文件
/// 按 distinct 路径逐字节还原（原本不存在的删掉）。返回回滚过程的错误清单。
fn rollback_attempted(
    state: &AppState,
    attempted: &[AccountPlan],
    snapshots: &BTreeMap<PathBuf, FileSnapshot>,
) -> Vec<String> {
    let mut errors = Vec::new();
    for plan in attempted.iter().rev() {
        let now = Utc::now().to_rfc3339();
        if let Err(e) = state.db.update_runtime_settings_and_model(
            &plan.profile_id,
            plan.snapshot_runtime_settings.as_ref(),
            Some(plan.snapshot_model.as_deref()),
            &now,
        ) {
            errors.push(format!(
                "rollback db for {} failed: {e:#}",
                plan.profile_id
            ));
        }
    }
    let mut distinct_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for plan in attempted {
        distinct_paths.extend(plan.files.iter().cloned());
    }
    for path in distinct_paths.iter().rev() {
        if let Some(snapshot) = snapshots.get(path) {
            if let Err(e) = restore_file_snapshot(path, snapshot) {
                errors.push(e);
            }
        }
    }
    errors
}

fn dispatch_dir_apply(
    agent: AgentKind,
    dir: &FsPath,
    is_host_default: bool,
    settings: &ProfileRuntimeSettings,
    ctx: &crate::providers::RuntimeApplyContext,
) -> anyhow::Result<()> {
    match agent {
        AgentKind::Claude => {
            crate::providers::claude::ClaudeProvider::apply_runtime_settings_to_file(
                &dir.join("settings.json"),
                settings,
                ctx,
            )?;
        }
        AgentKind::Codex => {
            let default_codex_home: &FsPath = if is_host_default { dir } else { FsPath::new("") };
            crate::providers::codex::CodexProvider::apply_runtime_settings_to_dir(
                dir,
                settings,
                ctx,
                default_codex_home,
            )?;
        }
        AgentKind::Kimi => {
            crate::providers::kimi::apply_kimi_runtime_settings_with_ctx(dir, settings, ctx)?;
        }
        AgentKind::Grok => {
            crate::providers::grok::GrokProvider::apply_runtime_settings_to_dir_with_ctx(
                dir, settings, ctx,
            )?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_plan_file(
    state: &AppState,
    plan: &AccountPlan,
    settings: &ProfileRuntimeSettings,
) -> Result<(), String> {
    let agent = plan.summary.agent;
    let mut ctx = profiles::runtime_context_from_summary(agent, &plan.summary);
    ctx.field_mask = plan.field_mask;
    if agent == AgentKind::Antigravity {
        // 与单卡写入同口径：注入 agy 实时模型标签（静态兜底 + 缓存叠加）。
        ctx.agy_model_labels = profiles::build_agy_model_labels(
            &state.config.data_dir,
            &state.config.user_home,
            Some(&plan.summary.id),
            plan.summary.cached_models.as_deref(),
        );
    }
    let result: anyhow::Result<()> = (|| {
        match &plan.target {
            ApplyTarget::BoundDir {
                dir,
                is_host_default,
            } => dispatch_dir_apply(agent, dir, *is_host_default, settings, &ctx),
            ApplyTarget::SharedApiDir { dir } => {
                crate::account_dirs::ensure_account_dir_skeleton(
                    agent,
                    dir,
                    &state.config.user_home,
                    &state.config.data_dir,
                )?;
                dispatch_dir_apply(agent, dir, false, settings, &ctx)
            }
            ApplyTarget::AntigravityHome { home } => {
                crate::providers::antigravity::apply_runtime_settings_to_account_home_with(
                    home, settings, &ctx,
                )?;
                Ok(())
            }
            ApplyTarget::HostOnly => {
                provider_for(agent).apply_runtime_settings_only(
                    &state.config.user_home,
                    settings,
                    &ctx,
                )?;
                Ok(())
            }
            ApplyTarget::NoFileWrite => Ok(()),
        }
    })();
    result.map_err(|e| format!("{e:#}"))
}

fn common_ancestor(paths: &[PathBuf]) -> PathBuf {
    let parents: Vec<PathBuf> = paths
        .iter()
        .filter_map(|p| p.parent().map(|parent| parent.to_path_buf()))
        .collect();
    let Some(first) = parents.first() else {
        return PathBuf::from("/");
    };
    let mut common = first.clone();
    for other in parents.iter().skip(1) {
        let mut prefix = PathBuf::new();
        for (a, b) in common.components().zip(other.components()) {
            if a == b {
                prefix.push(a.as_os_str());
            } else {
                break;
            }
        }
        common = prefix;
    }
    if common.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        common
    }
}

/// 批量下发核心（同步实现，供 handler 持锁调用、单测注入中途失败）。
///
/// 顺序：裁剪 → 能力校验 → 逐卡计划（DB 快照 + 磁盘字节快照）→
/// `backup::create_backup` 正式备份落盘并入库 → 逐卡（DB 更新 → 钩子 →
/// 配置文件写入）→ 全部成功后才原子写入默认值文件。任一步失败，已尝试
/// 账户全量回滚（DB + 磁盘逐字节，含宿主默认配置文件），默认值文件不写，
/// 以 500 返回并在错误信息中列明失败账户。
///
/// `hook(profile_id, index)` 在每卡 DB 更新后、文件写入前调用：返回 `Err`
/// 即模拟该卡写入失败（单测精准注入点；正常路径恒 `Ok`）。钩子失败同样
/// 触发对本卡半截 DB 变更的全量回滚。
/// 全量下发入口（历史语义：整份替换）：既有内部调用方与回归测试继续使用。
pub(crate) fn apply_agent_defaults_with_hook<F>(
    state: &AppState,
    agent: AgentKind,
    raw_settings: ProfileRuntimeSettings,
    hook: F,
) -> Result<AgentDefaultsApplyOutcome, ApiError>
where
    F: FnMut(&str, usize) -> Result<(), String>,
{
    apply_agent_defaults_patch_with_hook(state, agent, raw_settings, None, hook)
}

/// T582/I-305 批量下发核心：`patch_mask = Some(..)` 时只合并提交字段
/// （库 / 默认值文件 / 磁盘三处同口径），`None` 时沿用历史全量语义。
pub(crate) fn apply_agent_defaults_patch_with_hook<F>(
    state: &AppState,
    agent: AgentKind,
    raw_settings: ProfileRuntimeSettings,
    patch_mask: Option<RuntimeFieldMask>,
    mut hook: F,
) -> Result<AgentDefaultsApplyOutcome, ApiError>
where
    F: FnMut(&str, usize) -> Result<(), String>,
{
    if matches!(agent, AgentKind::Pi | AgentKind::Omp) {
        return Err(ApiError::bad_request(format!(
            "{agent} 的默认运行设置请走 global-runtime-settings 接口"
        )));
    }

    // 1) 裁剪 + 能力矩阵 + 候选模型校验（非法值先于任何落盘 400 拒止）。
    // 补丁形态只规范提交字符串的 trim，不清零任何字段（合并在逐卡/默认值文件层做）。
    let mut settings = raw_settings;
    let is_patch = patch_mask.is_some();
    if is_patch {
        fn norm_patch_field(value: &mut Option<String>) {
            *value = value
                .take()
                .and_then(|s| {
                    let t = s.trim().to_string();
                    (!t.is_empty()).then_some(t)
                });
        }
        norm_patch_field(&mut settings.default_model);
        norm_patch_field(&mut settings.default_thinking_level);
        norm_patch_field(&mut settings.subagent_model);
        norm_patch_field(&mut settings.subagent_thinking_level);
    } else {
        sanitize_agent_default_settings(&mut settings);
    }
    let capabilities = profiles::runtime_capabilities_for_paths(
        agent,
        None,
        None,
        &state.config.data_dir,
        &state.config.user_home,
    );
    if !capabilities.supported {
        return Err(ApiError::bad_request(format!(
            "{agent} 暂不支持运行配置调优，无法设置默认运行设置"
        )));
    }
    // Stage 166 (M4-1 / D-103): 严格仅下发到宿主原生账户，绝不修改任何隔离副本或 account-api/；
    // 校验模型集合也严格取自原生 env_models 行。
    let rows: Vec<ProfileRow> = load_agent_rows(state, agent)?
        .into_iter()
        .filter(|row| {
            !should_skip_api_key_card(agent, row.summary.auth_kind)
                && (matches!(
                    agent,
                    AgentKind::Antigravity | AgentKind::Claude | AgentKind::Codex
                ) || account_is_native(state, row))
        })
        .collect();
    let available_models = if agent == AgentKind::Antigravity {
        aggregate_available_models(state, agent, &rows)
    } else {
        crate::api::system::ensure_native_env_model_scanned_sync(
            &state.db,
            &state.crypto,
            agent,
            &state.config.user_home,
            Some(&state.config.data_dir),
        )
        .models
    };
    profiles::validate_runtime_settings_with_models(agent, &capabilities, &available_models, &settings)?;
    // 默认值文件落盘内容：补丁形态为「既有文件 ∪ 本次提交」（全局能力不支持
    // 的已提交字段丢弃、保留文件原值）；全量形态为裁剪后的整份设置。
    let defaults_to_save: ProfileRuntimeSettings = if let Some(mask) = patch_mask {
        let existing_defaults =
            load_agent_default_settings(&state.config.data_dir, agent).unwrap_or_default();
        let mut merged = apply_patch_onto(&existing_defaults, &settings, &mask);
        if mask.default_model && !capabilities.supports_default_model {
            merged.default_model = existing_defaults.default_model.clone();
        }
        if mask.default_thinking_level && !capabilities.supports_global_thinking {
            merged.default_thinking_level = existing_defaults.default_thinking_level.clone();
        }
        if mask.subagent_model && !capabilities.supports_subagent_model {
            merged.subagent_model = existing_defaults.subagent_model.clone();
        }
        if mask.subagent_thinking_level && !capabilities.supports_subagent_thinking {
            merged.subagent_thinking_level = existing_defaults.subagent_thinking_level.clone();
        }
        if mask.auto_compact_enabled && !capabilities.supports_auto_compact_toggle {
            merged.auto_compact_enabled = existing_defaults.auto_compact_enabled;
        }
        if mask.auto_compact_trigger_tokens && !capabilities.supports_auto_compact_trigger {
            merged.auto_compact_trigger_tokens = existing_defaults.auto_compact_trigger_tokens;
        }
        merged
    } else {
        profiles::strip_unsupported_runtime_settings(&mut settings, &capabilities);
        settings.clone()
    };

    // 2) 逐卡计划（宿主默认卡优先，其余按 id 稳定排序，保证下发与回滚
    // 顺序确定；`api-shared` 多卡共用同一物理文件，靠路径去重处理）。
    let mut plans: Vec<AccountPlan> = Vec::with_capacity(rows.len());
    for row in &rows {
        let plan = build_account_plan(
            state,
            row,
            &settings,
            patch_mask.as_ref().map(|m| (&settings, m)),
        )
        .map_err(|e| {
            let ApiError {
                status,
                message,
                code,
                reason,
            } = e;
            ApiError {
                status,
                message: format!(
                    "agent 默认运行设置下发失败（profile {}: {message}），未修改任何账户",
                    row.summary.id
                ),
                code,
                reason,
            }
        })?;
        plans.push(plan);
    }
    plans.sort_by(|a, b| {
        b.is_host_default
            .cmp(&a.is_host_default)
            .then_with(|| a.profile_id.cmp(&b.profile_id))
    });

    // 3) 磁盘字节快照（按路径去重）+ 正式备份落盘。
    let distinct_files: Vec<PathBuf> = plans
        .iter()
        .flat_map(|plan| plan.files.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut snapshots: BTreeMap<PathBuf, FileSnapshot> = BTreeMap::new();
    for plan in &plans {
        for path in &plan.files {
            if !snapshots.contains_key(path) {
                let snapshot = snapshot_file(path).map_err(|e| {
                    ApiError::internal(format!(
                        "agent 默认运行设置下发失败（profile {}: {}），未修改任何账户",
                        plan.profile_id, e.message
                    ))
                })?;
                snapshots.insert(path.clone(), snapshot);
            }
        }
    }
    let backup_base = if distinct_files.is_empty() {
        state.config.user_home.clone()
    } else {
        common_ancestor(&distinct_files)
    };
    let backup_record = backup::create_backup(
        &state.config.data_dir,
        agent,
        AGENT_DEFAULTS_BACKUP_REASON,
        &distinct_files,
        &backup_base,
    )?;
    state.db.insert_backup(&backup_record)?;

    // 4) 逐卡下发：DB 更新 → 注入钩子 → 写配置文件。
    let mut failure: Option<(String, String)> = None;
    let mut failed_index: Option<usize> = None;
    for (idx, plan) in plans.iter().enumerate() {
        let stored: Option<ProfileRuntimeSettings> =
            if plan.summary.auth_kind == AuthKind::ApiKey
                && profiles::supports_runtime_settings_agent(agent)
            {
                Some(plan.per_settings.clone())
            } else if !plan.per_settings.is_empty() {
                Some(plan.per_settings.clone())
            } else {
                None
            };
        // T582：补丁形态下未提交 defaultModel 时绝不同步 model 列。
        let sync_model: Option<Option<&str>> = if patch_mask.is_some_and(|m| !m.default_model) {
            None
        } else if plan.summary.auth_kind == AuthKind::ApiKey
            && plan.per_caps_supports_default_model
        {
            Some(plan.per_settings.default_model.as_deref())
        } else {
            None
        };
        let updated_at = Utc::now().to_rfc3339();
        if let Err(e) = state.db.update_runtime_settings_and_model(
            &plan.profile_id,
            stored.as_ref(),
            sync_model,
            &updated_at,
        ) {
            failure = Some((
                plan.profile_id.clone(),
                format!("failed to update runtime settings in db: {e:#}"),
            ));
            failed_index = Some(idx);
            break;
        }
        if let Err(msg) = hook(&plan.profile_id, idx) {
            failure = Some((plan.profile_id.clone(), msg));
            failed_index = Some(idx);
            break;
        }
        if let Err(msg) = apply_plan_file(state, plan, &plan.per_settings.clone()) {
            failure = Some((plan.profile_id.clone(), msg));
            failed_index = Some(idx);
            break;
        }
    }

    if let Some((failed_id, msg)) = failure {
        let attempted = &plans[..=failed_index.unwrap_or(0)];
        let rollback_errors = rollback_attempted(state, attempted, &snapshots);
        let mut message = format!(
            "agent 默认运行设置下发失败（profile {failed_id}: {msg}），已回滚 {} 个账户的配置与数据库（backupId={}）",
            attempted.len(),
            backup_record.id
        );
        if !rollback_errors.is_empty() {
            message.push_str(&format!("；回滚错误: {}", rollback_errors.join("; ")));
        }
        return Err(ApiError::internal(message));
    }

    // 5) 全部成功后才写默认值文件；写失败同样全量回滚，绝不留半截状态。
    if let Err(e) = save_agent_default_settings(&state.config.data_dir, agent, &defaults_to_save) {
        let rollback_errors = rollback_attempted(state, &plans, &snapshots);
        let mut message = format!(
            "agent 默认运行设置保存失败（{e:#}），已回滚 {} 个账户的配置与数据库（backupId={}）",
            plans.len(),
            backup_record.id
        );
        if !rollback_errors.is_empty() {
            message.push_str(&format!("；回滚错误: {}", rollback_errors.join("; ")));
        }
        return Err(ApiError::internal(message));
    }

    Ok(AgentDefaultsApplyOutcome {
        applied_count: plans.len(),
        account_count: rows.len(),
        backup_id: backup_record.id.clone(),
        settings: defaults_to_save,
        capabilities,
        available_models,
    })
}

// ============ 新账户播种钩子 ============

/// 新账户播种钩子（C560）：仅当 `summary.runtime_settings.is_none()` 时生效。
/// 读取默认值文件并裁剪后写入 DB `runtime_settings_json`（沿用既有单卡写入
/// 的 stored / model 同步口径），并同步更新 `summary`；有绑定账号目录的
/// 新卡（宿主默认卡 / isolated 副号）再把默认配置同步落盘至其配置文件，
/// 落盘失败只安全跳过磁盘写、保留 DB 默认值（建号流程绝不因此失败）。
/// 已显式设定 `runtime_settings` 的卡一律原样返回，绝不覆盖。
pub(crate) fn seed_profile_defaults_if_configured(state: &AppState, summary: &mut ProfileSummary) {
    if summary.runtime_settings.is_some() {
        return;
    }
    let agent = summary.agent;
    if matches!(agent, AgentKind::Pi | AgentKind::Omp) {
        // pi 走全局配置、omp 已退出配置体系，均不经默认值文件播种。
        return;
    }
    // C569：单一 API agent 的 ApiKey 新卡（受管卡与旧卡）不经默认值
    // 播种，绝不写 DB runtime_settings_json / model、绝不写磁盘文件。
    if should_skip_api_key_card(agent, summary.auth_kind) {
        return;
    }
    let Some(mut settings) = load_agent_default_settings(&state.config.data_dir, agent) else {
        return;
    };
    sanitize_agent_default_settings(&mut settings);
    let capabilities = profiles::runtime_capabilities_for_paths(
        agent,
        Some(summary.auth_kind),
        None,
        &state.config.data_dir,
        &state.config.user_home,
    );
    profiles::strip_unsupported_runtime_settings(&mut settings, &capabilities);
    if settings.is_empty() {
        return;
    }

    let stored: Option<ProfileRuntimeSettings> =
        if summary.auth_kind == AuthKind::ApiKey && profiles::supports_runtime_settings_agent(agent)
        {
            Some(settings.clone())
        } else if !settings.is_empty() {
            Some(settings.clone())
        } else {
            None
        };
    let sync_model: Option<Option<&str>> =
        if summary.auth_kind == AuthKind::ApiKey && capabilities.supports_default_model {
            Some(settings.default_model.as_deref())
        } else {
            None
        };
    let now = Utc::now().to_rfc3339();
    let _ = state.db.update_runtime_settings_and_model(
        &summary.id,
        stored.as_ref(),
        sync_model,
        &now,
    );
    if summary.auth_kind == AuthKind::ApiKey && capabilities.supports_default_model {
        summary.model = settings.default_model.clone();
    }
    summary.runtime_settings = stored;

    // 磁盘同步（尽力而为）：仅对有绑定账号目录的新卡落盘，文件尚未就绪
    // 或落盘失败时安全跳过，DB 默认值保留。
    let Ok(Some(row)) = state.db.get_profile(&summary.id) else {
        return;
    };
    let Ok(payload) = profiles::decrypt_row_payload(state, &row) else {
        return;
    };
    let mut ctx = profiles::runtime_context_from_summary(agent, summary);
    // T582/I-305：给新账户播种只播默认值文件里已有的字段（掩码按字段实有
    // 值派生），其余磁盘槽位不因播种被清除。
    ctx.field_mask = Some(RuntimeFieldMask {
        default_model: settings.default_model.is_some(),
        default_thinking_level: settings.default_thinking_level.is_some(),
        subagent_model: settings.subagent_model.is_some(),
        subagent_thinking_level: settings.subagent_thinking_level.is_some(),
        auto_compact_enabled: settings.auto_compact_enabled.is_some(),
        auto_compact_trigger_tokens: settings.auto_compact_trigger_tokens.is_some(),
        model_thinking_levels: !settings.model_thinking_levels.is_empty(),
        enabled_models: settings.enabled_models.is_some(),
        auto_compact_keep_recent_tokens: settings.auto_compact_keep_recent_tokens.is_some(),
        model_compact_overrides: !settings.model_compact_overrides.is_empty(),
        auto_compact_trigger_expr: settings.auto_compact_trigger_expr.is_some(),
        model_keep_recent_overrides: !settings.model_keep_recent_overrides.is_empty(),
        subagent_model_force: settings.subagent_model_force.is_some(),
    });
    if agent == AgentKind::Antigravity {
        ctx.agy_model_labels = profiles::build_agy_model_labels(
            &state.config.data_dir,
            &state.config.user_home,
            Some(&summary.id),
            summary.cached_models.as_deref(),
        );
        if let Ok((home, _is_host)) =
            crate::providers::antigravity::resolve_account_home(&payload, &state.config.user_home)
        {
            let _ = crate::providers::antigravity::apply_runtime_settings_to_account_home_with(
                &home, &settings, &ctx,
            );
        }
        return;
    }
    if let Some(Ok((dir, is_host))) = resolve_account_dir(agent, &payload, &state.config.user_home) {
        let _ = dispatch_dir_apply(agent, &dir, is_host, &settings, &ctx);
    }
}

#[cfg(test)]
mod i591_tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::crypto::CryptoService;
    use crate::db::Db;
    use crate::herdr::HerdrClient;
    use crate::models::{AuthKind, RuntimeModelOption, SecretPayload};

    fn mk_state(tmp: &tempfile::TempDir) -> (AppState, PathBuf, PathBuf) {
        let data = tmp.path().join("data");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let crypto = CryptoService::load_or_create(&data).unwrap();
        let db = Db::open(&data.join("agent_panel.db")).unwrap();
        let state = AppState {
            config: AppConfig::resolve(
                Some(data.clone()),
                Some(home.clone()),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: HerdrClient::new(home.clone()),
            oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
            db,
            crypto,
        };
        (state, data, home)
    }

    fn mk_profile(
        state: &AppState,
        id: &str,
        agent: AgentKind,
        auth_kind: AuthKind,
        bind_dir: &FsPath,
        is_host_default: bool,
        cached_models: Option<Vec<RuntimeModelOption>>,
    ) {
        let now = Utc::now().to_rfc3339();
        let mut payload = SecretPayload::default();
        payload.extra_env.insert(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            bind_dir.to_string_lossy().into_owned(),
        );
        if agent == AgentKind::Antigravity {
            payload.extra_env.insert(
                "AGY_ACCOUNT_HOME".to_string(),
                bind_dir.to_string_lossy().into_owned(),
            );
        }
        let encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        let summary = crate::models::ProfileSummary {
            id: id.to_string(),
            agent,
            name: id.to_string(),
            auth_kind,
            base_url: None,
            model: None,
            credential_hint: None,
            tags: Vec::new(),
            notes: None,
            is_active_default: is_host_default,
            created_at: now.clone(),
            updated_at: now,
            last_checked_at: None,
            last_check_status: None,
            last_check_message: None,
            quota: None,
            runtime_settings: None,
            cached_models,
            pi_provider_id: None,
            pi_live_enabled: None,
            is_host_default: Some(is_host_default),
            host_api_remnants: None,
        };
        state
            .db
            .insert_profile(&crate::db::ProfileRow {
                summary,
                encrypted_payload,
            })
            .unwrap();
    }

    #[test]
    fn i591_claude_writes_native_and_official_replicas_skips_api_and_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let (state, data, home) = mk_state(&dir);

        let native_dir = home.join(".claude");
        let official_dir = data.join("claude-accounts/official-2");
        let api_dir = data.join("claude-accounts/account-api");
        std::fs::create_dir_all(&native_dir).unwrap();
        std::fs::create_dir_all(&official_dir).unwrap();
        std::fs::create_dir_all(&api_dir).unwrap();
        std::fs::write(native_dir.join("settings.json"), "{}\n").unwrap();
        std::fs::write(official_dir.join("settings.json"), "{}\n").unwrap();
        let api_before = br#"{"env":{"ANTHROPIC_DEFAULT_SONNET_MODEL":"keep-api"}}"#;
        std::fs::write(api_dir.join("settings.json"), api_before).unwrap();

        mk_profile(&state, "claude-native", AgentKind::Claude, AuthKind::OAuth, &native_dir, true, None);
        mk_profile(&state, "claude-official-2", AgentKind::Claude, AuthKind::OAuth, &official_dir, false, None);
        mk_profile(&state, "claude-api", AgentKind::Claude, AuthKind::ApiKey, &api_dir, false, None);

        let mut patch = ProfileRuntimeSettings::default();
        patch.subagent_model = Some("claude-haiku-4-5".to_string());
        let mask = RuntimeFieldMask {
            subagent_model: true,
            ..Default::default()
        };

        // Failure on 2nd profile must roll back 1st profile byte-for-byte
        let err = apply_agent_defaults_patch_with_hook(
            &state,
            AgentKind::Claude,
            patch.clone(),
            Some(mask),
            |pid, _| {
                if pid == "claude-official-2" {
                    Err("injected failure".to_string())
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(err.message.contains("已回滚"));
        assert_eq!(std::fs::read_to_string(native_dir.join("settings.json")).unwrap(), "{}\n");
        assert_eq!(std::fs::read(api_dir.join("settings.json")).unwrap(), api_before);

        // Success writes native + official replica, leaves API replica untouched
        let out = apply_agent_defaults_patch_with_hook(
            &state,
            AgentKind::Claude,
            patch,
            Some(mask),
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(out.applied_count, 2);
        assert!(std::fs::read_to_string(native_dir.join("settings.json")).unwrap().contains("claude-haiku-4-5"));
        assert!(std::fs::read_to_string(official_dir.join("settings.json")).unwrap().contains("claude-haiku-4-5"));
        assert_eq!(std::fs::read(api_dir.join("settings.json")).unwrap(), api_before);
    }

    #[test]
    fn i591_agy_subagent_model_saves_to_defaults_only_without_touching_official_settings() {
        let dir = tempfile::tempdir().unwrap();
        let (state, data, home) = mk_state(&dir);
        let agy_dir = home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&agy_dir).unwrap();
        let official_bytes = br#"{"model":"Gemini 4 Neon (High)"}"#;
        std::fs::write(agy_dir.join("settings.json"), official_bytes).unwrap();

        mk_profile(
            &state,
            "agy-native",
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &home,
            true,
            Some(vec![RuntimeModelOption {
                id: "Gemini 4 Hydrogen (High)".to_string(),
                name: Some("Gemini 4 Hydrogen (High)".to_string()),
                context_window: None,
                reasoning_levels: None,
            }]),
        );

        let mut patch = ProfileRuntimeSettings::default();
        patch.subagent_model = Some("Gemini 4 Hydrogen".to_string());
        let mask = RuntimeFieldMask {
            subagent_model: true,
            ..Default::default()
        };
        apply_agent_defaults_patch_with_hook(
            &state,
            AgentKind::Antigravity,
            patch,
            Some(mask),
            |_, _| Ok(()),
        )
        .unwrap();

        assert_eq!(std::fs::read(agy_dir.join("settings.json")).unwrap(), official_bytes);
        let saved = load_agent_default_settings(&data, AgentKind::Antigravity).unwrap();
        assert_eq!(saved.subagent_model.as_deref(), Some("Gemini 4 Hydrogen"));
    }
}

#[cfg(test)]
mod tests;
