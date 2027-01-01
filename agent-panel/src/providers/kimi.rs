use super::{
    decode_snapshot_bytes, encode_snapshot_bytes, mask_secret, now_iso, validate_api_key_basic,
    write_snapshot_file, AgentProvider, RuntimeApplyContext,
};
use crate::backup::atomic_write_file;
use crate::models::{AgentKind, ProfileCheckResult, ProfileRuntimeSettings, SecretPayload};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use toml_edit::{value, DocumentMut, Item, Table};

pub const CONFIG_FILE_KEY: &str = "config.toml";
pub const CREDENTIALS_FILE_KEY: &str = "credentials.json";
/// Kimi Code CLI v2 (2.8.x) managed OAuth credentials, nested under `credentials/`.
/// The legacy flat `credentials.json` stays supported for capture/apply compat.
pub const KIMI_CODE_CREDENTIALS_KEY: &str = "credentials/kimi-code.json";
/// Kimi identity files living next to `config.toml` (`~/.kimi-code/{device_id,region}`).
pub const KIMI_DEVICE_ID_KEY: &str = "device_id";
pub const KIMI_REGION_KEY: &str = "region";
const DEFAULT_KIMI_BASE_URL: &str = "https://api.moonshot.cn/v1";
const DEFAULT_KIMI_MODEL: &str = "kimi-k2-0711-preview";

/// Host live-dir entries shared with isolated Kimi instances via symlink
/// (shallow isolation, same pattern as the other providers). Session data and
/// CLI preferences are shared so `kimi --auto --session <id>` can resume host
/// sessions; credentials/identity/config/cache/logs stay strictly private.
const KIMI_SHARED_NON_SECRET_ITEMS: &[&str] = &[
    "sessions",
    "session_index.jsonl",
    "locks",
    "file-history",
    "user-history",
    "workspace-trust",
    "projects.json",
    "tui.toml",
];

pub struct KimiProvider;

/// One entry of `provider_options["kimiModelConfigs"]` (JSON array).
#[derive(Debug, Clone)]
struct KimiModelConfig {
    id: String,
    display_name: Option<String>,
    max_context_size: Option<u64>,
    capabilities: Option<Vec<String>>,
    /// Effort levels a model accepts, written to TOML as a string array.
    /// JSON compat: string array verbatim (incl. explicit empty array);
    /// legacy bool `true -> ["low", "high", "max"]`, `false -> []`.
    support_efforts: Option<Vec<String>>,
    default_effort: Option<String>,
}

fn parse_kimi_model_configs(raw: Option<&String>) -> Vec<KimiModelConfig> {
    let mut out = Vec::new();
    let Some(raw) = raw.map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return out;
    };
    let Some(items) = val.as_array() else {
        return out;
    };
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let capabilities = obj.get("capabilities").and_then(|v| match v {
            Value::Array(arr) => {
                let caps: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                (!caps.is_empty()).then_some(caps)
            }
            Value::String(s) if !s.trim().is_empty() => Some(vec![s.trim().to_string()]),
            _ => None,
        });
        out.push(KimiModelConfig {
            id: id.to_string(),
            display_name: obj
                .get("displayName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            max_context_size: obj.get("maxContextSize").and_then(Value::as_u64),
            capabilities,
            support_efforts: parse_support_efforts(obj.get("supportEfforts")),
            default_effort: obj
                .get("defaultEffort")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        });
    }
    out
}

fn parse_support_efforts(raw: Option<&Value>) -> Option<Vec<String>> {
    match raw? {
        Value::Array(arr) => {
            let efforts: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            Some(efforts)
        }
        Value::Bool(true) => Some(vec!["low".to_string(), "high".to_string(), "max".to_string()]),
        Value::Bool(false) => Some(Vec::new()),
        _ => None,
    }
}

/// Create the `credentials/` parent directory with `0700` (matching the real
/// Kimi Code CLI layout) before any credential file is written inside it.
fn ensure_private_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        fs::create_dir(path)
            .with_context(|| format!("failed to create {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// I-062 self-heal: remove a leftover empty real `sessions/` directory in the
/// isolated dir (left behind by a previous cleanup failure) so
/// `symlink_if_target_exists` can replace it with the host symlink. A healable
/// stub is a real directory (never a symlink or plain file) that is empty or
/// only holds dot-prefixed cache entries (e.g. `.index-cache`); any real
/// entry (`wd_*` / `wm_*` / `session_*`) aborts removal — real session data
/// is never deleted. Any stat/read error also leaves the directory untouched.
fn remove_empty_kimi_sessions_stub(sessions_dst: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(sessions_dst) else {
        return Ok(());
    };
    if !meta.is_dir() {
        // Symlink or plain file: nothing to heal; `symlink_if_target_exists`
        // rewrites symlinks idempotently and never touches real files.
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(sessions_dst) else {
        return Ok(());
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return Ok(());
        };
        if !entry.file_name().to_string_lossy().starts_with('.') {
            return Ok(());
        }
    }
    fs::remove_dir_all(sessions_dst).with_context(|| {
        format!("failed to remove empty sessions stub {}", sessions_dst.display())
    })
}

impl KimiProvider {
    /// Live Kimi CLI home: `.kimi` wins unless only `.kimi-code` exists
    /// (Kimi Code CLI v2's default layout).
    pub(crate) fn resolve_live_dir(user_home: &Path) -> PathBuf {
        let primary = user_home.join(".kimi");
        let secondary = user_home.join(".kimi-code");
        if secondary.exists() && !primary.exists() {
            secondary
        } else {
            primary
        }
    }

    /// 检查详情基础字段（baseUrl / model）。
    fn seed_check_details(payload: &SecretPayload) -> HashMap<String, String> {
        let mut details = HashMap::new();
        if let Some(url) = payload.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            details.insert("baseUrl".to_string(), url.to_string());
        }
        if let Some(model) = payload.model.as_deref().filter(|s| !s.trim().is_empty()) {
            details.insert("model".to_string(), model.to_string());
        }
        details
    }

    /// D-017：解析零拷贝卡绑定的账号目录。具体路径恒优先；宿主默认哨兵仅在
    /// 调用层能提供面板 user_home 时解析（沿 `resolve_live_dir` 权威解析
    /// `.kimi` / `.kimi-code` 两种宿主布局；绝不猜进程真实 HOME）。
    fn bound_account_dir(payload: &SecretPayload, user_home: Option<&Path>) -> Option<PathBuf> {
        let raw = payload
            .extra_env
            .get(crate::account_dirs::ACCOUNT_DIR_ENV)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())?;
        if raw == crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL {
            return user_home.map(Self::resolve_live_dir);
        }
        Some(PathBuf::from(raw))
    }

    /// 只读检查绑定账号目录内活凭据（credentials/kimi-code.json 与
    /// credentials.json，零网络）；缺失时给出「待原生 CLI 登录」引导。
    fn check_account_dir_creds(
        dir: &Path,
        mut details: HashMap<String, String>,
        checked_at: String,
    ) -> ProfileCheckResult {
        details.insert("accountDir".to_string(), dir.display().to_string());
        let live = [KIMI_CODE_CREDENTIALS_KEY, CREDENTIALS_FILE_KEY]
            .iter()
            .any(|rel| {
                fs::read_to_string(dir.join(rel))
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .is_some_and(|val| {
                        ["access_token", "refresh_token", "token"]
                            .iter()
                            .any(|k| {
                                val.get(*k)
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| !s.trim().is_empty())
                            })
                    })
            });
        let has_config_api = Self::config_toml_has_user_api(dir);
        if live || has_config_api {
            ProfileCheckResult {
                ok: true,
                status: "valid".to_string(),
                message: if live {
                    "Kimi 账号目录活凭据完整".to_string()
                } else {
                    "Kimi 账号目录 config.toml API 配置可用".to_string()
                },
                details,
                checked_at,
            }
        } else {
            ProfileCheckResult {
                ok: false,
                status: "error".to_string(),
                message: "Kimi 账号目录未配置：缺少官方 OAuth 凭据且 config.toml 无有效 [providers]/[models] 配置，请通过「登录终端」用原版 kimi CLI 完成登录或配置 API".to_string(),
                details,
                checked_at,
            }
        }
    }

    /// Stage 165 (B1): 只读检测 Kimi 目录 `config.toml` 是否存在非空 `[providers.*]`
    /// 或 `[models.*]` 用户 API 配置（零网络、零凭据落盘）。
    pub(crate) fn config_toml_has_user_api(dir: &Path) -> bool {
        let Ok(raw) = fs::read_to_string(dir.join(CONFIG_FILE_KEY)) else {
            return false;
        };
        let Ok(doc) = raw.parse::<DocumentMut>() else {
            return false;
        };
        let has_providers = doc
            .get("providers")
            .and_then(|v| v.as_table_like())
            .is_some_and(|t| {
                t.iter().any(|(_, item)| {
                    item.as_table_like().is_some_and(|sub| !sub.is_empty())
                })
            });
        let has_models = doc
            .get("models")
            .and_then(|v| v.as_table_like())
            .is_some_and(|t| !t.is_empty());
        has_providers || has_models
    }

    /// Stage 165 (B1): 统一判断 Kimi 目录是否已配置可用（官方 OAuth 或 config.toml API）。
    pub(crate) fn account_dir_is_configured(dir: &Path) -> bool {
        let live = [KIMI_CODE_CREDENTIALS_KEY, CREDENTIALS_FILE_KEY]
            .iter()
            .any(|rel| {
                fs::read_to_string(dir.join(rel))
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .is_some_and(|val| {
                        ["access_token", "refresh_token", "token"]
                            .iter()
                            .any(|k| {
                                val.get(*k)
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| !s.trim().is_empty())
                            })
                    })
            });
        live || Self::config_toml_has_user_api(dir)
    }

    /// D-017 S3 返工：面板侧检查通道（携带面板 user_home）：宿主默认哨兵与
    /// 具体目录都能只读检查绑定 account_dir 活凭据（零网络）；非零拷贝卡回退
    /// 既有 `check_payload`。
    pub(crate) fn check_payload_with_home(
        &self,
        payload: &SecretPayload,
        user_home: &Path,
    ) -> ProfileCheckResult {
        let checked_at = now_iso();
        let details = Self::seed_check_details(payload);
        if let Some(dir) = Self::bound_account_dir(payload, Some(user_home)) {
            return Self::check_account_dir_creds(&dir, details, checked_at);
        }
        self.check_payload(payload)
    }

    fn merge_config_toml(existing_toml: Option<&str>, payload: &SecretPayload) -> Result<String> {
        let mut doc: DocumentMut = match existing_toml {
            Some(s) if !s.trim().is_empty() => s
                .parse::<DocumentMut>()
                .context("existing Kimi config.toml is not valid TOML")?,
            _ => DocumentMut::new(),
        };

        if let Some(snap_toml) = payload.files.get(CONFIG_FILE_KEY) {
            if let Ok(snap_doc) = snap_toml.parse::<DocumentMut>() {
                for (k, v) in snap_doc.as_table().iter() {
                    if payload.api_key.is_none() || (k != "default_model" && k != "providers" && k != "models") {
                        doc[k] = v.clone();
                    }
                }
            }
        }

        if let Some(api_key) = payload.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let model_name = payload
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| doc.get("default_model").and_then(|v| v.as_str()))
                .unwrap_or(DEFAULT_KIMI_MODEL)
                .to_string();
            let base_url = payload
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_KIMI_BASE_URL);
            let provider_id = payload
                .provider_options
                .get("kimiProviderId")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                .unwrap_or("agent_panel");
            let inferred_type = if base_url.to_ascii_lowercase().contains("anthropic") {
                "anthropic"
            } else if base_url.to_ascii_lowercase().contains("moonshot")
                || base_url.to_ascii_lowercase().contains("kimi")
            {
                "kimi"
            } else {
                "openai_legacy"
            };
            let provider_type = payload
                .provider_options
                .get("kimiProviderType")
                .map(|s| s.trim())
                .filter(|s| matches!(*s, "kimi" | "openai_legacy" | "anthropic"))
                .unwrap_or(inferred_type);

            doc["default_model"] = value(model_name.as_str());

            if !doc.contains_table("providers") {
                doc["providers"] = Item::Table(Table::new());
            }
            let providers_tbl = doc["providers"]
                .as_table_mut()
                .context("providers must be a TOML table")?;
            if !providers_tbl.contains_table(provider_id) {
                providers_tbl.insert(provider_id, Item::Table(Table::new()));
            }
            let ap_tbl = providers_tbl[provider_id]
                .as_table_mut()
                .context("providers entry must be a TOML table")?;
            ap_tbl["type"] = value(provider_type);
            ap_tbl["base_url"] = value(base_url);
            ap_tbl["api_key"] = value(api_key);

            if !doc.contains_table("models") {
                doc["models"] = Item::Table(Table::new());
            }
            let models_tbl = doc["models"]
                .as_table_mut()
                .context("models must be a TOML table")?;
            if !models_tbl.contains_table(&model_name) {
                models_tbl.insert(&model_name, Item::Table(Table::new()));
            }
            let model_tbl = models_tbl[&model_name]
                .as_table_mut()
                .context("models entry must be a TOML table")?;
            model_tbl["provider"] = value(provider_id);
            model_tbl["model"] = value(model_name.as_str());

            // Named multi-model entries: [models."<provider_id>/<model_id>"]
            // accumulated alongside the legacy single-model entry above.
            for cfg in parse_kimi_model_configs(payload.provider_options.get("kimiModelConfigs")) {
                let key = format!("{provider_id}/{}", cfg.id);
                if !models_tbl.contains_table(&key) {
                    models_tbl.insert(&key, Item::Table(Table::new()));
                }
                let named_tbl = models_tbl[&key]
                    .as_table_mut()
                    .context("named models entry must be a TOML table")?;
                named_tbl["provider"] = value(provider_id);
                named_tbl["model"] = value(cfg.id.as_str());
                let display_name = cfg
                    .display_name
                    .clone()
                    .unwrap_or_else(|| cfg.id.clone());
                named_tbl["display_name"] = value(display_name.as_str());
                if let Some(size) = cfg.max_context_size {
                    named_tbl["max_context_size"] = value(size as i64);
                }
                if let Some(caps) = cfg.capabilities {
                    let mut arr = toml_edit::Array::new();
                    for c in caps {
                        arr.push(c);
                    }
                    named_tbl["capabilities"] = value(arr);
                }
                if let Some(efforts) = cfg.support_efforts {
                    let mut arr = toml_edit::Array::new();
                    for e in efforts {
                        arr.push(e);
                    }
                    named_tbl["support_efforts"] = value(arr);
                }
                if let Some(effort) = cfg.default_effort {
                    named_tbl["default_effort"] = value(effort.as_str());
                }
            }
        } else if let Some(model) = payload.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            doc["default_model"] = value(model);
        }

        Ok(doc.to_string())
    }

    /// D-021：仅在 `kimi_dir` 内写 `config.toml`（及 `payload.files` 携带的
    /// credentials/device_id/region 快照），宿主默认通道（`apply_to_default`，
    /// 经 `resolve_live_dir` 委托）与单一共享 API 副本目录通道（S2 接线
    /// `accounts/kimi/api-shared`）共用本核心逻辑，绝不触碰宿主目录。
    pub(crate) fn apply_to_dir(
        &self,
        kimi_dir: &Path,
        payload: &SecretPayload,
    ) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        fs::create_dir_all(kimi_dir)
            .with_context(|| format!("failed to create {}", kimi_dir.display()))?;

        for (file_key, file_name) in [
            (KIMI_CODE_CREDENTIALS_KEY, KIMI_CODE_CREDENTIALS_KEY),
            (CREDENTIALS_FILE_KEY, CREDENTIALS_FILE_KEY),
            (KIMI_DEVICE_ID_KEY, KIMI_DEVICE_ID_KEY),
            (KIMI_REGION_KEY, KIMI_REGION_KEY),
        ] {
            if let Some(raw) = payload.files.get(file_key) {
                let path = kimi_dir.join(file_name);
                if file_key == KIMI_CODE_CREDENTIALS_KEY {
                    ensure_private_dir(path.parent().context("credentials file has no parent")?)?;
                }
                write_snapshot_file(&path, raw, true)?;
                touched.push(path);
            }
        }

        let config_path = kimi_dir.join("config.toml");
        if payload.files.contains_key(CONFIG_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || payload.model.is_some()
        {
            let existing = if config_path.exists() {
                Some(fs::read_to_string(&config_path)?)
            } else {
                None
            };
            let merged = Self::merge_config_toml(existing.as_deref(), payload)?;
            atomic_write_file(&config_path, merged.as_bytes(), true)?;
            touched.push(config_path);
        }

        Ok(touched)
    }
}

