use super::{
    copy_path_materialized, decode_snapshot_bytes, encode_snapshot_bytes,
    ensure_empty_dir_materialized, ensure_empty_file_materialized, format_expiry_status,
    inspect_jwt, mask_secret, now_iso, validate_api_key_basic, write_snapshot_file, AgentProvider,
    IsolatedDirOptions, RuntimeApplyContext,
};
use crate::backup::atomic_write_file;
use crate::models::{AgentKind, ProfileCheckResult, ProfileRuntimeSettings, SecretPayload};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use toml_edit::{value, DocumentMut, Item, Table};

pub const AUTH_FILE_KEY: &str = ".codex/auth.json";
pub const CONFIG_FILE_KEY: &str = ".codex/config.toml";

pub const MODEL_CATALOG_FILE_NAME: &str = "agent-panel-model-catalog.json";

/// Canonical reasoning effort levels Codex understands (order: lowest →
/// highest), with the same descriptions cc-switch's `codex_config.rs` emits;
/// `none` disables thinking.
const CODEX_REASONING_LEVEL_DESCRIPTIONS: &[(&str, &str)] = &[
    ("none", "Disable Thinking"),
    ("minimal", "Minimal reasoning"),
    ("low", "Fast responses with lighter reasoning"),
    (
        "medium",
        "Balances speed and reasoning depth for everyday tasks",
    ),
    ("high", "Greater reasoning depth for complex problems"),
    ("xhigh", "Extra high reasoning depth for complex problems"),
    ("max", "Maximum reasoning depth for the hardest problems"),
    ("ultra", "Ultra reasoning depth"),
    ("persistent", "Persistent reasoning depth across turns"),
];

/// I-080 official-doc alignment: the catalog key itself must stay present
/// (missing `base_instructions` makes Codex reject the whole catalog file),
/// but its value is the empty string so Codex keeps its own native system
/// prompt instead of overriding it with a panel-written preamble.
const CODEX_CATALOG_BASE_INSTRUCTIONS: &str = "";
const CODEX_CATALOG_DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

/// One row of `provider_options["codexModelConfigs"]` (the Codex catalog
/// editor's per-model declaration).
struct CodexCatalogModelSpec {
    slug: String,
    display_name: Option<String>,
    context_window: Option<u64>,
    input_modalities: Option<Vec<String>>,
    /// `None` = key not provided; `Some(_)` keeps the explicit empty array so
    /// a declared "no thinking" model still emits `supported_reasoning_levels: []`.
    reasoning_levels: Option<Vec<String>>,
    default_reasoning_level: Option<String>,
    supports_parallel_tool_calls: Option<bool>,
}

fn parse_catalog_string_field(item: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        item.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    })
}

fn parse_catalog_string_array_field(item: &Value, keys: &[&str]) -> Option<Vec<String>> {
    keys.iter().find_map(|key| {
        item.get(*key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
            })
    })
}

fn parse_catalog_non_empty_string_array_field(item: &Value, keys: &[&str]) -> Option<Vec<String>> {
    parse_catalog_string_array_field(item, keys).filter(|items| !items.is_empty())
}

fn parse_catalog_positive_u64_field(item: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| item.get(*key).and_then(Value::as_u64))
        .filter(|window| *window > 0)
}

fn parse_catalog_bool_field(item: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|key| item.get(*key).and_then(Value::as_bool))
}

/// User-declared effort values reduced to the canonical ladder Codex
/// understands, in canonical (lowest → highest) order regardless of
/// declaration order. Unknown efforts are dropped so a typo can never
/// produce an entry Codex would reject.
fn codex_canonical_efforts(levels: &[String]) -> Vec<&'static str> {
    CODEX_REASONING_LEVEL_DESCRIPTIONS
        .iter()
        .filter(|(effort, _)| {
            levels
                .iter()
                .any(|candidate| candidate.trim().eq_ignore_ascii_case(effort))
        })
        .map(|(effort, _)| *effort)
        .collect()
}

fn codex_reasoning_level_description(effort: &str) -> &'static str {
    CODEX_REASONING_LEVEL_DESCRIPTIONS
        .iter()
        .find(|(candidate, _)| *candidate == effort)
        .map(|(_, description)| *description)
        .unwrap_or_default()
}

/// Build one catalog model entry with every field Codex's external-catalog
/// parser requires. `priority_index` offsets the row's `priority` (1000 + idx).
fn codex_catalog_entry(spec: &CodexCatalogModelSpec, priority_index: usize) -> Value {
    let display_name = spec
        .display_name
        .clone()
        .unwrap_or_else(|| spec.slug.clone());
    let context_window = spec
        .context_window
        .unwrap_or(CODEX_CATALOG_DEFAULT_CONTEXT_WINDOW);
    // No declared ladder → full canonical ladder (Codex understands all
    // efforts); an explicitly empty ladder stays empty ("no thinking").
    let selected: Vec<&'static str> = match spec.reasoning_levels.as_deref() {
        Some(levels) => codex_canonical_efforts(levels),
        None => CODEX_REASONING_LEVEL_DESCRIPTIONS
            .iter()
            .map(|(effort, _)| *effort)
            .collect(),
    };
    let supported_reasoning_levels = Value::Array(
        selected
            .iter()
            .map(|effort| {
                json!({
                    "effort": effort,
                    "description": codex_reasoning_level_description(effort),
                })
            })
            .collect(),
    );
    // Default: explicit user value wins (only when still inside the selected
    // ladder); otherwise prefer "medium" (R27 X7: the old fallback picked the
    // highest tier, e.g. "ultra", which over-spent on every request), and only
    // then fall back to the first available level. With an explicitly empty
    // ladder Codex expects "none".
    let default_reasoning_level = if selected.is_empty() {
        "none".to_string()
    } else {
        let fallback = selected
            .iter()
            .find(|effort| **effort == "medium")
            .or_else(|| selected.first())
            .copied()
            .unwrap_or("none");
        spec.default_reasoning_level
            .as_deref()
            .map(|level| level.trim().to_ascii_lowercase())
            .filter(|level| selected.iter().any(|candidate| *candidate == level))
            .unwrap_or_else(|| fallback.to_string())
    };

    json!({
        "slug": spec.slug,
        "display_name": display_name,
        "description": display_name,
        "base_instructions": CODEX_CATALOG_BASE_INSTRUCTIONS,
        // I-080 official-doc alignment: catalog models declare the freeform
        // apply-patch tool type explicitly.
        "apply_patch_tool_type": "freeform",
        "context_window": context_window,
        "max_context_window": context_window,
        "effective_context_window_percent": 95,
        "input_modalities": spec
            .input_modalities
            .clone()
            .unwrap_or_else(|| vec!["text".to_string()]),
        "priority": 1000u64 + priority_index as u64,
        "shell_type": "shell_command",
        "supported_in_api": true,
        "supported_reasoning_levels": supported_reasoning_levels,
        "default_reasoning_level": default_reasoning_level,
        "default_reasoning_summary": "none",
        "supports_parallel_tool_calls": spec.supports_parallel_tool_calls.unwrap_or(true),
        "supports_reasoning_summaries": true,
        "supports_image_detail_original": false,
        "supports_search_tool": false,
        "support_verbosity": false,
        "additional_speed_tiers": [],
        "service_tiers": [],
        "experimental_supported_tools": [],
        "truncation_policy": { "limit": 10000, "mode": "bytes" },
        "availability_nux": Value::Null,
        "upgrade": Value::Null,
        "visibility": "list",
    })
}

pub struct CodexProvider;

impl CodexProvider {
    pub fn extract_hint_from_auth(bytes: &[u8]) -> Option<String> {
        let val: Value = serde_json::from_slice(bytes).ok()?;
        if let Some(email) = val
            .pointer("/account/email")
            .or_else(|| val.get("primaryEmail"))
            .and_then(Value::as_str)
        {
            return Some(email.to_string());
        }
        if let Some(id_token) = val.pointer("/tokens/id_token").and_then(Value::as_str) {
            if let Some((_, Some(email))) = inspect_jwt(id_token) {
                return Some(email);
            }
        }
        if let Some(key) = val
            .get("OPENAI_API_KEY")
            .or_else(|| val.get("token"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Some(mask_secret(key));
        }
        if val.get("tokens").is_some()
            || val
                .get("auth_mode")
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case("chatgpt"))
        {
            return Some("ChatGPT OAuth".to_string());
        }
        None
    }

    fn sanitize_provider_id(raw: &str) -> Option<String> {
        let cleaned: String = raw
            .trim()
            .chars()
            .map(|c| {
                let lc = c.to_ascii_lowercase();
                if lc.is_ascii_lowercase() || lc.is_ascii_digit() || lc == '_' {
                    lc
                } else {
                    '_'
                }
            })
            .collect();
        let trimmed = cleaned.trim_matches('_').to_string();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    fn custom_env_key(payload: &SecretPayload) -> Option<String> {
        payload
            .provider_options
            .get("codexEnvKey")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_control() || c.is_whitespace()))
            .map(str::to_string)
    }

    /// Accept only the canonical Codex reasoning efforts, lower-cased.
    fn codex_reasoning_effort_whitelisted(raw: &str) -> Option<String> {
        let lowered = raw.trim().to_ascii_lowercase();
        CODEX_REASONING_LEVEL_DESCRIPTIONS
            .iter()
            .any(|(effort, _)| *effort == lowered)
            .then_some(lowered)
    }

    /// Parse `provider_options["codexModelConfigs"]` (JSON array) into catalog
    /// row specs, honoring camelCase keys with snake_case fallbacks.
    fn codex_catalog_model_specs(payload: &SecretPayload) -> Vec<CodexCatalogModelSpec> {
        let Some(raw) = payload.provider_options.get("codexModelConfigs") else {
            return Vec::new();
        };
        let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        let Some(models) = parsed.as_array() else {
            return Vec::new();
        };

        let mut specs = Vec::new();
        for model_config in models {
            let Some(slug) = parse_catalog_string_field(model_config, &["id", "model", "slug"])
            else {
                continue;
            };
            specs.push(CodexCatalogModelSpec {
                slug,
                display_name: parse_catalog_string_field(
                    model_config,
                    &["displayName", "name", "display_name"],
                ),
                context_window: parse_catalog_positive_u64_field(
                    model_config,
                    &["contextWindow", "context_window"],
                ),
                input_modalities: parse_catalog_non_empty_string_array_field(
                    model_config,
                    &["input", "inputModalities", "input_modalities"],
                ),
                // Key present (even as `[]`) vs absent is a meaningful
                // distinction: absent → full canonical ladder, `[]` → no thinking.
                reasoning_levels: parse_catalog_string_array_field(
                    model_config,
                    &["reasoningLevels", "reasoning_levels"],
                ),
                default_reasoning_level: parse_catalog_string_field(
                    model_config,
                    &["defaultReasoningLevel", "default_reasoning_level"],
                ),
                supports_parallel_tool_calls: parse_catalog_bool_field(
                    model_config,
                    &["supportsParallelToolCalls", "supports_parallel_tool_calls"],
                ),
            });
        }
        specs
    }

    /// Build the `{ "models": [...] }` catalog payload for Codex's
    /// `model_catalog_json` file. `None` when there is no third-party base_url
    /// or no usable `codexModelConfigs` declaration.
    pub fn build_codex_model_catalog_json(payload: &SecretPayload) -> Option<Vec<u8>> {
        let has_base_url = payload
            .base_url
            .as_deref()
            .map(|url| !url.trim().is_empty())
            .unwrap_or(false);
        if !has_base_url {
            return None;
        }
        let specs = Self::codex_catalog_model_specs(payload);
        if specs.is_empty() {
            return None;
        }
        let catalog = json!({
            "models": specs
                .iter()
                .enumerate()
                .map(|(index, spec)| codex_catalog_entry(spec, index))
                .collect::<Vec<_>>(),
        });
        serde_json::to_vec_pretty(&catalog).ok()
    }

    /// Legacy 2-arg entry kept for the existing unit tests; production apply
    /// paths call `merge_config_toml_with_catalog` with the generated catalog
    /// path.
    #[cfg(test)]
    fn merge_config_toml(existing_toml: Option<&str>, payload: &SecretPayload) -> Result<String> {
        Self::merge_config_toml_with_options(existing_toml, payload, None, false)
    }

    fn merge_config_toml_with_catalog(
        existing_toml: Option<&str>,
        payload: &SecretPayload,
        model_catalog_path: Option<&Path>,
    ) -> Result<String> {
        Self::merge_config_toml_with_options(existing_toml, payload, model_catalog_path, false)
    }

    fn merge_config_toml_with_options(
        existing_toml: Option<&str>,
        payload: &SecretPayload,
        model_catalog_path: Option<&Path>,
        prune_stale_providers: bool,
    ) -> Result<String> {
        let mut doc: DocumentMut = match existing_toml {
            Some(s) if !s.trim().is_empty() => s
                .parse::<DocumentMut>()
                .context("existing Codex config.toml is not valid TOML")?,
            _ => DocumentMut::new(),
        };

        doc["cli_auth_credentials_store"] = value("file");

        // If snapshot brought a config.toml, copy its model / model_provider / model_providers settings
        // and union trusted [projects."..."] entries without ever overwriting host's newer trust choices.
        if let Some(snap_toml) = payload.files.get(CONFIG_FILE_KEY) {
            if let Ok(snap_doc) = snap_toml.parse::<DocumentMut>() {
                if payload.model.is_none() {
                    if let Some(m) = snap_doc.get("model").and_then(|v| v.as_str()) {
                        doc["model"] = value(m);
                    }
                }
                if doc.get("check_for_update_on_startup").is_none() {
                    if let Some(v) = snap_doc
                        .get("check_for_update_on_startup")
                        .and_then(|v| v.as_bool())
                    {
                        doc["check_for_update_on_startup"] = value(v);
                    }
                }
                if let Some(snap_projects) = snap_doc.get("projects").and_then(|v| v.as_table()) {
                    if doc.get("projects").is_none() {
                        doc["projects"] = Item::Table(Table::new());
                    }
                    if let Some(target_projects) =
                        doc.get_mut("projects").and_then(|v| v.as_table_mut())
                    {
                        for (proj_path, proj_item) in snap_projects.iter() {
                            if !target_projects.contains_key(proj_path) {
                                target_projects.insert(proj_path, proj_item.clone());
                            }
                        }
                    }
                }
                if payload.base_url.is_none() {
                    if let Some(mp) = snap_doc.get("model_provider").and_then(|v| v.as_str()) {
                        doc["model_provider"] = value(mp);
                    }
                    if let Some(providers) = snap_doc.get("model_providers").and_then(|v| v.as_table()) {
                        if doc.get("model_providers").is_none() {
                            doc["model_providers"] = Item::Table(Table::new());
                        }
                        if let Some(target_providers) =
                            doc.get_mut("model_providers").and_then(|v| v.as_table_mut())
                        {
                            for (k, v) in providers.iter() {
                                target_providers.insert(k, v.clone());
                            }
                        }
                    }
                }
            }
        }

        if let Some(model) = payload.model.as_deref().filter(|s| !s.trim().is_empty()) {
            doc["model"] = value(model.trim());
        }

        if let Some(effort) = payload
            .provider_options
            .get("codexReasoningEffort")
            .and_then(|raw| Self::codex_reasoning_effort_whitelisted(raw))
        {
            doc["model_reasoning_effort"] = value(effort);
        }

        // Codex sub-agent routing: only touch `[agents].default_subagent_model`.
        // Never rebuild or clobber sibling `[agents]` entries (sub-tables like
        // `[agents.web_researcher]`, `max_threads`, `max_depth` must survive).
        let subagent_clear = payload
            .provider_options
            .get("codexSubagentModelClear")
            .or_else(|| payload.provider_options.get("subagentModelClear"))
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
        let subagent_model = payload
            .provider_options
            .get("codexSubagentModel")
            .or_else(|| payload.provider_options.get("subagentModel"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        if subagent_clear {
            if let Some(agents_tbl) = doc.get_mut("agents").and_then(|v| v.as_table_mut()) {
                agents_tbl.remove("default_subagent_model");
            }
        } else if let Some(m) = subagent_model {
            if !doc.contains_table("agents") {
                doc["agents"] = Item::Table(Table::new());
            }
            let agents_tbl = doc["agents"]
                .as_table_mut()
                .context("agents must be a TOML table")?;
            agents_tbl["default_subagent_model"] = value(m);
        }

        // Codex sub-agent reasoning effort: same `[agents]` preservation rules.
        // Any of the three clear flags (reasoning-effort clear, or either
        // model-clear alias) wipes `default_subagent_reasoning_effort`.
        let subagent_effort_clear = subagent_clear
            || payload
                .provider_options
                .get("codexSubagentReasoningEffortClear")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
        let subagent_effort = payload
            .provider_options
            .get("codexSubagentReasoningEffort")
            .and_then(|raw| Self::codex_reasoning_effort_whitelisted(raw));
        if subagent_effort_clear {
            if let Some(agents_tbl) = doc.get_mut("agents").and_then(|v| v.as_table_mut()) {
                agents_tbl.remove("default_subagent_reasoning_effort");
            }
        } else if let Some(effort) = subagent_effort {
            if !doc.contains_table("agents") {
                doc["agents"] = Item::Table(Table::new());
            }
            let agents_tbl = doc["agents"]
                .as_table_mut()
                .context("agents must be a TOML table")?;
            agents_tbl["default_subagent_reasoning_effort"] = value(effort);
        }

        if let Some(disable_storage) = payload
            .provider_options
            .get("codexDisableResponseStorage")
            .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            })
        {
            doc["disable_response_storage"] = value(disable_storage);
        }

        let explicit_provider = payload
            .provider_options
            .get("codexModelProvider")
            .and_then(|s| Self::sanitize_provider_id(s));

        if let Some(base_url) = payload.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            let provider_id = explicit_provider
                .or_else(|| {
                    doc.get("model_provider")
                        .and_then(|v| v.as_str())
                        .filter(|s| *s != "openai" && !s.trim().is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "custom".to_string());

            doc["model_provider"] = value(provider_id.as_str());

            if !doc.contains_table("model_providers") {
                doc["model_providers"] = Item::Table(Table::new());
            }
            let providers_tbl = doc["model_providers"]
                .as_table_mut()
                .context("model_providers must be a TOML table")?;

            // D-112 (AT-D112-V5-06)：共享 `account-api/config.toml` 换挂新 API 卡时，
            // 清理 `[model_providers]` 下不属于当前挂载卡的旧第三方残留子表。
            if prune_stale_providers {
                let stale_keys: Vec<String> = providers_tbl
                    .iter()
                    .map(|(k, _)| k.to_string())
                    .filter(|k| k != &provider_id)
                    .collect();
                for k in stale_keys {
                    providers_tbl.remove(&k);
                }
            }

            if !providers_tbl.contains_table(&provider_id) {
                providers_tbl.insert(&provider_id, Item::Table(Table::new()));
            }
            let provider_tbl = providers_tbl[&provider_id]
                .as_table_mut()
                .context("provider entry must be a TOML table")?;
            if provider_tbl.get("name").is_none() {
                provider_tbl["name"] = value(provider_id.as_str());
            }
            provider_tbl["base_url"] = value(base_url.trim());

            let raw_wire_api = payload
                .provider_options
                .get("codexWireApi")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| matches!(s.as_str(), "responses" | "chat"));
            let lower_base = base_url.trim().to_ascii_lowercase();
            let is_opencode_go_target = provider_id.eq_ignore_ascii_case("opencode-go")
                || provider_id.eq_ignore_ascii_case("opencode_go")
                || payload
                    .provider_options
                    .get("presetId")
                    .is_some_and(|p| p.trim().eq_ignore_ascii_case("opencode-go"))
                || lower_base.contains("opencode.ai/zen/go")
                || lower_base.contains("opencode.ai/inference/go");

            // I-140: Codex CLI 0.173+ rejects `wire_api = "chat"` in config.toml.
            // Always upgrade OpenCode Go presets/legacy DB payloads (and any stale
            // non-explicit `wire_api = "chat"` inherited from an older config.toml)
            // cleanly to `"responses"`, while still honoring explicit non-OpenCode-Go
            // `codexWireApi = "chat"` overrides if explicitly configured.
            if let Some(wire_api) = raw_wire_api {
                let effective = if is_opencode_go_target && wire_api == "chat" {
                    "responses".to_string()
                } else {
                    wire_api
                };
                provider_tbl["wire_api"] = value(effective);
            } else if provider_tbl.get("wire_api").is_none()
                || is_opencode_go_target
                || provider_tbl
                    .get("wire_api")
                    .and_then(|v| v.as_str())
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("chat"))
            {
                provider_tbl["wire_api"] = value("responses");
            }

            let explicit_env_key = Self::custom_env_key(payload);
            let api_key = payload
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());

            // I-080 (Kimi official config docs): `env_key` and
            // `experimental_bearer_token` are strictly mutually exclusive.
            match explicit_env_key.as_deref() {
                Some(env_key) => {
                    provider_tbl["env_key"] = value(env_key);
                    // A stale inline bearer token from a previous api_key card
                    // must go instead of coexisting with env_key.
                    provider_tbl.remove("experimental_bearer_token");
                }
                None => {
                    if let Some(api_key) = api_key {
                        // Codex 0.170+ forces third-party providers carrying `env_key`
                        // to export it from the host shell and ignores the inline
                        // bearer token: drop stale residue instead of defaulting to
                        // "OPENAI_API_KEY".
                        provider_tbl.remove("env_key");
                        // Codex 0.149+ third-party providers require the bearer token
                        // inline; keep it in sync with the auth.json key name
                        // (codexEnvKey).
                        provider_tbl["experimental_bearer_token"] = value(api_key);
                    }
                }
            }

            if let Some(req_auth) = payload
                .provider_options
                .get("codexRequiresOpenaiAuth")
                .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                })
            {
                provider_tbl["requires_openai_auth"] = value(req_auth);
            } else if explicit_env_key.is_none() && api_key.is_some() {
                // Inline api_key without codexEnvKey runs bearer-token-only:
                // Codex must not fall back to OPENAI_API_KEY auth.
                provider_tbl["requires_openai_auth"] = value(false);
            }
        } else if payload
            .files
            .get(CONFIG_FILE_KEY)
            .and_then(|s| s.parse::<DocumentMut>().ok())
            .and_then(|d| d.get("model_provider").map(|_| ()))
            .is_none()
        {
            let is_oauth = payload
                .files
                .get(AUTH_FILE_KEY)
                .and_then(|raw| decode_snapshot_bytes(raw).ok())
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|v| {
                    v.get("tokens").is_some()
                        || v.get("auth_mode")
                            .and_then(Value::as_str)
                            .is_some_and(|m| m.eq_ignore_ascii_case("chatgpt"))
                });
            if doc
                .get("model_provider")
                .and_then(|v| v.as_str())
                .is_some_and(|p| p == "custom" || (is_oauth && p != "openai"))
            {
                doc.remove("model_provider");
            }
        }

        // Codex external model catalog: when one was generated for this
        // payload, point `model_catalog_json` at the freshly written file;
        // when switching back to the official OAuth profile (no base_url and
        // the snapshot itself carries no `model_catalog_json`), drop the key
        // so Codex stops consulting a stale third-party catalog.
        match model_catalog_path {
            Some(path) => {
                doc["model_catalog_json"] = value(path.to_string_lossy().as_ref());
                // I-080: catalog entries carry their own per-model
                // `context_window`; a stale top-level `model_context_window`
                // would override (and inflate) smaller catalog models
                // (k3-256k / kimi-for-coding-highspeed). Only an explicit
                // `codexContextWindow` keeps the top-level key.
                let explicit_context_window = payload
                    .provider_options
                    .get("codexContextWindow")
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                if explicit_context_window.is_none() {
                    doc.remove("model_context_window");
                }
            }
            None => {
                let has_base_url = payload
                    .base_url
                    .as_deref()
                    .map(|url| !url.trim().is_empty())
                    .unwrap_or(false);
                let snapshot_has_catalog = payload
                    .files
                    .get(CONFIG_FILE_KEY)
                    .and_then(|raw| raw.parse::<DocumentMut>().ok())
                    .and_then(|doc| doc.get("model_catalog_json").map(|_| ()))
                    .is_some();
                if !has_base_url && !snapshot_has_catalog {
                    doc.remove("model_catalog_json");
                }
            }
        }

        // I-080 official-doc web_search defaults: explicit codexWebSearch wins
        // ("enabled" = Codex's own default → key untouched); otherwise GLM
        // endpoints/models keep web search disabled and Kimi Coding endpoints
        // default to live search.
        let web_search_explicit = payload
            .provider_options
            .get("codexWebSearch")
            .map(|s| s.trim().to_ascii_lowercase());
        if web_search_explicit.as_deref() != Some("enabled") {
            let url_lower = payload
                .base_url
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let model_lower = payload
                .model
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if url_lower.contains("bigmodel.cn") || url_lower.contains("z.ai") || model_lower.starts_with("glm") {
                doc["web_search"] = value("disabled");
            } else if url_lower.contains("api.kimi.com/coding")
                || url_lower.contains("api.kimi.ai/coding")
            {
                doc["web_search"] = value("live");
            }
        }

        Ok(doc.to_string())
    }

    fn write_api_key_auth_json(api_key: &str, payload: &SecretPayload) -> Result<Vec<u8>> {
        let env_key = Self::custom_env_key(payload).unwrap_or_else(|| "OPENAI_API_KEY".to_string());
        let mut auth = serde_json::Map::new();
        auth.insert(env_key, Value::String(api_key.trim().to_string()));
        serde_json::to_vec_pretty(&Value::Object(auth)).context("failed to serialize auth.json")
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
    /// 调用层能提供面板 user_home 时解析（绝不猜进程真实 HOME）。
    fn bound_account_dir(payload: &SecretPayload, user_home: Option<&Path>) -> Option<PathBuf> {
        let raw = payload
            .extra_env
            .get(crate::account_dirs::ACCOUNT_DIR_ENV)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())?;
        if raw == crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL {
            return user_home.map(|home| home.join(".codex"));
        }
        Some(PathBuf::from(raw))
    }

    /// 只读检查绑定账号目录内 auth.json 活凭据状态（零网络）；缺失时给出
    /// 「待原生 CLI 登录」引导。
    fn check_account_dir_creds(
        dir: &Path,
        mut details: HashMap<String, String>,
        checked_at: String,
    ) -> ProfileCheckResult {
        details.insert("accountDir".to_string(), dir.display().to_string());
        let auth_path = dir.join("auth.json");
        let live = fs::read(&auth_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map(|val| {
                let has_api_key = val
                    .get("OPENAI_API_KEY")
                    .or_else(|| val.get("token"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                let has_tokens = val
                    .pointer("/tokens/access_token")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                has_api_key || has_tokens
            });
        match live {
            Some(true) => ProfileCheckResult {
                ok: true,
                status: "valid".to_string(),
                message: "Codex 账号目录 auth.json 活凭据完整".to_string(),
                details,
                checked_at,
            },
            _ => ProfileCheckResult {
                ok: false,
                status: "error".to_string(),
                message: "Codex 账号目录待原生 CLI 登录：auth.json 缺失或无有效凭证，请通过「登录终端」用原版 codex CLI 完成 ChatGPT 登录".to_string(),
                details,
                checked_at,
            },
        }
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

    /// Pure-config channel: only `config.toml` (plus the already-existing
    /// sibling `agent-panel-model-catalog.json`, when present) is touched.
    /// `auth.json` is never read, written, created, or deleted here, and the
    /// `encrypted_payload` never enters this function. Returns true when
    /// config.toml was written.
    /// T582/I-305：只读回显某 Codex `config.toml` 的磁盘运行设置（六字段）。
    pub fn read_runtime_settings_from_config_path(config_path: &Path) -> ProfileRuntimeSettings {
        let Ok(text) = fs::read_to_string(config_path) else {
            return ProfileRuntimeSettings::default();
        };
        let Ok(doc) = text.parse::<DocumentMut>() else {
            return ProfileRuntimeSettings::default();
        };
        let get_str = |path: &[&str]| -> Option<String> {
            let mut node = doc.as_item();
            for part in path {
                node = node.as_table_like()?.get(part)?;
            }
            node.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        ProfileRuntimeSettings {
            default_model: get_str(&["model"]),
            default_thinking_level: get_str(&["model_reasoning_effort"]),
            subagent_model: get_str(&["agents", "default_subagent_model"]),
            subagent_thinking_level: get_str(&["agents", "default_subagent_reasoning_effort"]),
            auto_compact_trigger_tokens: doc
                .get("model_auto_compact_token_limit")
                .and_then(|v| v.as_integer())
                .and_then(|n| u64::try_from(n).ok()),
            ..Default::default()
        }
    }

    fn apply_runtime_settings_to_config_path(
        config_path: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<bool> {
        let had_file = config_path.exists();
        let existing_toml = fs::read_to_string(config_path).ok();
        let mut doc: DocumentMut = match existing_toml {
            Some(s) if !s.trim().is_empty() => s
                .parse::<DocumentMut>()
                .context("existing Codex config.toml is not valid TOML")?,
            _ => DocumentMut::new(),
        };
        let mut changed = false;

        // Default model: written when configured; on an official OAuth profile
        // without one, a leftover `model` key from a previous third-party
        // profile is cleaned up so Codex falls back to official defaults.
        // T582：补丁形态下未提交则整段跳过；显式 null 清除（含第三方）。
        if ctx.allows_default_model() {
            match settings
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(model) => {
                    doc["model"] = value(model);
                    changed = true;
                }
                None if ctx.has_field_mask() || !ctx.is_third_party_api => {
                    if doc.get("model").is_some() {
                        doc.remove("model");
                        changed = true;
                    }
                }
                None => {}
            }
        }

        // Global reasoning effort (whitelist; unknown values ignored).
        // D3 mutual exclusion (R27 X2): on a third-party API profile Codex's
        // top-level `model_reasoning_effort` overrides every catalog
        // `default_reasoning_level`, so a configured global value wins (the
        // catalog pass below clears all per-model levels); without one the
        // global key is removed so the per-model levels can take effect.
        let global_level = settings
            .default_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let global_effort = global_level.and_then(Self::codex_reasoning_effort_whitelisted);
        if ctx.allows_default_thinking_level() {
        match global_effort.as_deref() {
            Some(effort) => {
                doc["model_reasoning_effort"] = value(effort);
                changed = true;
            }
            None => {
                // A configured-but-invalid level keeps the old no-op unless
                // per-model levels require the stale global key to go away.
                let per_model_active =
                    ctx.is_third_party_api && !settings.model_thinking_levels.is_empty();
                if (global_level.is_none() || per_model_active)
                    && doc.get("model_reasoning_effort").is_some()
                {
                    doc.remove("model_reasoning_effort");
                    changed = true;
                }
            }
        }
        }

        // Subagent slots: only `[agents].default_subagent_model` /
        // `[agents].default_subagent_reasoning_effort` are touched — sibling
        // tables like `[agents.web_researcher]` must survive. Unset settings
        // clear the slots (including a stale model left by a previous
        // third-party profile on an official OAuth profile).
        let sub_model = settings
            .subagent_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let sub_effort = settings
            .subagent_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(Self::codex_reasoning_effort_whitelisted);
        let write_sub_model = ctx.allows_subagent_model() && sub_model.is_some();
        let write_sub_effort = ctx.allows_subagent_thinking_level() && sub_effort.is_some();
        if write_sub_model || write_sub_effort {
            if !doc.contains_table("agents") {
                doc["agents"] = Item::Table(Table::new());
            }
            let agents_tbl = doc["agents"]
                .as_table_mut()
                .context("agents must be a TOML table")?;
            if write_sub_model {
                if let Some(model) = sub_model {
                    agents_tbl["default_subagent_model"] = value(model);
                }
            }
            if write_sub_effort {
                if let Some(effort) = sub_effort.as_deref() {
                    agents_tbl["default_subagent_reasoning_effort"] = value(effort);
                }
            }
            changed = true;
        }
        if (ctx.allows_subagent_model() && sub_model.is_none())
            || (ctx.allows_subagent_thinking_level() && sub_effort.is_none())
        {
            if let Some(agents_tbl) = doc.get_mut("agents").and_then(|v| v.as_table_mut()) {
                if ctx.allows_subagent_model()
                    && sub_model.is_none()
                    && agents_tbl.get("default_subagent_model").is_some()
                {
                    agents_tbl.remove("default_subagent_model");
                    changed = true;
                }
                if ctx.allows_subagent_thinking_level()
                    && sub_effort.is_none()
                    && agents_tbl.get("default_subagent_reasoning_effort").is_some()
                {
                    agents_tbl.remove("default_subagent_reasoning_effort");
                    changed = true;
                }
            }
        }

        // Auto-compact trigger cap.
        if ctx.allows_auto_compact_trigger_tokens() {
        match settings.auto_compact_trigger_tokens {
            Some(tokens) => {
                // toml_edit has no From<u64>; token counts fit i64 comfortably.
                let tokens_i64 = i64::try_from(tokens).unwrap_or(i64::MAX);
                doc["model_auto_compact_token_limit"] = value(tokens_i64);
                changed = true;
            }
            None => {
                if doc.get("model_auto_compact_token_limit").is_some() {
                    doc.remove("model_auto_compact_token_limit");
                    changed = true;
                }
            }
        }
        }

        // External catalog: only updated when the file already exists in the
        // same directory (the auth channel owns catalog creation/removal).
        if let Some(catalog_dir) = config_path.parent() {
            let catalog_path = catalog_dir.join(MODEL_CATALOG_FILE_NAME);
            if catalog_path.exists() {
                if let Ok(bytes) = fs::read(&catalog_path) {
                    if let Ok(mut catalog) = serde_json::from_slice::<Value>(&bytes) {
                        let mut catalog_changed = false;
                        if let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut)
                        {
                            // Stage-028 S1: on a third-party API profile the
                            // settings snapshot is also the single source of
                            // truth for WHICH models exist. A non-empty
                            // `enabled_models` rebuilds the array in snapshot
                            // order: slugs already present keep their full
                            // original entry (input_modalities /
                            // supported_reasoning_levels /
                            // supports_parallel_tool_calls / …), unknown ids
                            // get a canonical `codex_catalog_entry`, and slugs
                            // missing from the snapshot are removed.
                            // `enabled_models: None` keeps the stage-027
                            // behavior exactly (no rebuild, no rewrite).
                            if let Some(enabled) = settings
                                .enabled_models
                                .as_ref()
                                .filter(|enabled| {
                                    ctx.allows_enabled_models()
                                        && ctx.is_third_party_api
                                        && !enabled.is_empty()
                                })
                            {
                                let mut rebuilt: Vec<Value> = Vec::with_capacity(enabled.len());
                                let mut seen: HashSet<String> = HashSet::new();
                                for option in enabled {
                                    let id = option.id.trim();
                                    if id.is_empty() || !seen.insert(id.to_string()) {
                                        continue;
                                    }
                                    if let Some(existing) = models.iter().find(|model| {
                                        model.get("slug").and_then(Value::as_str) == Some(id)
                                    }) {
                                        rebuilt.push(existing.clone());
                                    } else {
                                        let spec = CodexCatalogModelSpec {
                                            slug: id.to_string(),
                                            display_name: option
                                                .name
                                                .clone()
                                                .map(|name| name.trim().to_string())
                                                .filter(|name| !name.is_empty()),
                                            context_window: option
                                                .context_window
                                                .filter(|window| *window > 0),
                                            input_modalities: None,
                                            reasoning_levels: option.reasoning_levels.clone(),
                                            default_reasoning_level: None,
                                            supports_parallel_tool_calls: None,
                                        };
                                        rebuilt.push(codex_catalog_entry(&spec, rebuilt.len()));
                                    }
                                }
                                if rebuilt != *models {
                                    *models = rebuilt;
                                    catalog_changed = true;
                                }
                            }
                            // D3: per-model thinking / compact levels are a
                            // third-party-only concept. Official OAuth profiles
                            // never create, update or clear these catalog fields.
                            if ctx.is_third_party_api {
                                let global_effort_active = global_effort.is_some();
                                for model in models {
                                    let Some(slug) = model
                                        .get("slug")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                    else {
                                        continue;
                                    };
                                    let Some(entry) = model.as_object_mut() else {
                                        continue;
                                    };
                                    if ctx.allows_default_thinking_level() && global_effort_active {
                                        // Global wins: the top-level effort is
                                        // authoritative, so no per-model level may
                                        // contradict it in the catalog.
                                        if entry.remove("default_reasoning_level").is_some() {
                                            catalog_changed = true;
                                        }
                                    } else if ctx.allows_model_thinking_levels() {
                                        if let Some(level) =
                                            settings.model_thinking_levels.get(&slug)
                                        {
                                            let level = level.trim();
                                            if let Some(effort) =
                                                Self::codex_reasoning_effort_whitelisted(level)
                                            {
                                                entry.insert(
                                                    "default_reasoning_level".to_string(),
                                                    json!(effort),
                                                );
                                                catalog_changed = true;
                                            }
                                        }
                                        // The settings snapshot is the single source
                                        // of truth: a model dropped back to "follow
                                        // global" (slug absent from
                                        // model_thinking_levels) must not keep a
                                        // stale per-model reasoning level. Slugs
                                        // still present but with a non-whitelisted
                                        // value keep their existing entry untouched.
                                        if !settings.model_thinking_levels.contains_key(&slug)
                                            && entry.remove("default_reasoning_level").is_some()
                                        {
                                            catalog_changed = true;
                                        }
                                    }
                                    if ctx.allows_model_compact_overrides() {
                                    if let Some(limit) =
                                        settings.model_compact_overrides.get(&slug)
                                    {
                                        entry.insert(
                                            "auto_compact_token_limit".to_string(),
                                            json!(limit),
                                        );
                                        catalog_changed = true;
                                    }
                                    // The settings snapshot is the single source of
                                    // truth: a model dropped back to "follow global"
                                    // (slug absent from model_compact_overrides) must
                                    // not keep a stale per-model compact limit on a
                                    // third-party API profile.
                                    if ctx.allows_model_compact_overrides()
                                        && !settings.model_compact_overrides.contains_key(&slug)
                                        && entry.remove("auto_compact_token_limit").is_some()
                                    {
                                        catalog_changed = true;
                                    }
                                    }
                                }
                            }
                        }
                        if catalog_changed {
                            let out = serde_json::to_vec_pretty(&catalog)
                                .context("failed to serialize Codex model catalog")?;
                            atomic_write_file(&catalog_path, &out, true)?;
                        }
                    }
                }
            }
        }

        if !changed && !had_file {
            return Ok(false);
        }
        atomic_write_file(config_path, doc.to_string().as_bytes(), true)?;
        Ok(changed)
    }

    /// D-017 零拷贝直写原语（阶段 062 S2）：把既有纯配置通道对准任意账号
    /// 目录的 `<dir>/config.toml`（`api/profiles.rs` S4 五平台直写接线，
    /// 接线落地前以 allow(dead_code) 保持零 warning）。仅触碰 `config.toml`
    /// （与既有 sibling catalog），`auth.json` 与凭据零触碰；返回 true 表示
    /// 文件已写，此时按 I-087 精准结束同 `CODEX_HOME`（= `dir`）的旧
    /// managed-daemon。`default_codex_home` 由调用方给出（宿主默认卡传目录
    /// 自身；独立副号传 `Path::new("")`，绝不误杀宿主机默认 daemon）。
    #[allow(dead_code)]
    pub(crate) fn apply_runtime_settings_to_dir(
        dir: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
        default_codex_home: &Path,
    ) -> Result<bool> {
        let config_path = dir.join("config.toml");
        if Self::apply_runtime_settings_to_config_path(&config_path, settings, ctx)? {
            // I-087：写完账号目录 config.toml 后，精准结束同 `CODEX_HOME` 的
            // 旧 managed-daemon，让新配置立即生效。
            cleanup_stale_codex_managed_daemons(dir, default_codex_home);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// D-021：第三方 API 覆盖统一落盘到指定 codex 目录（宿主默认 `~/.codex` 或
    /// 单一共享副本目录 `accounts/codex/api-shared`）：完整执行写 `auth.json` +
    /// `agent-panel-model-catalog.json` + 合并 `config.toml`，并按 I-087 精准
    /// 结束绑同目标的旧 managed-daemon。`default_codex_home` 仅用于无
    /// `CODEX_HOME` 进程的归属判定：宿主默认卡传目录自身；S2 接线共享副本
    /// 通道时传 `Path::new("")`，绝不误杀宿主机默认 daemon。
    /// `apply_to_default` 委托本函数。
    pub(crate) fn apply_to_dir(
        &self,
        codex_dir: &Path,
        payload: &SecretPayload,
        default_codex_home: &Path,
    ) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        fs::create_dir_all(codex_dir)
            .with_context(|| format!("failed to create {}", codex_dir.display()))?;

        let auth_path = codex_dir.join("auth.json");
        if let Some(auth_raw) = payload.files.get(AUTH_FILE_KEY) {
            write_snapshot_file(&auth_path, auth_raw, true)?;
            touched.push(auth_path);
        } else if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let auth_json = Self::write_api_key_auth_json(api_key, payload)?;
            atomic_write_file(&auth_path, &auth_json, true)?;
            touched.push(auth_path);
        }

        let config_path = codex_dir.join("config.toml");
        let existing_toml = if config_path.exists() {
            Some(fs::read_to_string(&config_path)?)
        } else {
            None
        };
        let mut model_catalog_path: Option<PathBuf> = None;
        if let Some(bytes) = Self::build_codex_model_catalog_json(payload) {
            let catalog_path = codex_dir.join(MODEL_CATALOG_FILE_NAME);
            atomic_write_file(&catalog_path, &bytes, true)?;
            touched.push(catalog_path.clone());
            model_catalog_path = Some(catalog_path);
        }
        let prune_stale = codex_dir
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == "account-api");
        let merged_toml = Self::merge_config_toml_with_options(
            existing_toml.as_deref(),
            payload,
            model_catalog_path.as_deref(),
            prune_stale,
        )?;
        atomic_write_file(&config_path, merged_toml.as_bytes(), true)?;
        // I-087：写完目标目录 config.toml 后，精准结束同 `CODEX_HOME` 的旧 managed-daemon
        cleanup_stale_codex_managed_daemons(codex_dir, default_codex_home);
        touched.push(config_path);

        Ok(touched)
    }

    /// I-299：把合并后 `config.toml` 中
    /// `[hooks.state."<宿主 .codex 绝对路径>/…"]` 的键改写为会话目录的
    /// 对应路径（`trusted_hash` 等条目值原样.clone 带过去），宿主路径的键
    /// 不留在会话文件里。宿主没信任过的条目不会被凭空新增（只改写已有键、
    /// 绝不自算哈希、不用任何绕过参数）。宿主路径取实际目录
    /// （`user_home.join(".codex")` 及其 canonical 形态），不写死。无匹配或
    /// 解析失败时原样返回，保留既有合并输出。
    fn rewrite_hooks_state_prefixes_for_session(
        merged_toml: &str,
        host_codex_dir: &Path,
        session_dir: &Path,
    ) -> Result<String> {
        let session_prefix = session_dir
            .to_string_lossy()
            .trim_end_matches('/')
            .to_string();
        if session_prefix.is_empty() {
            return Ok(merged_toml.to_string());
        }
        let mut host_prefixes: Vec<String> = Vec::new();
        let literal = host_codex_dir
            .to_string_lossy()
            .trim_end_matches('/')
            .to_string();
        if !literal.is_empty() && literal != "/" {
            host_prefixes.push(literal);
        }
        if let Ok(canon) = fs::canonicalize(host_codex_dir) {
            let c = canon.to_string_lossy().trim_end_matches('/').to_string();
            if !c.is_empty() && c != "/" && !host_prefixes.contains(&c) {
                host_prefixes.push(c);
            }
        }
        if host_prefixes.is_empty() {
            return Ok(merged_toml.to_string());
        }
        let mut doc: DocumentMut = match merged_toml.parse() {
            Ok(doc) => doc,
            Err(_) => return Ok(merged_toml.to_string()),
        };
        // 先收集待改写条目（避免边遍历边修改），条目 Item 原样 clone。
        let moves: Vec<(String, String, Item)> = {
            let Some(state) = doc
                .get_mut("hooks")
                .and_then(|h| h.as_table_mut())
                .and_then(|t| t.get_mut("state"))
                .and_then(|s| s.as_table_mut())
            else {
                return Ok(merged_toml.to_string());
            };
            let mut moves = Vec::new();
            for (key, item) in state.iter() {
                for prefix in &host_prefixes {
                    if let Some(rest) = key.strip_prefix(prefix.as_str()) {
                        // 路径边界：rest 必须以 '/' 开头，避免 `.codex2` 误命中。
                        if rest.starts_with('/') {
                            let new_key = format!("{session_prefix}{rest}");
                            if new_key != key {
                                moves.push((key.to_string(), new_key, item.clone()));
                            }
                            break;
                        }
                    }
                }
            }
            moves
        };
        if moves.is_empty() {
            return Ok(merged_toml.to_string());
        }
        let Some(state) = doc
            .get_mut("hooks")
            .and_then(|h| h.as_table_mut())
            .and_then(|t| t.get_mut("state"))
            .and_then(|s| s.as_table_mut())
        else {
            return Ok(merged_toml.to_string());
        };
        for (old_key, _, _) in &moves {
            state.remove(old_key.as_str());
        }
        for (_, new_key, item) in moves {
            state.insert(new_key.as_str(), item);
        }
        Ok(doc.to_string())
    }

    /// D-110：对已落盘的副本 config.toml 原地改写 hooks.state 键前缀
    /// （宿主 .codex 路径 → 副本自身路径），仅当内容变化时写回；
    /// 文件不存在/无匹配时零写入。供共享副本同步与骨架种子后调用。
    pub(crate) fn rewrite_hooks_state_in_config_file(
        config_path: &Path,
        host_codex_dir: &Path,
        session_dir: &Path,
    ) -> Result<bool> {
        if !config_path.is_file() {
            return Ok(false);
        }
        let content = fs::read_to_string(config_path)?;
        let rewritten = Self::rewrite_hooks_state_prefixes_for_session(
            &content, host_codex_dir, session_dir)?;
        if rewritten == content {
            return Ok(false);
        }
        atomic_write_file(config_path, rewritten.as_bytes(), true)?;
        Ok(true)
    }

    /// Stage-094 (S4a)：隔离目录 auth/config 写入（API 卡分支共用）。auth.json
    /// 仅由卡片自身 payload/API key 生成，绝不复制宿主凭据；config.toml 以宿主
    /// 实时 config.toml 为底合并后写真实文件。
    fn write_isolated_config_files(
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<()> {
        let auth_path = instance_dir.join("auth.json");
        if let Some(auth_raw) = payload.files.get(AUTH_FILE_KEY) {
            write_snapshot_file(&auth_path, auth_raw, true)?;
        } else if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let auth_json = Self::write_api_key_auth_json(api_key, payload)?;
            atomic_write_file(&auth_path, &auth_json, true)?;
        }

        // D-110：副本自有配置——已有实例 config.toml 时以其自身为底原地合并
        // （agent 自写的信任/项目状态不再被宿主模板整份冲掉）；首次生成才取宿主为模板。
        let existing_config = instance_dir.join("config.toml");
        let live_config = user_home.join(".codex").join("config.toml");
        let base_toml = if existing_config.is_file() {
            fs::read_to_string(&existing_config).ok()
        } else if live_config.exists() {
            fs::read_to_string(&live_config).ok()
        } else {
            None
        };
        let mut model_catalog_path: Option<PathBuf> = None;
        if let Some(bytes) = Self::build_codex_model_catalog_json(payload) {
            let catalog_path = instance_dir.join(MODEL_CATALOG_FILE_NAME);
            atomic_write_file(&catalog_path, &bytes, true)?;
            model_catalog_path = Some(catalog_path);
        }
        let prune_stale = instance_dir
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == "account-api");
        let merged_toml = Self::merge_config_toml_with_options(
            base_toml.as_deref(),
            payload,
            model_catalog_path.as_deref(),
            prune_stale,
        )?;
        // I-299：宿主 hooks.state 已信任条目的键由宿主 .codex 路径改写为
        // 会话目录路径（trusted_hash 原样带过去），避免会话内 hook 信任确认框。
        let merged_toml = Self::rewrite_hooks_state_prefixes_for_session(
            &merged_toml,
            &user_home.join(".codex"),
            instance_dir,
        )?;
        atomic_write_file(&instance_dir.join("config.toml"), merged_toml.as_bytes(), true)?;
        // I-087：写完隔离目录 config.toml 后，精准结束同 `CODEX_HOME`（= instance_dir）
        // 的旧 managed-daemon（未设 CODEX_HOME 的进程归默认目录比对，绝不误杀宿主机默认 daemon）
        cleanup_stale_codex_managed_daemons(instance_dir, &user_home.join(".codex"));
        Ok(())
    }

    /// Stage-094 (S4a)：两种隔离目录布局共用的启动环境。
    fn build_isolated_env(
        instance_dir: &Path,
        payload: &SecretPayload,
    ) -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert(
            "CODEX_HOME".to_string(),
            instance_dir.display().to_string(),
        );
        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let trimmed_key = api_key.trim().to_string();
            env.insert("OPENAI_API_KEY".to_string(), trimmed_key.clone());
            if let Some(custom_key) = Self::custom_env_key(payload) {
                if custom_key != "OPENAI_API_KEY" {
                    env.insert(custom_key, trimmed_key);
                }
            }
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        env
    }
}