/// I-049: read-only echo of the runtime settings already present in a Kimi
/// CLI dir's `config.toml`:
/// - `default_model` ← top-level `default_model`;
/// - `default_thinking_level` ← the Kimi Code CLI v2 global `[thinking]`
///   table (`effort`, only when `enabled != false`), falling back to the
///   default model's own `[models."<alias>"]` `default_effort`;
/// - `model_thinking_levels` ← every `[models."<alias>"]` `default_effort`
///   (legacy per-model surface, kept for old panel defaults);
/// - `subagent_model` ← `[secondary_model].default_model` (compat fallback:
///   deprecated `model` key);
/// - `subagent_thinking_level` ← `[secondary_model].default_effort`.
/// Missing or unparsable files yield the default (empty) settings.
/// Zero writes, zero network, zero secrets.
pub fn read_runtime_settings_from_kimi_dir(dir: &Path) -> ProfileRuntimeSettings {
    let Ok(toml_str) = fs::read_to_string(dir.join(CONFIG_FILE_KEY)) else {
        return ProfileRuntimeSettings::default();
    };
    let Ok(doc) = toml_str.parse::<DocumentMut>() else {
        return ProfileRuntimeSettings::default();
    };
    let mut model_thinking_levels: HashMap<String, String> = HashMap::new();
    if let Some(models_tbl) = doc.get("models").and_then(|v| v.as_table()) {
        for (alias, item) in models_tbl.iter() {
            let Some(tbl) = item.as_table() else {
                continue;
            };
            if let Some(effort) = tbl
                .get("default_effort")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                model_thinking_levels.insert(alias.to_string(), effort.to_string());
            }
        }
    }
    let default_model = doc
        .get("default_model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // I-099: the global `[thinking]` table is the surface the real Kimi Code
    // CLI reads; `enabled = false` mutes it and falls back to the per-model
    // mirror so the panel never shows a level the CLI would ignore.
    let global_thinking_effort = doc
        .get("thinking")
        .and_then(|v| v.as_table())
        .filter(|tbl| tbl.get("enabled").and_then(|v| v.as_bool()) != Some(false))
        .and_then(|tbl| tbl.get("effort"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let default_thinking_level = global_thinking_effort.or_else(|| {
        default_model
            .as_deref()
            .and_then(|model| model_thinking_levels.get(model))
            .cloned()
    });
    // I-099: `[secondary_model]` Subagent surface; the deprecated `model`
    // key is still echoed so legacy configs round-trip in the panel.
    let secondary = doc.get("secondary_model").and_then(|v| v.as_table());
    let secondary_str = |key: &str| -> Option<String> {
        secondary
            .and_then(|tbl| tbl.get(key))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let subagent_model = secondary_str("default_model").or_else(|| secondary_str("model"));
    let subagent_thinking_level = secondary_str("default_effort");
    ProfileRuntimeSettings {
        default_model,
        default_thinking_level,
        model_thinking_levels,
        subagent_model,
        subagent_thinking_level,
        ..Default::default()
    }
}

/// I-049 pure-config write, upgraded by stage-062 (I-099) to the real Kimi
/// Code CLI v2 semantics. Shared by `apply_runtime_settings_only` (host live
/// dir), `apply_runtime_settings_to_isolated_dir` (instance dir), and the
/// D-017 zero-copy account-dir channel (stage-062 S4 wiring in
/// `api/profiles.rs`). Only ever atomically rewrites `config.toml`:
/// - `default_model`;
/// - global `[thinking]` (`enabled = true` + `effort`) — the config Kimi
///   actually reads; clearing removes only `effort` (`enabled` and any other
///   keys survive);
/// - `[secondary_model]` `default_model` + `default_effort` (Subagent pin);
///   writing removes the conflicting `models` subtable and the deprecated
///   `model` / `force` keys (prevents Kimi `CONFIG_INVALID`); with
///   `subagent_model` unset the whole table is removed so Kimi falls back to
///   inheriting the main model;
/// - `default_effort` of `[models."<alias>"]` tables that already exist
///   (legacy per-model surface); unknown models never gain a new table.
/// Credentials (`credentials/kimi-code.json`, `credentials.json`),
/// `device_id`, `region`, and every `[providers.*]` / `[services.*]` key are
/// never created, modified, or removed. There is deliberately no early exit:
/// clearing requests must reach the document diff, and the file is written
/// only when the rendered document differs from disk (no pointless rewrite
/// of an identical config). Returns the written `config.toml` path, or
/// `None` when nothing changed.
pub(crate) fn apply_kimi_runtime_settings(
    dir: &Path,
    settings: &ProfileRuntimeSettings,
) -> Result<Option<PathBuf>> {
    apply_kimi_runtime_settings_with_ctx(dir, settings, &RuntimeApplyContext::default())
}

/// T582/I-305：带字段掩码的 Kimi 写盘；旧两参入口委托至此（掩码 `None` =
/// 全量旧语义，签名不变以兼容白名单外调用方）。
pub(crate) fn apply_kimi_runtime_settings_with_ctx(
    dir: &Path,
    settings: &ProfileRuntimeSettings,
    ctx: &RuntimeApplyContext,
) -> Result<Option<PathBuf>> {
    let config_path = dir.join(CONFIG_FILE_KEY);
    let existing = if config_path.exists() {
        Some(fs::read_to_string(&config_path)?)
    } else {
        None
    };
    let mut doc: DocumentMut = match existing.as_deref() {
        Some(s) if !s.trim().is_empty() => s
            .parse::<DocumentMut>()
            .context("existing Kimi config.toml is not valid TOML")?,
        _ => DocumentMut::new(),
    };
    // Deliberately no early exit: clearing requests (unset fields) must
    // still reach the document diff below, or they would be swallowed.
    // T582：每段只在对应字段被提交（掩码命中）或全量旧通道时执行。
    if ctx.allows_default_model() {
        match trimmed_optional(settings.default_model.as_deref()) {
            Some(model) => apply_default_model_setting(&mut doc, Some(model)),
            None if ctx.has_field_mask() => {
                doc.as_table_mut().remove("default_model");
            }
            None => {}
        }
    }
    if ctx.allows_model_thinking_levels() {
        for (model, level) in &settings.model_thinking_levels {
            let level = level.trim();
            if !model.is_empty() && !level.is_empty() {
                apply_model_effort(&mut doc, model, level);
            }
        }
    }
    if ctx.allows_default_thinking_level() {
        match trimmed_optional(settings.default_thinking_level.as_deref()) {
            Some(level) => set_global_thinking_level(
                &mut doc,
                level,
                if ctx.allows_default_model() {
                    trimmed_optional(settings.default_model.as_deref())
                } else {
                    None
                },
                &settings.model_thinking_levels,
            )?,
            None => clear_global_thinking_effort(&mut doc),
        }
    }
    if ctx.allows_subagent_model() {
        match trimmed_optional(settings.subagent_model.as_deref()) {
            Some(sub) => {
                // 思考等级未提交时保留磁盘既有 default_effort；整表为新建时
                // 才以库值（settings）作伴随。
                let level_arg: Option<Option<&str>> = if ctx.allows_subagent_thinking_level() {
                    Some(trimmed_optional(settings.subagent_thinking_level.as_deref()))
                } else if doc.get("secondary_model").is_some() {
                    None
                } else {
                    Some(trimmed_optional(settings.subagent_thinking_level.as_deref()))
                };
                pin_secondary_model(&mut doc, sub, level_arg)?;
            }
            None => remove_secondary_model(&mut doc),
        }
    } else if ctx.allows_subagent_thinking_level() {
        // 只提交子代理思考等级：仅更新既有 [secondary_model] 的 default_effort。
        if let Some(tbl) = doc.get_mut("secondary_model").and_then(|v| v.as_table_mut()) {
            match trimmed_optional(settings.subagent_thinking_level.as_deref()) {
                Some(level) => {
                    tbl["default_effort"] = value(level);
                }
                None => {
                    tbl.remove("default_effort");
                }
            }
        }
    }
    let rendered = doc.to_string();
    let baseline = existing
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("");
    if rendered == baseline {
        return Ok(None);
    }
    atomic_write_file(&config_path, rendered.as_bytes(), true)?;
    Ok(Some(config_path))
}

/// Trim an optional string, treating whitespace-only values as unset.
fn trimmed_optional(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// Write top-level `default_model` when the setting is present and differs.
fn apply_default_model_setting(doc: &mut DocumentMut, model: Option<&str>) {
    let Some(model) = model else {
        return;
    };
    let current = doc
        .get("default_model")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if current != model {
        doc["default_model"] = value(model);
    }
}

/// `default_effort` lands only inside `[models."<alias>"]` tables that
/// already exist — a model missing from the table is skipped entirely.
fn apply_model_effort(doc: &mut DocumentMut, model: &str, level: &str) -> bool {
    let Some(models_tbl) = doc.get_mut("models").and_then(|v| v.as_table_mut()) else {
        return false;
    };
    let Some(tbl) = models_tbl.get_mut(model).and_then(|v| v.as_table_mut()) else {
        return false;
    };
    if tbl.get("default_effort").and_then(|v| v.as_str()) == Some(level) {
        return false;
    }
    tbl["default_effort"] = value(level);
    true
}

/// Global `[thinking]`: the level the Kimi Code CLI actually applies.
/// Ensures the table with `enabled = true` + `effort = level`, then mirrors
/// the level onto the current effective default model's existing `[models]`
/// entry (settings win; falls back to the on-disk `default_model`) unless
/// that model already has an explicit per-model override.
fn set_global_thinking_level(
    doc: &mut DocumentMut,
    level: &str,
    default_model: Option<&str>,
    per_model_overrides: &HashMap<String, String>,
) -> Result<()> {
    {
        if !doc.contains_table("thinking") {
            doc["thinking"] = Item::Table(Table::new());
        }
        let thinking = doc["thinking"]
            .as_table_mut()
            .context("thinking must be a TOML table")?;
        if thinking.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
            thinking["enabled"] = value(true);
        }
        if thinking.get("effort").and_then(|v| v.as_str()) != Some(level) {
            thinking["effort"] = value(level);
        }
    }
    let effective_model = default_model
        .map(str::to_string)
        .or_else(|| {
            doc.get("default_model")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    if let Some(model) = effective_model {
        if !per_model_overrides.contains_key(&model) {
            apply_model_effort(doc, &model, level);
        }
    }
    Ok(())
}

/// Clearing the global level: only `effort` goes away; `enabled` and any
/// other keys inside `[thinking]` survive untouched.
fn clear_global_thinking_effort(doc: &mut DocumentMut) {
    if let Some(tbl) = doc.get_mut("thinking").and_then(|v| v.as_table_mut()) {
        tbl.remove("effort");
    }
}

/// `[secondary_model]`: pin the Subagent model. Ensures the table, writes
/// `default_model`, removes the conflicting `models` subtable and the
/// deprecated `model` / `force` keys (a single pinned `default_model`
/// conflicts with the legacy multi-model surface, so Kimi would report
/// `CONFIG_INVALID` on a mixed table), and writes or clears `default_effort`.
fn pin_secondary_model(
    doc: &mut DocumentMut,
    sub: &str,
    level: Option<Option<&str>>,
) -> Result<()> {
    if !doc.contains_table("secondary_model") {
        doc["secondary_model"] = Item::Table(Table::new());
    }
    let secondary = doc["secondary_model"]
        .as_table_mut()
        .context("secondary_model must be a TOML table")?;
    if secondary
        .get("default_model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        != sub
    {
        secondary["default_model"] = value(sub);
    }
    secondary.remove("models");
    secondary.remove("model");
    secondary.remove("force");
    match level {
        Some(Some(lv)) => {
            if secondary.get("default_effort").and_then(|v| v.as_str()) != Some(lv) {
                secondary["default_effort"] = value(lv);
            }
        }
        Some(None) => {
            secondary.remove("default_effort");
        }
        None => {}
    }
    Ok(())
}

/// `[secondary_model]` one-click clear: drop the whole table so Kimi
/// inherits the main model; never leave a half table without `default_model`.
fn remove_secondary_model(doc: &mut DocumentMut) {
    doc.as_table_mut().remove("secondary_model");
}

impl AgentProvider for KimiProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let dir = Self::resolve_live_dir(user_home);
        let config_path = dir.join("config.toml");
        // Kimi Code CLI v2 stores OAuth credentials under `credentials/`; the
        // legacy flat `credentials.json` stays supported as a capture fallback.
        let v2_creds_path = dir.join(KIMI_CODE_CREDENTIALS_KEY);
        let legacy_creds_path = dir.join(CREDENTIALS_FILE_KEY);
        let (creds_path, creds_key) = if v2_creds_path.exists() {
            (v2_creds_path, KIMI_CODE_CREDENTIALS_KEY)
        } else {
            (legacy_creds_path, CREDENTIALS_FILE_KEY)
        };

        let mut payload = SecretPayload::default();
        let mut hints = Vec::new();

        if creds_path.exists() {
            let bytes = fs::read(&creds_path)
                .with_context(|| format!("failed to read {}", creds_path.display()))?;
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(email) = val.get("email").and_then(Value::as_str) {
                    hints.push(email.to_string());
                } else {
                    // v2 managed credentials carry no email; fall back to a
                    // product hint, annotating the region file when present.
                    let mut hint = "Kimi Code OAuth".to_string();
                    if let Ok(region) = fs::read_to_string(dir.join("region")) {
                        let region = region.trim();
                        if !region.is_empty() {
                            hint.push_str(" · ");
                            hint.push_str(region);
                        }
                    }
                    hints.push(hint);
                }
            }
            payload
                .files
                .insert(creds_key.to_string(), encode_snapshot_bytes(&bytes));
        }

        for (file_key, file_name) in [(KIMI_DEVICE_ID_KEY, "device_id"), (KIMI_REGION_KEY, "region")] {
            let path = dir.join(file_name);
            if path.is_file() {
                let text = fs::read_to_string(&path)
                    .with_context(|| format!("failed to read {}", path.display()))?;
                if !text.trim().is_empty() {
                    payload
                        .files
                        .insert(file_key.to_string(), encode_snapshot_bytes(text.as_bytes()));
                }
            }
        }

        if config_path.exists() {
            let toml_str = fs::read_to_string(&config_path)
                .with_context(|| format!("failed to read {}", config_path.display()))?;
            if let Ok(doc) = toml_str.parse::<DocumentMut>() {
                if let Some(m) = doc.get("default_model").and_then(|v| v.as_str()) {
                    payload.model = Some(m.to_string());
                }
                if let Some(providers) = doc.get("providers").and_then(|v| v.as_table()) {
                    for (_, p) in providers.iter() {
                        if let Some(tbl) = p.as_table() {
                            if payload.api_key.is_none() {
                                if let Some(k) = tbl
                                    .get("api_key")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.trim().is_empty())
                                {
                                    payload.api_key = Some(k.to_string());
                                    if hints.is_empty() {
                                        hints.push(mask_secret(k));
                                    }
                                }
                            }
                            if payload.base_url.is_none() {
                                if let Some(u) = tbl
                                    .get("base_url")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.trim().is_empty())
                                {
                                    payload.base_url = Some(u.to_string());
                                }
                            }
                        }
                    }
                }
            }
            payload
                .files
                .insert(CONFIG_FILE_KEY.to_string(), toml_str);
        }

        if payload.files.is_empty() && payload.api_key.is_none() {
            bail!("未在本机检测到 Kimi CLI 登录态或配置（~/.kimi/ 或 ~/.kimi-code/）");
        }

        let hint = if hints.is_empty() {
            "Kimi Snapshot".to_string()
        } else {
            hints.join(" · ")
        };
        Ok((payload, hint))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let dir = Self::resolve_live_dir(user_home);
        vec![
            dir.join("config.toml"),
            dir.join(KIMI_CODE_CREDENTIALS_KEY),
            dir.join(CREDENTIALS_FILE_KEY),
            dir.join(KIMI_DEVICE_ID_KEY),
            dir.join(KIMI_REGION_KEY),
        ]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        self.apply_to_dir(&Self::resolve_live_dir(user_home), payload)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        // D-017 零拷贝账号卡（带 PANEL_ACCOUNT_DIR）：绝不把凭据拷进 instances/，
        // 直接确保固定账号目录骨架并以目录环境（KIMI_CODE_HOME +
        // KIMI_SHIM_BYPASS）启动原版 CLI。
        if let Some(resolved) =
            crate::account_dirs::resolve_account_dir(AgentKind::Kimi, payload, user_home)
        {
            let (account_dir, is_host_default) = resolved?;
            let data_dir =
                crate::providers::claude::panel_data_dir_for_account_dir(AgentKind::Kimi, &account_dir, user_home);
            if !is_host_default {
                crate::account_dirs::ensure_account_dir_skeleton(
                    AgentKind::Kimi,
                    &account_dir,
                    user_home,
                    &data_dir,
                )?;
            }
            let mut env = HashMap::new();
            for (k, v) in crate::account_dirs::build_account_launch_env(
                AgentKind::Kimi,
                &account_dir,
                is_host_default,
                &data_dir,
            ) {
                env.insert(k, v);
            }
            for (k, v) in &payload.extra_env {
                let kt = k.trim();
                if !kt.is_empty() && kt != crate::account_dirs::ACCOUNT_DIR_ENV {
                    env.insert(kt.to_string(), v.clone());
                }
            }
            return Ok(env);
        }

        let kimi_dir = instance_dir.join("kimi");
        fs::create_dir_all(&kimi_dir)
            .with_context(|| format!("failed to create {}", kimi_dir.display()))?;

        for (file_key, file_name) in [
            (KIMI_CODE_CREDENTIALS_KEY, KIMI_CODE_CREDENTIALS_KEY),
            (CREDENTIALS_FILE_KEY, CREDENTIALS_FILE_KEY),
            (KIMI_DEVICE_ID_KEY, KIMI_DEVICE_ID_KEY),
            (KIMI_REGION_KEY, KIMI_REGION_KEY),
        ] {
            if let Some(raw) = payload.files.get(file_key) {
                let path = kimi_dir.join(file_name);
                if file_key == KIMI_CODE_CREDENTIALS_KEY {
                    ensure_private_dir(path.parent().context("credentials file has no parent")?)?;
                }
                write_snapshot_file(&path, raw, true)?;
            }
        }

        let live_cfg = Self::resolve_live_dir(user_home).join("config.toml");
        let base_toml = if live_cfg.exists() {
            fs::read_to_string(&live_cfg).ok()
        } else {
            None
        };
        if base_toml.is_some()
            || payload.files.contains_key(CONFIG_FILE_KEY)
            || payload.api_key.is_some()
            || payload.model.is_some()
        {
            let merged = Self::merge_config_toml(base_toml.as_deref(), payload)?;
            atomic_write_file(&kimi_dir.join("config.toml"), merged.as_bytes(), true)?;
        }

        // Shallow isolation (I-062): share the host's non-secret session
        // artifacts so an isolated instance can resume host sessions. Heal a
        // leftover empty `sessions/` stub first, or `symlink_if_target_exists`
        // would keep the real (empty) directory in place.
        let live_dir = Self::resolve_live_dir(user_home);
        if live_dir != kimi_dir {
            if live_dir.join("sessions").exists() {
                remove_empty_kimi_sessions_stub(&kimi_dir.join("sessions"))?;
            }
            for item in KIMI_SHARED_NON_SECRET_ITEMS {
                super::symlink_if_target_exists(&live_dir.join(item), &kimi_dir.join(item))?;
            }
        }

        let mut env = HashMap::new();
        let dir_str = kimi_dir.display().to_string();
        env.insert("KIMI_SHARE_DIR".to_string(), dir_str.clone());
        env.insert("KIMI_CODE_HOME".to_string(), dir_str);
        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let trimmed = api_key.trim().to_string();
            env.insert("KIMI_API_KEY".to_string(), trimmed.clone());
            env.insert("MOONSHOT_API_KEY".to_string(), trimmed);
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let dir = Self::resolve_live_dir(user_home);
        let config_path = dir.join("config.toml");
        let mut parts = Vec::new();

        // New/old credential keys are equally valid; non-empty
        // access_token/refresh_token means the live login is usable.
        for (file_key, label) in [
            (KIMI_CODE_CREDENTIALS_KEY, "credentials/kimi-code.json"),
            (CREDENTIALS_FILE_KEY, "credentials.json"),
        ] {
            let path = dir.join(file_key);
            let valid = fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|val| {
                    ["access_token", "refresh_token", "token"]
                        .iter()
                        .any(|k| {
                            val.get(*k)
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.trim().is_empty())
                        })
                });
            if valid {
                parts.push(label.to_string());
                break;
            }
        }
        if let Ok(text) = fs::read_to_string(dir.join(KIMI_DEVICE_ID_KEY)) {
            if !text.trim().is_empty() {
                parts.push("device_id".to_string());
            }
        }
        if let Ok(text) = fs::read_to_string(dir.join(KIMI_REGION_KEY)) {
            if !text.trim().is_empty() {
                parts.push(format!("region={}", text.trim()));
            }
        }
        if let Ok(toml_str) = fs::read_to_string(&config_path) {
            if let Ok(doc) = toml_str.parse::<DocumentMut>() {
                if let Some(m) = doc.get("default_model").and_then(|v| v.as_str()) {
                    parts.push(m.to_string());
                }
                if let Some(providers) = doc.get("providers").and_then(|v| v.as_table()) {
                    if !providers.is_empty() {
                        parts.push(format!("{} providers", providers.len()));
                    }
                }
            }
        }

        if parts.is_empty() {
            (false, "未检测到默认鉴权".to_string())
        } else {
            (true, parts.join(" · "))
        }
    }

    fn check_payload(&self, payload: &SecretPayload) -> ProfileCheckResult {
        let checked_at = now_iso();
        let mut details = Self::seed_check_details(payload);

        // D-017：具体账号目录恒优先只读检查绑定 account_dir 活凭据（零网络）。
        // 宿主默认哨兵在本签名下无面板 user_home 可解析（绝不猜进程真实
        // HOME），由 `check_payload_with_home` 在持有 state 的调用层接线。
        if let Some(dir) = Self::bound_account_dir(payload, None) {
            return Self::check_account_dir_creds(&dir, details, checked_at);
        }

        for (creds_key, creds_label) in [
            (KIMI_CODE_CREDENTIALS_KEY, "credentials/kimi-code.json"),
            (CREDENTIALS_FILE_KEY, "credentials.json"),
        ] {
            let Some(creds_raw) = payload.files.get(creds_key) else {
                continue;
            };
            match decode_snapshot_bytes(creds_raw)
                .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(Into::into))
            {
                Ok(val) => {
                    let has_tok = ["access_token", "refresh_token", "token"]
                        .iter()
                        .any(|k| {
                            val.get(*k)
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.trim().is_empty())
                        });
                    if has_tok {
                        details.insert("authType".to_string(), "Kimi Credentials".to_string());
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: format!("Kimi {creds_label} 凭证完整"),
                            details,
                            checked_at,
                        };
                    }
                }
                Err(e) => {
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: format!("Kimi {creds_label} 解析失败: {e}"),
                        details,
                        checked_at,
                    };
                }
            }
        }

        if let Some(api_key) = payload.api_key.as_deref() {
            details.insert("authType".to_string(), "API Key".to_string());
            if let Err(e) = validate_api_key_basic(api_key) {
                return ProfileCheckResult {
                    ok: false,
                    status: "error".to_string(),
                    message: e.to_string(),
                    details,
                    checked_at,
                };
            }
            details.insert("maskedKey".to_string(), mask_secret(api_key));
            return ProfileCheckResult {
                ok: true,
                status: "valid".to_string(),
                message: "Kimi API Key 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        if let Some(toml_str) = payload.files.get(CONFIG_FILE_KEY) {
            if toml_str.parse::<DocumentMut>().is_ok() {
                details.insert("authType".to_string(), "Config Snapshot".to_string());
                return ProfileCheckResult {
                    ok: true,
                    status: "valid".to_string(),
                    message: "Kimi config.toml 快照完整".to_string(),
                    details,
                    checked_at,
                };
            }
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 Kimi API Key 或凭证文件".to_string(),
            details,
            checked_at,
        }
    }

    /// I-049: pure-config write to the live Kimi dir's `config.toml`
    /// (`default_model` + existing `[models."<alias>"]` `default_effort`).
    /// Credential files are never touched; Kimi CLI has no `--effort` flag,
    /// so this config write is the only effort channel.
    fn apply_runtime_settings_only(
        &self,
        user_home: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<Vec<PathBuf>> {
        let dir = Self::resolve_live_dir(user_home);
        Ok(apply_kimi_runtime_settings_with_ctx(&dir, settings, ctx)?
            .into_iter()
            .collect())
    }

    /// I-049: same pure-config write inside an already-prepared isolated
    /// instance dir (`prepare_isolated_dir` lays out `<instance_dir>/kimi`).
    fn apply_runtime_settings_to_isolated_dir(
        &self,
        instance_dir: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<()> {
        apply_kimi_runtime_settings_with_ctx(&instance_dir.join("kimi"), settings, ctx)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn file_stamp(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
        let bytes = fs::read(path).unwrap_or_default();
        let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
        (bytes, mtime)
    }

    #[test]
    fn kimi_apply_merges_toml_and_supports_kimi_code_fallback() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let kimi_code_dir = home.join(".kimi-code");
        fs::create_dir_all(&kimi_code_dir).unwrap();
        fs::write(kimi_code_dir.join("config.toml"), "yolo = true\n").unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-kimi-123456".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k2-thinking".into()),
            extra_env: HashMap::new(),
            files: HashMap::new(),
            ..Default::default()
        };

        let provider = KimiProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        let after = fs::read_to_string(kimi_code_dir.join("config.toml")).unwrap();
        assert!(after.contains("yolo = true"));
        assert!(after.contains("default_model = \"kimi-k2-thinking\""));
        assert!(after.contains("[providers.agent_panel]"));
        assert!(after.contains("type = \"kimi\""));

        let inst_dir = tmp.path().join("inst-kimi");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("KIMI_SHARE_DIR").map(String::as_str),
            Some(inst_dir.join("kimi").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("KIMI_CODE_HOME").map(String::as_str),
            Some(inst_dir.join("kimi").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("KIMI_API_KEY").map(String::as_str),
            Some("sk-kimi-123456")
        );
        assert_eq!(
            env.get("MOONSHOT_API_KEY").map(String::as_str),
            Some("sk-kimi-123456")
        );
    }

    #[test]
    fn kimi_provider_options_custom_id_and_type() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");

        let mut provider_options = HashMap::new();
        provider_options.insert("kimiProviderId".into(), "kimi_coding".into());
        provider_options.insert("kimiProviderType".into(), "anthropic".into());

        let payload = SecretPayload {
            api_key: Some("sk-kimi-coding-999".into()),
            base_url: Some("https://api.kimi.com/coding".into()),
            model: Some("kimi-for-coding".into()),
            provider_options,
            ..Default::default()
        };

        let provider = KimiProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let toml_after = fs::read_to_string(home.join(".kimi/config.toml")).unwrap();
        let doc = toml_after.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["default_model"].as_str(), Some("kimi-for-coding"));
        let p_tbl = doc["providers"]["kimi_coding"].as_table().unwrap();
        assert_eq!(p_tbl["type"].as_str(), Some("anthropic"));
        assert_eq!(p_tbl["base_url"].as_str(), Some("https://api.kimi.com/coding"));
        assert_eq!(p_tbl["api_key"].as_str(), Some("sk-kimi-coding-999"));
        let m_tbl = doc["models"]["kimi-for-coding"].as_table().unwrap();
        assert_eq!(m_tbl["provider"].as_str(), Some("kimi_coding"));
    }

    #[test]
    fn kimi_model_configs_accumulate_named_entries() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let kimi_dir = home.join(".kimi");
        fs::create_dir_all(&kimi_dir).unwrap();
        fs::write(
            kimi_dir.join("config.toml"),
            "yolo = true\n\n[providers.builtin]\ntype = \"kimi\"\nbase_url = \"https://api.moonshot.cn/v1\"\n",
        )
        .unwrap();

        let model_configs = serde_json::json!([
            {
                "id": "kimi-k3",
                "displayName": "Kimi K3",
                "maxContextSize": 262144,
                "capabilities": ["thinking"],
                "supportEfforts": true,
                "defaultEffort": "high"
            },
            {"id": "kimi-k3.1-pro"}
        ])
        .to_string();

        let mut provider_options = HashMap::new();
        provider_options.insert("kimiProviderId".into(), "moonshot_payg".into());
        provider_options.insert("kimiModelConfigs".into(), model_configs);

        let payload = SecretPayload {
            api_key: Some("sk-moonshot-321".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k3".into()),
            provider_options,
            ..Default::default()
        };

        let provider = KimiProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        let toml_after = fs::read_to_string(kimi_dir.join("config.toml")).unwrap();
        let doc = toml_after.parse::<DocumentMut>().unwrap();

        // Unrelated pre-existing keys/providers accumulate untouched.
        assert_eq!(doc["yolo"].as_bool(), Some(true));
        assert!(doc["providers"]["builtin"].is_table());

        // Legacy single-model entry still written for the default model.
        let legacy = doc["models"]["kimi-k3"].as_table().unwrap();
        assert_eq!(legacy["provider"].as_str(), Some("moonshot_payg"));

        // Named entries: [models."moonshot_payg/kimi-k3"] etc.
        let named = doc["models"]["moonshot_payg/kimi-k3"].as_table().unwrap();
        assert_eq!(named["provider"].as_str(), Some("moonshot_payg"));
        assert_eq!(named["model"].as_str(), Some("kimi-k3"));
        assert_eq!(named["display_name"].as_str(), Some("Kimi K3"));
        assert_eq!(named["max_context_size"].as_integer(), Some(262144));
        assert_eq!(named["capabilities"][0].as_str(), Some("thinking"));
        // supportEfforts 旧 bool `true` 语义归一化为字符串数组 [low, high, max]。
        let efforts: Vec<&str> = named["support_efforts"]
            .as_array()
            .expect("support_efforts must be written as a TOML array")
            .iter()
            .map(|v| v.as_str().expect("effort entries must be strings"))
            .collect();
        assert_eq!(efforts, vec!["low", "high", "max"]);
        assert_eq!(named["default_effort"].as_str(), Some("high"));

        let named2 = doc["models"]["moonshot_payg/kimi-k3.1-pro"].as_table().unwrap();
        assert_eq!(named2["provider"].as_str(), Some("moonshot_payg"));
        assert_eq!(named2["display_name"].as_str(), Some("kimi-k3.1-pro"));
        assert!(named2.get("max_context_size").is_none());
        assert!(named2.get("support_efforts").is_none());
    }

    #[test]
    fn kimi_dir_precedence_both_dirs_prefers_kimi() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".kimi")).unwrap();
        fs::create_dir_all(home.join(".kimi-code")).unwrap();
        fs::write(home.join(".kimi-code/config.toml"), "stale = true\n").unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-kimi-precedence-1".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k2".into()),
            ..Default::default()
        };
        KimiProvider.apply_to_default(&home, &payload).unwrap();

        // .kimi-code is only used when .kimi does not exist.
        assert!(home.join(".kimi/config.toml").exists());
        let stale = fs::read_to_string(home.join(".kimi-code/config.toml")).unwrap();
        assert_eq!(stale, "stale = true\n");
    }

    /// Kimi Code CLI v2 complete loop: capture
    /// `credentials/kimi-code.json` + `device_id` + `region` + `config.toml`,
    /// then restore them via `apply_to_default` and `prepare_isolated_dir`,
    /// and verify detect/check accept the v2 credential key.
    #[test]
    fn kimi_v2_credentials_device_region_full_loop() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = home.join(".kimi-code");
        fs::create_dir_all(dir.join("credentials")).unwrap();
        fs::write(
            dir.join("credentials/kimi-code.json"),
            r#"{"access_token":"kimi-v2-access","refresh_token":"kimi-v2-refresh","expires_at":4102444800,"scope":"coding","token_type":"Bearer","expires_in":3600}"#,
        )
        .unwrap();
        fs::write(dir.join("device_id"), "0f5d2c9e-1111-4aaa-8bbb-222233334444\n").unwrap();
        fs::write(dir.join("region"), "cn-beijing\n").unwrap();
        fs::write(
            dir.join("config.toml"),
            "default_model = \"kimi-code/kimi-for-coding\"\n\n[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\n",
        )
        .unwrap();

        let provider = KimiProvider;
        let (payload, hint) = provider.capture_live(&home).unwrap();
        assert!(payload.files.contains_key(KIMI_CODE_CREDENTIALS_KEY));
        assert!(payload.files.contains_key(KIMI_DEVICE_ID_KEY));
        assert!(payload.files.contains_key(KIMI_REGION_KEY));
        assert!(payload.files.contains_key(CONFIG_FILE_KEY));
        assert!(hint.contains("Kimi Code OAuth"));
        assert!(hint.contains("cn-beijing"));
        // Zero email in v2 credentials: no personal identifier may leak into hints.
        assert_eq!(payload.files.get(KIMI_DEVICE_ID_KEY).unwrap(), "0f5d2c9e-1111-4aaa-8bbb-222233334444\n");

        // detect + check accept the v2 credential key (non-empty tokens).
        let (detected, summary) = provider.detect_live_summary(&home);
        assert!(detected);
        assert!(summary.contains("credentials/kimi-code.json"));
        assert!(summary.contains("device_id"));
        assert!(summary.contains("region=cn-beijing"));
        let check = provider.check_payload(&payload);
        assert!(check.ok, "v2 check must pass: {}", check.message);
        assert!(check.message.contains("credentials/kimi-code.json"));

        // Restore into a fresh home: resolve_live_dir defaults to `.kimi`
        // (no `.kimi-code` present), v2 file lands under credentials/ with
        // 0600 file perms and a 0700 credentials dir.
        let restored_home = tmp.path().join("restored");
        let touched = provider.apply_to_default(&restored_home, &payload).unwrap();
        let creds_path = restored_home.join(".kimi/credentials/kimi-code.json");
        assert!(touched.contains(&creds_path));
        assert_eq!(fs::read_to_string(&creds_path).unwrap().contains("kimi-v2-access"), true);
        assert_eq!(fs::read_to_string(restored_home.join(".kimi/device_id")).unwrap(), "0f5d2c9e-1111-4aaa-8bbb-222233334444\n");
        assert_eq!(fs::read_to_string(restored_home.join(".kimi/region")).unwrap(), "cn-beijing\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(restored_home.join(".kimi/credentials")).unwrap().permissions().mode();
            assert_eq!(dir_mode & 0o777, 0o700, "credentials dir must be 0700");
            let file_mode = fs::metadata(&creds_path).unwrap().permissions().mode();
            assert_eq!(file_mode & 0o777, 0o600);
        }

        // Isolated instance dir gets the same files plus env wiring.
        let inst_dir = tmp.path().join("inst");
        let env = provider.prepare_isolated_dir(&inst_dir, &home, &payload).unwrap();
        assert!(inst_dir.join("kimi/credentials/kimi-code.json").exists());
        assert!(inst_dir.join("kimi/device_id").exists());
        assert!(inst_dir.join("kimi/region").exists());
        assert!(env.contains_key("KIMI_CODE_HOME"));
    }

    /// Legacy flat `credentials.json` (with email) keeps working: capture
    /// stores it under the legacy key and the hint prefers the email.
    #[test]
    fn kimi_capture_falls_back_to_legacy_credentials_json() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = home.join(".kimi");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("credentials.json"),
            r#"{"access_token":"legacy-access","refresh_token":"legacy-refresh","email":"user@example.com"}"#,
        )
        .unwrap();

        let provider = KimiProvider;
        let (payload, hint) = provider.capture_live(&home).unwrap();
        assert!(payload.files.contains_key(CREDENTIALS_FILE_KEY));
        assert!(!payload.files.contains_key(KIMI_CODE_CREDENTIALS_KEY));
        assert_eq!(hint, "user@example.com");
        let check = provider.check_payload(&payload);
        assert!(check.ok);
        assert!(check.message.contains("credentials.json"));
    }

    /// supportEfforts JSON compat: string array verbatim (incl. explicit
    /// empty), legacy bool true/false mapped to the canonical level set / none.
    #[test]
    fn kimi_support_efforts_parses_array_and_legacy_bool() {
        assert_eq!(
            parse_support_efforts(Some(&serde_json::json!(["low", "high"]))),
            Some(vec!["low".to_string(), "high".to_string()])
        );
        assert_eq!(parse_support_efforts(Some(&serde_json::json!([]))), Some(Vec::new()));
        assert_eq!(
            parse_support_efforts(Some(&serde_json::json!(true))),
            Some(vec!["low".to_string(), "high".to_string(), "max".to_string()])
        );
        assert_eq!(parse_support_efforts(Some(&serde_json::json!(false))), Some(Vec::new()));
        assert_eq!(parse_support_efforts(None), None);
        assert_eq!(parse_support_efforts(Some(&serde_json::json!("low"))), None);

        // Explicit empty array round-trips to an empty TOML array.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let mut provider_options = HashMap::new();
        provider_options.insert(
            "kimiModelConfigs".into(),
            serde_json::json!([{"id": "kimi-fast", "supportEfforts": []}]).to_string(),
        );
        let payload = SecretPayload {
            api_key: Some("sk-efforts-compat-1".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-fast".into()),
            provider_options,
            ..Default::default()
        };
        KimiProvider.apply_to_default(&home, &payload).unwrap();
        let doc = fs::read_to_string(home.join(".kimi/config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let named = doc["models"]["agent_panel/kimi-fast"].as_table().unwrap();
        let efforts = named["support_efforts"].as_array().unwrap();
        assert!(efforts.is_empty(), "explicit empty support_efforts must stay []");
    }

    /// I-049 red line: `apply_runtime_settings_only` only ever rewrites
    /// `config.toml` (`default_model` + existing `[models]` `default_effort`);
    /// `credentials/kimi-code.json` / `device_id` / `region` stay byte-and-mtime
    /// identical, `[providers.*]` and unrelated keys survive, unknown models
    /// never gain a `[models]` table, and the read-only echo round-trips.
    #[test]
    fn kimi_apply_runtime_settings_only_writes_config_and_never_touches_credentials() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = home.join(".kimi-code");
        fs::create_dir_all(dir.join("credentials")).unwrap();
        let creds_bytes =
            br#"{"access_token":"kimi-rt-access","refresh_token":"kimi-rt-refresh","email":"keep@example.com"}"#;
        fs::write(dir.join("credentials/kimi-code.json"), creds_bytes).unwrap();
        fs::write(dir.join("device_id"), "rt-device-1\n").unwrap();
        fs::write(dir.join("region"), "cn-beijing\n").unwrap();
        fs::write(
            dir.join("config.toml"),
            "yolo = true\n\ndefault_model = \"kimi-code/k3\"\n\n[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\n\n[models.\"kimi-code/k3\"]\nprovider = \"managed:kimi-code\"\nmodel = \"k3\"\ndisplay_name = \"K3\"\nsupport_efforts = [\"low\", \"high\", \"max\"]\ndefault_effort = \"high\"\n\n[models.\"kimi-code/fast\"]\nprovider = \"managed:kimi-code\"\nmodel = \"fast\"\ndisplay_name = \"Fast\"\n",
        )
        .unwrap();

        let stamp = |p: &Path| {
            let bytes = fs::read(p).unwrap();
            let mtime = fs::metadata(p).and_then(|m| m.modified()).unwrap();
            (bytes, mtime)
        };
        let creds_before = stamp(&dir.join("credentials/kimi-code.json"));

        let mut model_thinking_levels = HashMap::new();
        model_thinking_levels.insert("kimi-code/fast".to_string(), "low".to_string());
        // Unknown model: must be skipped entirely (no new [models] table).
        model_thinking_levels.insert("kimi-code/ghost".to_string(), "max".to_string());
        let settings = ProfileRuntimeSettings {
            default_model: Some("kimi-code/k3".into()),
            default_thinking_level: Some("max".into()),
            model_thinking_levels,
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let touched = KimiProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![dir.join("config.toml")]);

        // Credentials/identity files byte-identical (mtime included).
        assert_eq!(stamp(&dir.join("credentials/kimi-code.json")), creds_before);
        assert_eq!(fs::read_to_string(dir.join("device_id")).unwrap(), "rt-device-1\n");
        assert_eq!(fs::read_to_string(dir.join("region")).unwrap(), "cn-beijing\n");

        // config.toml: pure additions/edits, everything else preserved.
        let doc = fs::read_to_string(dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["default_model"].as_str(), Some("kimi-code/k3"));
        assert_eq!(doc["yolo"].as_bool(), Some(true));
        let providers = doc["providers"]["managed:kimi-code"].as_table().unwrap();
        assert_eq!(providers["type"].as_str(), Some("kimi"));
        assert_eq!(providers["base_url"].as_str(), Some("https://api.kimi.com/coding/v1"));
        let k3 = doc["models"]["kimi-code/k3"].as_table().unwrap();
        assert_eq!(k3["default_effort"].as_str(), Some("max"));
        assert_eq!(k3["support_efforts"].as_array().unwrap().len(), 3);
        let fast = doc["models"]["kimi-code/fast"].as_table().unwrap();
        assert_eq!(fast["default_effort"].as_str(), Some("low"));
        assert!(fast.get("support_efforts").is_none());
        assert!(doc["models"]
            .as_table()
            .unwrap()
            .get("kimi-code/ghost")
            .is_none(),
            "unknown model must not gain a [models] table");

        // Read-only echo round-trips what was written.
        let echoed = read_runtime_settings_from_kimi_dir(&dir);
        assert_eq!(echoed.default_model.as_deref(), Some("kimi-code/k3"));
        assert_eq!(echoed.default_thinking_level.as_deref(), Some("max"));
        assert_eq!(
            echoed.model_thinking_levels.get("kimi-code/k3").map(String::as_str),
            Some("max")
        );
        assert_eq!(
            echoed.model_thinking_levels.get("kimi-code/fast").map(String::as_str),
            Some("low")
        );
    }

    /// I-049: the isolated-instance variant writes only the instance's own
    /// `kimi/config.toml`; the host live dir and the instance credentials
    /// stay untouched.
    #[test]
    fn kimi_apply_runtime_settings_to_isolated_dir_writes_instance_config_only() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let live = home.join(".kimi");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("config.toml"), "default_model = \"kimi-k2\"\n").unwrap();
        fs::write(
            live.join("credentials.json"),
            r#"{"access_token":"legacy-access"}"#,
        )
        .unwrap();

        let provider = KimiProvider;
        let mut files = HashMap::new();
        files.insert(
            CREDENTIALS_FILE_KEY.to_string(),
            encode_snapshot_bytes(br#"{"access_token":"legacy-access"}"#),
        );
        let payload = SecretPayload {
            api_key: Some("sk-kimi-iso-1".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k2".into()),
            files,
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert!(env.contains_key("KIMI_CODE_HOME"));
        let creds_before = fs::read(inst_dir.join("kimi/credentials.json")).unwrap();

        let settings = ProfileRuntimeSettings {
            default_model: Some("kimi-k2".into()),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        provider
            .apply_runtime_settings_to_isolated_dir(&inst_dir, &settings, &ctx)
            .unwrap();
        let doc = fs::read_to_string(inst_dir.join("kimi/config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["default_model"].as_str(), Some("kimi-k2"));
        // prepare_isolated_dir's provider merge survives the runtime write.
        assert!(doc["providers"]["agent_panel"].is_table());
        assert_eq!(fs::read(inst_dir.join("kimi/credentials.json")).unwrap(), creds_before);
        assert!(!inst_dir.join("kimi/device_id").exists());
        // Host live dir untouched by the isolated-dir apply.
        assert_eq!(
            fs::read_to_string(live.join("config.toml")).unwrap(),
            "default_model = \"kimi-k2\"\n"
        );
    }

    /// I-062: prepare_isolated_dir symlinks every host non-secret session
    /// artifact into the isolated `kimi/` dir (so `kimi --auto --session <id>`
    /// can resume host sessions) while credentials/identity/config stay real
    /// local files and oauth/cache/logs/telemetry/updates/bin are never linked.
    #[test]
    fn kimi_prepare_isolated_dir_symlinks_shared_items_and_keeps_secrets_local() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let live = home.join(".kimi-code");
        fs::create_dir_all(live.join("sessions")).unwrap();
        fs::write(live.join("sessions/session-host.jsonl"), b"host session\n").unwrap();
        fs::write(live.join("session_index.jsonl"), b"idx\n").unwrap();
        for dir_item in ["locks", "file-history", "user-history", "workspace-trust"] {
            fs::create_dir_all(live.join(dir_item)).unwrap();
        }
        fs::write(live.join("projects.json"), b"{}\n").unwrap();
        fs::write(live.join("tui.toml"), b"[ui]\nfoo = 1\n").unwrap();
        // Secret / per-account host artifacts that must never be linked.
        fs::create_dir_all(live.join("credentials")).unwrap();
        fs::create_dir_all(live.join("oauth")).unwrap();
        for dir_item in ["cache", "logs", "telemetry", "updates", "bin"] {
            fs::create_dir_all(live.join(dir_item)).unwrap();
        }

        let mut files = HashMap::new();
        files.insert(
            KIMI_CODE_CREDENTIALS_KEY.to_string(),
            encode_snapshot_bytes(br#"{"access_token":"iso-access"}"#),
        );
        files.insert(
            CREDENTIALS_FILE_KEY.to_string(),
            encode_snapshot_bytes(br#"{"access_token":"iso-legacy"}"#),
        );
        files.insert(
            KIMI_DEVICE_ID_KEY.to_string(),
            encode_snapshot_bytes(b"iso-device\n"),
        );
        files.insert(KIMI_REGION_KEY.to_string(), encode_snapshot_bytes(b"cn-beijing\n"));
        let payload = SecretPayload {
            api_key: Some("sk-kimi-iso-share-1".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k2".into()),
            files,
            ..Default::default()
        };

        let inst_dir = tmp.path().join("inst");
        let env = KimiProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert!(env.contains_key("KIMI_CODE_HOME"));

        let kimi_dir = inst_dir.join("kimi");
        // All 8 whitelist entries are symlinks pointing at the host live dir.
        for item in KIMI_SHARED_NON_SECRET_ITEMS {
            let dst = kimi_dir.join(item);
            let meta = fs::symlink_metadata(&dst).unwrap();
            assert!(meta.file_type().is_symlink(), "{item} must be a symlink");
            assert_eq!(fs::read_link(&dst).unwrap(), live.join(item));
        }
        // Host session data is readable through the shared links.
        assert_eq!(
            fs::read(kimi_dir.join("sessions/session-host.jsonl")).unwrap(),
            b"host session\n"
        );
        assert_eq!(fs::read(kimi_dir.join("session_index.jsonl")).unwrap(), b"idx\n");

        // Secrets are real files (never symlinks) inside the isolated dir.
        for real_file in [
            "credentials/kimi-code.json",
            "credentials.json",
            "device_id",
            "region",
            "config.toml",
        ] {
            let meta = fs::symlink_metadata(kimi_dir.join(real_file)).unwrap();
            assert!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "{real_file} must be a real isolated file"
            );
        }
        // Other host-side state is simply absent from the isolated dir.
        for absent in ["oauth", "cache", "logs", "telemetry", "updates", "bin"] {
            assert!(!kimi_dir.join(absent).exists(), "{absent} must not be linked");
        }
    }

    /// I-062 self-heal: a leftover empty real `sessions/` dir holding only
    /// dot-prefixed cache entries (from a historical cleanup failure) is
    /// removed and replaced by the host `sessions` symlink.
    #[test]
    fn kimi_prepare_isolated_dir_heals_empty_sessions_stub() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let live = home.join(".kimi-code");
        fs::create_dir_all(live.join("sessions")).unwrap();
        fs::write(live.join("sessions/session-live.jsonl"), b"live\n").unwrap();

        let mut files = HashMap::new();
        files.insert(
            KIMI_DEVICE_ID_KEY.to_string(),
            encode_snapshot_bytes(b"stub-device\n"),
        );
        let payload = SecretPayload {
            api_key: Some("sk-kimi-stub-heal-1".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k2".into()),
            files,
            ..Default::default()
        };

        let inst_dir = tmp.path().join("inst");
        let kimi_dir = inst_dir.join("kimi");
        // Simulate the historical failure: a real sessions dir that only
        // holds the dot-prefixed cache blocks the host symlink.
        fs::create_dir_all(kimi_dir.join("sessions/.index-cache")).unwrap();
        fs::write(kimi_dir.join("sessions/.index-cache/chunk-0.bin"), b"cache\n").unwrap();

        KimiProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        let dst_meta = fs::symlink_metadata(kimi_dir.join("sessions")).unwrap();
        assert!(
            dst_meta.file_type().is_symlink(),
            "empty sessions stub must be healed into a host symlink"
        );
        assert_eq!(
            fs::read_link(kimi_dir.join("sessions")).unwrap(),
            live.join("sessions")
        );
        assert_eq!(
            fs::read(kimi_dir.join("sessions/session-live.jsonl")).unwrap(),
            b"live\n"
        );
    }

    /// I-062 red line: a real isolated `sessions/` dir holding actual session
    /// data (any non-dot entry, e.g. `wd_*`) is never deleted nor replaced by
    /// a symlink — the host sessions are not merged into the kept real dir.
    #[test]
    fn kimi_prepare_isolated_dir_keeps_real_sessions_data_unlinked() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let live = home.join(".kimi-code");
        fs::create_dir_all(live.join("sessions")).unwrap();
        fs::write(live.join("sessions/session-live.jsonl"), b"live\n").unwrap();

        let payload = SecretPayload {
            api_key: Some("kimi-test-key-1".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k2".into()),
            ..Default::default()
        };

        let inst_dir = tmp.path().join("inst");
        let kimi_dir = inst_dir.join("kimi");
        fs::create_dir_all(kimi_dir.join("sessions/wd_real")).unwrap();
        fs::write(
            kimi_dir.join("sessions/wd_real/session-abc.jsonl"),
            b"real data\n",
        )
        .unwrap();

        KimiProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        let dst_meta = fs::symlink_metadata(kimi_dir.join("sessions")).unwrap();
        assert!(
            dst_meta.is_dir() && !dst_meta.file_type().is_symlink(),
            "real sessions data must never be deleted or replaced by a symlink"
        );
        assert_eq!(
            fs::read(kimi_dir.join("sessions/wd_real/session-abc.jsonl")).unwrap(),
            b"real data\n"
        );
        assert!(!kimi_dir.join("sessions/session-live.jsonl").exists());
    }
    /// D-017 S3：零拷贝卡 prepare_isolated_dir 只回 KIMI_CODE_HOME/BYPASS 目录
    /// 环境、绝不拷凭据进 instances/，并确保固定账号目录骨架。
    #[test]
    fn kimi_zero_copy_prepare_returns_account_dir_env_without_copying_secrets() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let kimi_dir = home.join(".kimi-code");
        fs::create_dir_all(kimi_dir.join("credentials")).unwrap();
        fs::write(
            kimi_dir.join("credentials/kimi-code.json"),
            r#"{"access_token":"secret-access","refresh_token":"rt"}"#,
        )
        .unwrap();
        let account_dir = tmp.path().join("accounts").join("kimi-sub");

        let payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst");
        let env = KimiProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        assert_eq!(
            env.get("KIMI_CODE_HOME").map(String::as_str),
            Some(account_dir.to_str().unwrap()),
        );
        assert_eq!(env.get("KIMI_SHIM_BYPASS").map(String::as_str), Some("1"));
        assert!(account_dir.is_dir(), "固定账号目录骨架必须已确保");
        // 零拷贝红线：instances/ 内绝不能有任何凭据拷贝。
        assert!(!inst_dir.join("kimi").join("credentials").exists());
    }

    /// D-017 S3：check_payload 只读检查账号目录活凭据（零网络）；缺失时给出
    /// 「待原生 CLI 登录」引导。
    #[test]
    fn kimi_zero_copy_check_reads_account_dir_credentials_readonly() {
        let tmp = tempdir().unwrap();
        let account_dir = tmp.path().join("kimi-sub");
        fs::create_dir_all(account_dir.join("credentials")).unwrap();
        let payload_with = || SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };

        let pending = KimiProvider.check_payload(&payload_with());
        assert!(!pending.ok);
        assert!(
            pending.message.contains("账号目录未配置"),
            "{}",
            pending.message
        );

        fs::write(
            account_dir.join("credentials/kimi-code.json"),
            r#"{"access_token":"tok","refresh_token":"rt"}"#,
        )
        .unwrap();
        let ok = KimiProvider.check_payload(&payload_with());
        assert!(ok.ok);
        assert_eq!(ok.status, "valid");
        assert_eq!(
            ok.details.get("accountDir").map(String::as_str),
            Some(account_dir.to_str().unwrap())
        );
    }
    /// S3 返工项 2：宿主默认哨兵卡 check_payload_with_home 沿面板 user_home
    /// 权威解析宿主布局（仅 `~/.kimi-code` 存在时回退该目录；绝不猜进程
    /// HOME）。
    #[test]
    fn kimi_check_with_home_resolves_host_default_sentinel() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let sentinel_payload = || SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL.to_string(),
            )]),
            ..Default::default()
        };

        let pending = KimiProvider.check_payload_with_home(&sentinel_payload(), &home);
        assert!(!pending.ok);
        assert!(
            pending.message.contains("账号目录未配置"),
            "{}",
            pending.message
        );

        fs::create_dir_all(home.join(".kimi-code").join("credentials")).unwrap();
        fs::write(
            home.join(".kimi-code").join("credentials/kimi-code.json"),
            r#"{"access_token":"tok"}"#,
        )
        .unwrap();
        let ok = KimiProvider.check_payload_with_home(&sentinel_payload(), &home);
        assert!(ok.ok);
        assert_eq!(ok.status, "valid");
        assert_eq!(
            ok.details.get("accountDir").map(String::as_str),
            Some(home.join(".kimi-code").to_str().unwrap())
        );
    }

    /// S3 返工项 1：`<data_dir>/accounts/kimi/account-*` 层级反推真实
    /// data_dir —— CLI 自定义 `--data-dir` 时热更清单依然生效（agent 名必须
    /// 参与层级匹配）。
    #[test]
    fn kimi_zero_copy_prepare_reads_hot_manifest_from_panel_account_dir_layout() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("custom-data");
        let account_dir = data.join("accounts").join("kimi").join("account-abcd1234");
        let mut m = crate::account_dirs::builtin_manifest(AgentKind::Kimi).unwrap();
        m.shared.push("custom-hot-dir".to_string());
        crate::account_dirs::save_manifest(&data, AgentKind::Kimi, &m).unwrap();
        fs::create_dir_all(home.join(".kimi-code").join("custom-hot-dir")).unwrap();

        let payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst");
        KimiProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert!(
            account_dir.join("custom-hot-dir").symlink_metadata().is_ok(),
            "自定义 data_dir 的热更清单必须生效"
        );
    }

    /// Stage-062 (I-099): the global `[thinking]` table is written with
    /// `enabled = true` + `effort` and mirrored onto the current effective
    /// default model's existing `[models]` entry; clearing removes only
    /// `effort` (`enabled` and the per-model mirror survive); the echo
    /// prefers `[thinking].effort` unless `enabled = false` (falling back to
    /// the per-model mirror); identical requests and empty settings never
    /// rewrite or create `config.toml`.
    #[test]
    fn kimi_apply_runtime_settings_thinking_table_write_clear_and_fallback_echo() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("acct");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("config.toml"),
            "default_model = \"kimi-code/k3\"\n\n[models.\"kimi-code/k3\"]\nprovider = \"managed:kimi-code\"\nmodel = \"k3\"\ndefault_effort = \"low\"\n",
        )
        .unwrap();

        // Write: `[thinking]` lands and the default model entry is synced.
        let written = apply_kimi_runtime_settings(
            &dir,
            &ProfileRuntimeSettings {
                default_thinking_level: Some("high".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(written.is_some(), "thinking write must land on disk");
        let doc = fs::read_to_string(dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let thinking = doc["thinking"].as_table().unwrap();
        assert_eq!(thinking["enabled"].as_bool(), Some(true));
        assert_eq!(thinking["effort"].as_str(), Some("high"));
        assert_eq!(
            doc["models"]["kimi-code/k3"]["default_effort"].as_str(),
            Some("high"),
            "current effective default model entry must be synced"
        );
        let echoed = read_runtime_settings_from_kimi_dir(&dir);
        assert_eq!(echoed.default_thinking_level.as_deref(), Some("high"));
        assert_eq!(
            echoed
                .model_thinking_levels
                .get("kimi-code/k3")
                .map(String::as_str),
            Some("high")
        );

        // Identical request again: byte-identical render, no rewrite.
        let mtime_before = fs::metadata(dir.join("config.toml"))
            .unwrap()
            .modified()
            .unwrap();
        let unchanged = apply_kimi_runtime_settings(
            &dir,
            &ProfileRuntimeSettings {
                default_thinking_level: Some("high".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(unchanged.is_none(), "identical settings must not rewrite");
        assert_eq!(
            fs::metadata(dir.join("config.toml"))
                .unwrap()
                .modified()
                .unwrap(),
            mtime_before,
            "identical settings must leave config.toml mtime untouched"
        );

        // Clear: only `effort` goes away; `enabled` and the models mirror
        // survive; echo falls back to the per-model mirror.
        let cleared =
            apply_kimi_runtime_settings(&dir, &ProfileRuntimeSettings::default()).unwrap();
        assert!(cleared.is_some(), "clearing must rewrite the config");
        let doc = fs::read_to_string(dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let thinking = doc["thinking"].as_table().unwrap();
        assert!(thinking.get("effort").is_none(), "effort must be removed");
        assert_eq!(thinking["enabled"].as_bool(), Some(true), "enabled must survive");
        assert_eq!(
            doc["models"]["kimi-code/k3"]["default_effort"].as_str(),
            Some("high"),
            "per-model mirror must survive the global clear"
        );
        let echoed = read_runtime_settings_from_kimi_dir(&dir);
        assert_eq!(echoed.default_thinking_level.as_deref(), Some("high"));

        // `enabled = false` mutes the global table: the echo falls back to
        // the per-model mirror instead of a level the CLI would ignore.
        fs::write(
            dir.join("config.toml"),
            "default_model = \"kimi-code/k3\"\n\n[thinking]\nenabled = false\neffort = \"bogus\"\n\n[models.\"kimi-code/k3\"]\ndefault_effort = \"low\"\n",
        )
        .unwrap();
        let echoed = read_runtime_settings_from_kimi_dir(&dir);
        assert_eq!(echoed.default_thinking_level.as_deref(), Some("low"));

        // Missing file + nothing to write: nothing is created.
        let empty_dir = tmp.path().join("empty");
        fs::create_dir_all(&empty_dir).unwrap();
        assert!(apply_kimi_runtime_settings(&empty_dir, &ProfileRuntimeSettings::default())
            .unwrap()
            .is_none());
        assert!(!empty_dir.join("config.toml").exists());
        // Missing file + something to write: config.toml is created.
        let created = apply_kimi_runtime_settings(
            &empty_dir,
            &ProfileRuntimeSettings {
                default_model: Some("kimi-code/k3".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(created, Some(empty_dir.join("config.toml")));
        assert!(empty_dir.join("config.toml").exists());
    }

    /// Stage-062 (I-099): pinning a Subagent model rewrites `[secondary_model]`
    /// to the v2 surface (`default_model` + `default_effort`), removing the
    /// legacy `models` subtable and the deprecated `model` / `force` keys
    /// (Kimi would report CONFIG_INVALID on a mixed table); unsetting the
    /// level clears only `default_effort`; unsetting the model removes the
    /// whole table. The deprecated `model` key still echoes as
    /// `subagent_model` so legacy configs round-trip in the panel.
    #[test]
    fn kimi_apply_runtime_settings_secondary_model_pin_conflicts_and_whole_table_clear() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("acct");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("config.toml"),
            "default_model = \"kimi-code/k3\"\n\n[secondary_model]\nmodel = \"kimi-code/k3\"\nforce = true\n\n[secondary_model.models]\n\"kimi-code/k3\" = { provider = \"managed:kimi-code\" }\n",
        )
        .unwrap();

        let written = apply_kimi_runtime_settings(
            &dir,
            &ProfileRuntimeSettings {
                subagent_model: Some("kimi-code/kimi-for-coding".into()),
                subagent_thinking_level: Some("low".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(written.is_some());
        let doc = fs::read_to_string(dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let secondary = doc["secondary_model"].as_table().unwrap();
        assert_eq!(
            secondary["default_model"].as_str(),
            Some("kimi-code/kimi-for-coding")
        );
        assert_eq!(secondary["default_effort"].as_str(), Some("low"));
        assert!(
            secondary.get("models").is_none(),
            "conflicting models subtable must be removed"
        );
        assert!(secondary.get("model").is_none(), "deprecated model key must go");
        assert!(secondary.get("force").is_none(), "deprecated force key must go");
        let echoed = read_runtime_settings_from_kimi_dir(&dir);
        assert_eq!(
            echoed.subagent_model.as_deref(),
            Some("kimi-code/kimi-for-coding")
        );
        assert_eq!(echoed.subagent_thinking_level.as_deref(), Some("low"));

        // Unset level only: `default_effort` removed, pin kept.
        apply_kimi_runtime_settings(
            &dir,
            &ProfileRuntimeSettings {
                subagent_model: Some("kimi-code/kimi-for-coding".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let doc = fs::read_to_string(dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let secondary = doc["secondary_model"].as_table().unwrap();
        assert!(secondary.get("default_effort").is_none());
        assert_eq!(
            secondary["default_model"].as_str(),
            Some("kimi-code/kimi-for-coding")
        );

        // One-click clear: the whole `[secondary_model]` table disappears
        // and the echo stops reporting a Subagent model.
        apply_kimi_runtime_settings(&dir, &ProfileRuntimeSettings::default()).unwrap();
        let doc = fs::read_to_string(dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert!(
            doc.get("secondary_model").is_none(),
            "whole table must be removed"
        );
        let echoed = read_runtime_settings_from_kimi_dir(&dir);
        assert!(echoed.subagent_model.is_none());
        assert!(echoed.subagent_thinking_level.is_none());

        // Deprecated `model` key still echoes for legacy configs.
        let legacy_dir = tmp.path().join("legacy");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join("config.toml"),
            "[secondary_model]\nmodel = \"legacy-model\"\n",
        )
        .unwrap();
        let echoed = read_runtime_settings_from_kimi_dir(&legacy_dir);
        assert_eq!(echoed.subagent_model.as_deref(), Some("legacy-model"));
    }

    /// Stage-062 (I-099) red line: the full write surface (default_model +
    /// global `[thinking]` + `[secondary_model]` pin + legacy per-model
    /// overrides) rewrites only `config.toml`; the credentials
    /// (`credentials/kimi-code.json`, `credentials.json`), `device_id`, and
    /// `region` stay byte- and mtime-identical, and `[providers.*]` /
    /// `[services.*]` tables survive untouched.
    #[test]
    fn kimi_apply_runtime_settings_full_surface_never_touches_credentials() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("acct");
        fs::create_dir_all(dir.join("credentials")).unwrap();
        fs::write(
            dir.join("credentials/kimi-code.json"),
            br#"{"access_token":"kimi-v2-access","refresh_token":"kimi-v2-refresh"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("credentials.json"),
            br#"{"access_token":"legacy-access","email":"keep@example.com"}"#,
        )
        .unwrap();
        fs::write(dir.join("device_id"), "device-full-1\n").unwrap();
        fs::write(dir.join("region"), "cn-beijing\n").unwrap();
        fs::write(
            dir.join("config.toml"),
            "default_model = \"kimi-code/k3\"\n\n[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\napi_key = \"sk-stays-put\"\n\n[services.kimi_code]\nendpoint = \"https://api.kimi.com\"\n\n[models.\"kimi-code/k3\"]\nprovider = \"managed:kimi-code\"\nmodel = \"k3\"\n",
        )
        .unwrap();

        let stamp = |p: &Path| {
            let bytes = fs::read(p).unwrap();
            let mtime = fs::metadata(p).and_then(|m| m.modified()).unwrap();
            (bytes, mtime)
        };
        let before = [
            stamp(&dir.join("credentials/kimi-code.json")),
            stamp(&dir.join("credentials.json")),
            stamp(&dir.join("device_id")),
            stamp(&dir.join("region")),
        ];

        let mut model_thinking_levels = HashMap::new();
        model_thinking_levels.insert("kimi-code/k3".to_string(), "low".to_string());
        let written = apply_kimi_runtime_settings(
            &dir,
            &ProfileRuntimeSettings {
                default_model: Some("kimi-code/k3".into()),
                default_thinking_level: Some("high".into()),
                subagent_model: Some("kimi-code/kimi-for-coding".into()),
                subagent_thinking_level: Some("max".into()),
                model_thinking_levels,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(written.is_some());

        // Credentials/identity files: bytes AND mtime identical (zero touch).
        let after = [
            stamp(&dir.join("credentials/kimi-code.json")),
            stamp(&dir.join("credentials.json")),
            stamp(&dir.join("device_id")),
            stamp(&dir.join("region")),
        ];
        assert_eq!(before, after);

        let doc = fs::read_to_string(dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(doc["default_model"].as_str(), Some("kimi-code/k3"));
        let providers = doc["providers"]["managed:kimi-code"].as_table().unwrap();
        assert_eq!(providers["api_key"].as_str(), Some("sk-stays-put"));
        assert_eq!(
            providers["base_url"].as_str(),
            Some("https://api.kimi.com/coding/v1")
        );
        let services = doc["services"]["kimi_code"].as_table().unwrap();
        assert_eq!(services["endpoint"].as_str(), Some("https://api.kimi.com"));
        let thinking = doc["thinking"].as_table().unwrap();
        assert_eq!(thinking["enabled"].as_bool(), Some(true));
        assert_eq!(thinking["effort"].as_str(), Some("high"));
        let secondary = doc["secondary_model"].as_table().unwrap();
        assert_eq!(
            secondary["default_model"].as_str(),
            Some("kimi-code/kimi-for-coding")
        );
        assert_eq!(secondary["default_effort"].as_str(), Some("max"));
        assert_eq!(
            doc["models"]["kimi-code/k3"]["default_effort"].as_str(),
            Some("low"),
            "explicit per-model override wins over the global mirror"
        );

        let echoed = read_runtime_settings_from_kimi_dir(&dir);
        assert_eq!(echoed.default_model.as_deref(), Some("kimi-code/k3"));
        assert_eq!(echoed.default_thinking_level.as_deref(), Some("high"));
        assert_eq!(
            echoed.subagent_model.as_deref(),
            Some("kimi-code/kimi-for-coding")
        );
        assert_eq!(echoed.subagent_thinking_level.as_deref(), Some("max"));
    }

    /// D-021：`apply_to_dir` 只在目标目录内写 `config.toml`（及
    /// `payload.files` 快照），绝不触碰宿主 `~/.kimi-code/`；共享 API 副本
    /// 目录（S2 接线）与宿主默认通道（`resolve_live_dir` 委托）共用本核心。
    #[test]
    fn kimi_apply_to_dir_targets_dir_and_never_touches_host() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_kimi = home.join(".kimi-code");
        fs::create_dir_all(host_kimi.join("credentials")).unwrap();
        fs::write(
            host_kimi.join("credentials/kimi-code.json"),
            r#"{"access_token":"oauth-stub"}"#,
        )
        .unwrap();
        fs::write(host_kimi.join("config.toml"), "yolo = true\n").unwrap();
        let creds_before = file_stamp(&host_kimi.join("credentials/kimi-code.json"));
        let config_before = file_stamp(&host_kimi.join("config.toml"));

        let api_shared = tmp.path().join("data/accounts/kimi/api-shared");
        let payload = SecretPayload {
            api_key: Some("test-key-073".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            model: Some("relay/glm".into()),
            ..Default::default()
        };
        let touched = KimiProvider.apply_to_dir(&api_shared, &payload).unwrap();

        assert!(touched.contains(&api_shared.join("config.toml")));
        let toml_after = fs::read_to_string(api_shared.join("config.toml")).unwrap();
        assert!(toml_after.contains("https://relay.example.com/v1"));
        assert!(toml_after.contains("test-key-073"));
        // 宿主 `~/.kimi-code/` 字节 + mtime 100% 零改动。
        assert_eq!(
            file_stamp(&host_kimi.join("credentials/kimi-code.json")),
            creds_before
        );
        assert_eq!(file_stamp(&host_kimi.join("config.toml")), config_before);
    }
}