impl AgentProvider for CodexProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let codex_dir = user_home.join(".codex");
        let auth_path = codex_dir.join("auth.json");
        let config_path = codex_dir.join("config.toml");

        let mut payload = SecretPayload::default();
        let mut hint = None;

        if auth_path.exists() {
            let bytes = fs::read(&auth_path)
                .with_context(|| format!("failed to read {}", auth_path.display()))?;
            hint = Self::extract_hint_from_auth(&bytes);
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(key) = val
                    .get("OPENAI_API_KEY")
                    .or_else(|| val.get("token"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    payload.api_key = Some(key.to_string());
                }
            }
            payload
                .files
                .insert(AUTH_FILE_KEY.to_string(), encode_snapshot_bytes(&bytes));
        }

        let mut has_provider_config = false;
        let mut config_provider_hint: Option<String> = None;

        if config_path.exists() {
            let toml_str = fs::read_to_string(&config_path)
                .with_context(|| format!("failed to read {}", config_path.display()))?;
            if let Ok(doc) = toml_str.parse::<DocumentMut>() {
                if let Some(m) = doc.get("model").and_then(|v| v.as_str()) {
                    payload.model = Some(m.to_string());
                }
                if let Some(mp) = doc
                    .get("model_provider")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    has_provider_config = true;
                    config_provider_hint = Some(format!("provider: {mp}"));
                    if let Some(base_url) = doc
                        .get("model_providers")
                        .and_then(|v| v.as_table())
                        .and_then(|t| t.get(mp))
                        .and_then(|v| v.as_table())
                        .and_then(|t| t.get("base_url"))
                        .and_then(|v| v.as_str())
                    {
                        payload.base_url = Some(base_url.to_string());
                    }
                } else if doc
                    .get("model_providers")
                    .and_then(|v| v.as_table())
                    .is_some_and(|t| !t.is_empty())
                {
                    has_provider_config = true;
                    config_provider_hint = Some("Codex model_providers".to_string());
                }
            }
            payload.files.insert(CONFIG_FILE_KEY.to_string(), toml_str);
        }

        if !payload.files.contains_key(AUTH_FILE_KEY)
            && payload.api_key.is_none()
            && !has_provider_config
        {
            bail!("未在本机检测到 Codex CLI 登录态或凭证（~/.codex/auth.json 或 config.toml 的 model_provider 配置）");
        }

        Ok((
            payload,
            hint.or(config_provider_hint)
                .unwrap_or_else(|| "Codex Snapshot".to_string()),
        ))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let codex_dir = user_home.join(".codex");
        vec![
            codex_dir.join("auth.json"),
            codex_dir.join("config.toml"),
            codex_dir.join(MODEL_CATALOG_FILE_NAME),
        ]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let codex_dir = user_home.join(".codex");
        self.apply_to_dir(&codex_dir, payload, &codex_dir)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        // D-017 零拷贝账号卡（带 PANEL_ACCOUNT_DIR）：绝不把 auth.json/config.toml
        // 拷进 instances/，直接确保固定账号目录骨架并以目录环境（CODEX_HOME +
        // CODEX_SHIM_BYPASS）启动原版 CLI。
        if let Some(resolved) =
            crate::account_dirs::resolve_account_dir(AgentKind::Codex, payload, user_home)
        {
            let (account_dir, is_host_default) = resolved?;
            let data_dir =
                crate::providers::claude::panel_data_dir_for_account_dir(AgentKind::Codex, &account_dir, user_home);
            if !is_host_default {
                crate::account_dirs::ensure_account_dir_skeleton(
                    AgentKind::Codex,
                    &account_dir,
                    user_home,
                    &data_dir,
                )?;
            }
            let mut env = HashMap::new();
            for (k, v) in crate::account_dirs::build_account_launch_env(
                AgentKind::Codex,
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

        // 阶段 137 S2（C597 #5）：非 test-full-copy、非零拷贝绑定的 API 卡先建
        // 共享软链（AGENTS.md/skills/agents/rules 等快照内只读共享，官方凭据
        // auth.json 绝不链接、绝不复制；sqlite 保留现有链接语义），再写本会话
        // 自己的 config.toml/auth.json/agent-panel-model-catalog.json
        // （atomic_write_file 真实文件，绝不顺软链污染宿主，宿主目录 catalog
        // 文件字节零变化）。非 API 卡保持既有浅隔离布局不变。
        if crate::providers::claude::payload_looks_like_api_key(payload) {
            let data_dir =
                crate::providers::claude::data_dir_for_instance_dir(instance_dir, user_home);
            crate::account_dirs::ensure_account_dir_skeleton(
                AgentKind::Codex,
                instance_dir,
                user_home,
                &data_dir,
            )?;
        } else {
            fs::create_dir_all(instance_dir)
                .with_context(|| format!("failed to create {}", instance_dir.display()))?;
        }

        Self::write_isolated_config_files(instance_dir, user_home, payload)?;

        // Shallow isolation: share sessions, history.jsonl, and sqlite metadata via symlinks.
        let host_codex_dir = user_home.join(".codex");
        for item in ["sessions", "history.jsonl", "sqlite"] {
            super::symlink_if_target_exists(
                &host_codex_dir.join(item),
                &instance_dir.join(item),
            )?;
        }

        Ok(Self::build_isolated_env(instance_dir, payload))
    }

    /// Stage-094 (S4a): `full_copy == true` keeps the zero-copy account-card
    /// branch (with a materialized account skeleton) and turns the API-card /
    /// isolated-dir branch into a real copy: session data starts empty, config
    /// artifacts are materialized, and no symlink into `~/.codex` is created.
    fn prepare_isolated_dir_with_options(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
        options: IsolatedDirOptions,
    ) -> Result<HashMap<String, String>> {
        if !options.full_copy {
            return self.prepare_isolated_dir(instance_dir, user_home, payload);
        }

        if let Some(resolved) =
            crate::account_dirs::resolve_account_dir(AgentKind::Codex, payload, user_home)
        {
            let (account_dir, is_host_default) = resolved?;
            let data_dir = crate::providers::claude::panel_data_dir_for_account_dir(
                AgentKind::Codex,
                &account_dir,
                user_home,
            );
            if !is_host_default {
                crate::account_dirs::ensure_account_dir_full_copy_skeleton(
                    AgentKind::Codex,
                    &account_dir,
                    user_home,
                    &data_dir,
                )?;
            }
            let mut env = HashMap::new();
            for (k, v) in crate::account_dirs::build_account_launch_env(
                AgentKind::Codex,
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

        fs::create_dir_all(instance_dir)
            .with_context(|| format!("failed to create {}", instance_dir.display()))?;

        Self::write_isolated_config_files(instance_dir, user_home, payload)?;

        // 会话数据类：建空不复制（先摘旧软链，绝不镜像宿主历史）。
        for item in ["sessions", "sqlite", "shell_snapshots"] {
            ensure_empty_dir_materialized(&instance_dir.join(item))?;
        }
        ensure_empty_file_materialized(&instance_dir.join("history.jsonl"))?;

        // 非凭据配置类：从宿主实体复制为真实文件/目录（凭据保护词在复制器内
        // 统一跳过，绝不复制 auth.json*、*.sqlite*、*.db、sessions、history.jsonl、
        // installation_id）。
        let host_codex_dir = user_home.join(".codex");
        for item in ["AGENTS.md", "rules", "skills", "agents", "hooks.json"] {
            copy_path_materialized(&host_codex_dir.join(item), &instance_dir.join(item))?;
        }

        Ok(Self::build_isolated_env(instance_dir, payload))
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let auth_path = user_home.join(".codex").join("auth.json");
        let config_path = user_home.join(".codex").join("config.toml");
        let mut parts = Vec::new();
        if auth_path.exists() {
            if let Ok(bytes) = fs::read(&auth_path) {
                if let Some(hint) = Self::extract_hint_from_auth(&bytes) {
                    parts.push(hint);
                } else {
                    parts.push("auth.json".to_string());
                }
            }
        }
        if let Ok(toml_str) = fs::read_to_string(&config_path) {
            if let Ok(doc) = toml_str.parse::<DocumentMut>() {
                if !auth_path.exists() {
                    if let Some(mp) = doc
                        .get("model_provider")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                    {
                        parts.push(format!("provider: {mp}"));
                    } else if doc
                        .get("model_providers")
                        .and_then(|v| v.as_table())
                        .is_some_and(|t| !t.is_empty())
                    {
                        parts.push("config.toml".to_string());
                    }
                }
                if let Some(model) = doc.get("model").and_then(|v| v.as_str()) {
                    parts.push(model.to_string());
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

        if let Some(auth_raw) = payload.files.get(AUTH_FILE_KEY) {
            match decode_snapshot_bytes(auth_raw)
                .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(Into::into))
            {
                Ok(val) => {
                    if let Some(key) = val
                        .get("OPENAI_API_KEY")
                        .or_else(|| val.get("token"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        details.insert("authType".to_string(), "API Key".to_string());
                        details.insert("maskedKey".to_string(), mask_secret(key));
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "Codex API Key 凭证完整".to_string(),
                            details,
                            checked_at,
                        };
                    }

                    details.insert("authType".to_string(), "ChatGPT OAuth".to_string());
                    let has_refresh = val
                        .pointer("/tokens/refresh_token")
                        .or_else(|| val.get("refreshToken"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());
                    details.insert("hasRefreshToken".to_string(), has_refresh.to_string());

                    if let Some(id_token) =
                        val.pointer("/tokens/id_token").and_then(Value::as_str)
                    {
                        if let Some((exp, email)) = inspect_jwt(id_token) {
                            if let Some(e) = email {
                                details.insert("account".to_string(), e);
                            }
                            if let Some(exp_ts) = exp {
                                let (ok, status, msg, dt_str) =
                                    format_expiry_status(exp_ts, has_refresh);
                                details.insert("expiresAt".to_string(), dt_str);
                                return ProfileCheckResult {
                                    ok,
                                    status: status.to_string(),
                                    message: msg,
                                    details,
                                    checked_at,
                                };
                            }
                        }
                    }

                    if let Some(access_token) =
                        val.pointer("/tokens/access_token").and_then(Value::as_str)
                    {
                        if let Some((Some(exp_ts), _)) = inspect_jwt(access_token) {
                            let (ok, status, msg, dt_str) =
                                format_expiry_status(exp_ts, has_refresh);
                            details.insert("expiresAt".to_string(), dt_str);
                            return ProfileCheckResult {
                                ok,
                                status: status.to_string(),
                                message: msg,
                                details,
                                checked_at,
                            };
                        }
                    }

                    if val.get("tokens").is_some() || has_refresh {
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "Codex auth.json 凭证结构完整".to_string(),
                            details,
                            checked_at,
                        };
                    }

                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: "Codex auth.json 缺少有效的 token 字段".to_string(),
                        details,
                        checked_at,
                    };
                }
                Err(e) => {
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: format!("Codex auth.json 解析失败: {e}"),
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
                message: "Codex API Key 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        if let Some(toml_str) = payload.files.get(CONFIG_FILE_KEY) {
            if let Ok(doc) = toml_str.parse::<DocumentMut>() {
                if doc.get("model_provider").is_some()
                    || doc
                        .get("model_providers")
                        .and_then(|v| v.as_table())
                        .is_some_and(|t| !t.is_empty())
                {
                    details.insert("authType".to_string(), "Config Provider".to_string());
                    return ProfileCheckResult {
                        ok: true,
                        status: "valid".to_string(),
                        message: "Codex config.toml Provider 配置快照完整（未包含 auth.json）"
                            .to_string(),
                        details,
                        checked_at,
                    };
                }
            }
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 Codex API Key 或 auth.json 快照".to_string(),
            details,
            checked_at,
        }
    }

    fn apply_runtime_settings_only(
        &self,
        user_home: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<Vec<PathBuf>> {
        let config_path = user_home.join(".codex").join("config.toml");
        if Self::apply_runtime_settings_to_config_path(&config_path, settings, ctx)? {
            // I-087：写完默认 config.toml 后，精准结束同 `~/.codex` 的旧 managed-daemon
            cleanup_stale_codex_managed_daemons(&user_home.join(".codex"), &user_home.join(".codex"));
            Ok(vec![config_path])
        } else {
            Ok(Vec::new())
        }
    }

    fn apply_runtime_settings_to_isolated_dir(
        &self,
        instance_dir: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<()> {
        // prepare_isolated_dir sets CODEX_HOME to `<instance_dir>` itself.
        let config_path = instance_dir.join("config.toml");
        Self::apply_runtime_settings_to_config_path(&config_path, settings, ctx)?;
        // I-087：本函数无 user_home 参数，`default_codex_home` 用 `Path::new("")`，
        // 仅精准匹配显式 `CODEX_HOME == instance_dir` 的进程，绝不误杀宿主机默认 daemon
        cleanup_stale_codex_managed_daemons(instance_dir, Path::new(""));
        Ok(())
    }
}

/// I-087：`codex app-server --managed-daemon` 命令行判定——首词基名精确
/// `codex`、以 `/codex` 结尾（兼容 `codex-x86_64-...` 变体），且参数同时含
/// `app-server` 与 `--managed-daemon`。绝不匹配交互式 `codex` 主会话。
fn is_codex_managed_daemon_cmdline(words: &[String]) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    let base = first.rsplit('/').next().unwrap_or(first);
    let is_codex_binary = base == "codex" || base.starts_with("codex-") || first.ends_with("/codex");
    if !is_codex_binary {
        return false;
    }
    words.iter().skip(1).any(|arg| arg == "app-server")
        && words.iter().skip(1).any(|arg| arg == "--managed-daemon")
}

/// I-087：纯扫描（`proc_root` 可注入，单测走 `tempfile::tempdir()` 假 /proc，
/// 零真实进程副作用）：遍历纯数字 PID 目录（跳过 `self_pid`），读
/// `<pid>/cmdline`（按 `\0` 分词）判定 managed-daemon，读 `<pid>/environ` 取
/// `CODEX_HOME=`（未设时归 `default_codex_home`），规范化路径完全相等才收入。
pub(crate) fn find_codex_managed_daemon_pids(
    proc_root: &Path,
    target_codex_home: &Path,
    default_codex_home: &Path,
    self_pid: u32,
) -> Vec<u32> {
    let normalize = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let target = normalize(target_codex_home);
    let mut matched = Vec::new();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return matched;
    };
    for dir_entry in entries.flatten() {
        let Ok(pid) = dir_entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let proc_dir = dir_entry.path();
        let Ok(cmdline) = fs::read(proc_dir.join("cmdline")) else {
            continue;
        };
        let words: Vec<String> = cmdline
            .split(|&byte| byte == 0)
            .filter(|word| !word.is_empty())
            .map(|word| String::from_utf8_lossy(word).into_owned())
            .collect();
        if !is_codex_managed_daemon_cmdline(&words) {
            continue;
        }
        let environ = fs::read(proc_dir.join("environ")).unwrap_or_default();
        let codex_home = environ
            .split(|&byte| byte == 0)
            .find_map(|item| {
                std::str::from_utf8(item)
                    .ok()?
                    .strip_prefix("CODEX_HOME=")
                    .map(str::to_string)
                    .filter(|value| !value.is_empty())
            });
        let effective = match codex_home {
            Some(home) => normalize(Path::new(&home)),
            None => normalize(default_codex_home),
        };
        if effective == target {
            matched.push(pid);
        }
    }
    matched
}

/// I-087：写完 config.toml 后精准清理同 `CODEX_HOME` 的旧
/// `codex app-server --managed-daemon`（SIGTERM → 轮询 ≤1500ms → 仍活补
/// SIGKILL），让新配置立即生效。绝不触碰交互式 `codex`、异 `CODEX_HOME`
/// daemon 或宿主机默认 daemon（除非目标本身就是默认目录）。任何错误仅记
/// debug 日志，绝不阻断写配置成功。（D-017 S3：`pub(crate)` 供激活零拷贝
/// Codex 默认卡时同步清理残留 daemon。）
#[cfg(not(test))]
pub(crate) fn cleanup_stale_codex_managed_daemons(target_codex_home: &Path, default_codex_home: &Path) {
    let pids = find_codex_managed_daemon_pids(
        Path::new("/proc"),
        target_codex_home,
        default_codex_home,
        std::process::id(),
    );
    if pids.is_empty() {
        return;
    }
    tracing::debug!(
        "terminating stale codex --managed-daemon pids {pids:?} for CODEX_HOME {}",
        target_codex_home.display()
    );
    for pid in &pids {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .output();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    let mut survivors = pids;
    while !survivors.is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
        survivors.retain(|pid| Path::new(&format!("/proc/{pid}")).exists());
    }
    for pid in &survivors {
        tracing::debug!("codex --managed-daemon pid {pid} 未按期退出，补发 SIGKILL");
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .output();
    }
}

/// 测试构建下纯空操作：真实 /proc 扫描与发信号整体置于 `#[cfg(not(test))]`
/// 之下，单测零触碰真实宿主机进程。
#[cfg(test)]
pub(crate) fn cleanup_stale_codex_managed_daemons(_target_codex_home: &Path, _default_codex_home: &Path) {}

#[cfg(test)]
mod tests;
