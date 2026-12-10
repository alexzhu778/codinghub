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
        Self::merge_config_toml_with_catalog(existing_toml, payload, None)
    }

    fn merge_config_toml_with_catalog(
        existing_toml: Option<&str>,
        payload: &SecretPayload,
        model_catalog_path: Option<&Path>,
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
            None if !ctx.is_third_party_api => {
                if doc.get("model").is_some() {
                    doc.remove("model");
                    changed = true;
                }
            }
            None => {}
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
        if sub_model.is_some() || sub_effort.is_some() {
            if !doc.contains_table("agents") {
                doc["agents"] = Item::Table(Table::new());
            }
            let agents_tbl = doc["agents"]
                .as_table_mut()
                .context("agents must be a TOML table")?;
            if let Some(model) = sub_model {
                agents_tbl["default_subagent_model"] = value(model);
            }
            if let Some(effort) = sub_effort.as_deref() {
                agents_tbl["default_subagent_reasoning_effort"] = value(effort);
            }
            changed = true;
        }
        if sub_model.is_none() || sub_effort.is_none() {
            if let Some(agents_tbl) = doc.get_mut("agents").and_then(|v| v.as_table_mut()) {
                if sub_model.is_none() && agents_tbl.get("default_subagent_model").is_some() {
                    agents_tbl.remove("default_subagent_model");
                    changed = true;
                }
                if sub_effort.is_none()
                    && agents_tbl.get("default_subagent_reasoning_effort").is_some()
                {
                    agents_tbl.remove("default_subagent_reasoning_effort");
                    changed = true;
                }
            }
        }

        // Auto-compact trigger cap.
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
                                .filter(|enabled| ctx.is_third_party_api && !enabled.is_empty())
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
                                    if global_effort_active {
                                        // Global wins: the top-level effort is
                                        // authoritative, so no per-model level may
                                        // contradict it in the catalog.
                                        if entry.remove("default_reasoning_level").is_some() {
                                            catalog_changed = true;
                                        }
                                    } else {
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
                                    if !settings.model_compact_overrides.contains_key(&slug)
                                        && entry.remove("auto_compact_token_limit").is_some()
                                    {
                                        catalog_changed = true;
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
        let merged_toml = Self::merge_config_toml_with_catalog(
            existing_toml.as_deref(),
            payload,
            model_catalog_path.as_deref(),
        )?;
        atomic_write_file(&config_path, merged_toml.as_bytes(), true)?;
        // I-087：写完目标目录 config.toml 后，精准结束同 `CODEX_HOME` 的旧 managed-daemon
        cleanup_stale_codex_managed_daemons(codex_dir, default_codex_home);
        touched.push(config_path);

        Ok(touched)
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

        let live_config = user_home.join(".codex").join("config.toml");
        let base_toml = if live_config.exists() {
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
        let merged_toml = Self::merge_config_toml_with_catalog(
            base_toml.as_deref(),
            payload,
            model_catalog_path.as_deref(),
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

        fs::create_dir_all(instance_dir)
            .with_context(|| format!("failed to create {}", instance_dir.display()))?;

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
mod tests {
    use super::*;
    use crate::models::RuntimeModelOption;
    use tempfile::tempdir;

    fn file_stamp(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
        let bytes = fs::read(path).unwrap_or_default();
        let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
        (bytes, mtime)
    }

    #[test]
    fn codex_apply_preserves_toml_and_updates_provider() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "approval_policy = \"on-request\"\nsandbox_mode = \"workspace-write\"\n\n[projects.\"/tmp/demo\"]\ntrust_level = \"trusted\"\n",
        )
        .unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-openai-test-4321".into()),
            base_url: Some("https://openai-relay.example.com/v1".into()),
            model: Some("gpt-5-codex".into()),
            extra_env: HashMap::new(),
            files: HashMap::new(),
            ..Default::default()
        };

        let provider = CodexProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let auth: Value =
            serde_json::from_str(&fs::read_to_string(codex_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["OPENAI_API_KEY"], "sk-openai-test-4321");

        let toml_after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(toml_after.contains("approval_policy = \"on-request\""));
        assert!(toml_after.contains("sandbox_mode = \"workspace-write\""));
        assert!(toml_after.contains("cli_auth_credentials_store = \"file\""));
        assert!(toml_after.contains("model = \"gpt-5-codex\""));
        assert!(toml_after.contains("https://openai-relay.example.com/v1"));

        let inst_dir = tmp.path().join("inst-codex");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("CODEX_HOME").map(String::as_str),
            Some(inst_dir.to_string_lossy().as_ref())
        );
        assert!(inst_dir.join("auth.json").exists());
        assert!(inst_dir.join("config.toml").exists());
    }

    #[test]
    fn codex_capture_allows_config_toml_only_without_auth_json() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"relay\"\nmodel = \"gpt-5\"\n\n[model_providers.relay]\nname = \"relay\"\nbase_url = \"https://relay.example.com/v1\"\nwire_api = \"responses\"\n",
        )
        .unwrap();

        let provider = CodexProvider;
        let (detected, summary) = provider.detect_live_summary(&home);
        assert!(detected);
        assert!(summary.contains("provider: relay"));

        let (payload, hint) = provider.capture_live(&home).unwrap();
        assert!(hint.contains("relay"));
        assert_eq!(
            payload.base_url.as_deref(),
            Some("https://relay.example.com/v1")
        );
        assert_eq!(payload.model.as_deref(), Some("gpt-5"));
        assert!(payload.files.contains_key(CONFIG_FILE_KEY));

        let check = provider.check_payload(&payload);
        assert!(check.ok);
    }

    #[test]
    fn codex_apply_oauth_writes_tokens_and_sets_file_store() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"custom\"\napproval_policy = \"never\"\n",
        )
        .unwrap();

        let mut files = HashMap::new();
        files.insert(
            AUTH_FILE_KEY.to_string(),
            json!({
                "auth_mode": "chatgpt",
                "OPENAI_API_KEY": null,
                "tokens": {
                    "id_token": "id-tok",
                    "access_token": "acc-tok",
                    "refresh_token": "ref-tok"
                }
            })
            .to_string(),
        );
        let payload = SecretPayload {
            files,
            ..Default::default()
        };

        let provider = CodexProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let auth: Value =
            serde_json::from_str(&fs::read_to_string(codex_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["tokens"]["access_token"], "acc-tok");
        let toml_after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(toml_after.contains("cli_auth_credentials_store = \"file\""));
        assert!(toml_after.contains("approval_policy = \"never\""));
        assert!(!toml_after.contains("model_provider = \"custom\""));
    }

    #[test]
    fn codex_provider_options_writes_toml_fields_and_injects_custom_env_key() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "approval_policy = \"on-request\"\n",
        )
        .unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("codexModelProvider".into(), "OpenRouter-Relay 01".into());
        provider_options.insert("codexWireApi".into(), "chat".into());
        provider_options.insert("codexReasoningEffort".into(), "medium".into());
        provider_options.insert("codexDisableResponseStorage".into(), "true".into());
        provider_options.insert("codexEnvKey".into(), "OPENROUTER_API_KEY".into());
        provider_options.insert("codexRequiresOpenaiAuth".into(), "false".into());

        let payload = SecretPayload {
            api_key: Some("sk-or-v1-test9999".into()),
            base_url: Some("https://openrouter.ai/api/v1".into()),
            model: Some("openai/gpt-5-codex".into()),
            provider_options,
            ..Default::default()
        };

        let provider = CodexProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let toml_after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        let doc = toml_after.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["model_provider"].as_str(), Some("openrouter_relay_01"));
        assert_eq!(doc["model_reasoning_effort"].as_str(), Some("medium"));
        assert_eq!(doc["disable_response_storage"].as_bool(), Some(true));
        let p_tbl = doc["model_providers"]["openrouter_relay_01"]
            .as_table()
            .unwrap();
        assert_eq!(p_tbl["base_url"].as_str(), Some("https://openrouter.ai/api/v1"));
        assert_eq!(p_tbl["wire_api"].as_str(), Some("chat"));
        assert_eq!(p_tbl["env_key"].as_str(), Some("OPENROUTER_API_KEY"));
        assert_eq!(p_tbl["requires_openai_auth"].as_bool(), Some(false));

        let inst_dir = tmp.path().join("inst-codex-opts");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-or-v1-test9999")
        );
        assert_eq!(
            env.get("OPENROUTER_API_KEY").map(String::as_str),
            Some("sk-or-v1-test9999")
        );
    }

    #[test]
    fn codex_shallow_isolation_symlinks_and_safe_cleanup() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_codex = home.join(".codex");
        fs::create_dir_all(host_codex.join("sessions")).unwrap();
        fs::create_dir_all(host_codex.join("sqlite")).unwrap();
        fs::write(host_codex.join("sessions").join("rollout-1.jsonl"), "{}\n").unwrap();
        fs::write(host_codex.join("history.jsonl"), "{}\n").unwrap();
        fs::write(host_codex.join("sqlite").join("state.db"), b"db").unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-openai-1234".into()),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst-codex-shallow");
        CodexProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(inst_dir.join("sessions"))
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(fs::symlink_metadata(inst_dir.join("history.jsonl"))
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(fs::symlink_metadata(inst_dir.join("sqlite"))
                .unwrap()
                .file_type()
                .is_symlink());
        }
        assert!(!fs::symlink_metadata(inst_dir.join("auth.json"))
            .unwrap()
            .file_type()
            .is_symlink());

        fs::remove_dir_all(&inst_dir).unwrap();
        assert!(host_codex.join("sessions").join("rollout-1.jsonl").exists());
        assert!(host_codex.join("history.jsonl").exists());
        assert!(host_codex.join("sqlite").join("state.db").exists());
    }

    #[test]
    fn codex_merge_preserves_and_unions_trusted_projects() {
        let existing = r#"
check_for_update_on_startup = false

[projects."/proj/host-new"]
trust_level = "trusted"

[projects."/proj/shared"]
trust_level = "trusted"
"#;
        let snap = r#"
model = "gpt-5"
check_for_update_on_startup = true

[projects."/proj/snap-only"]
trust_level = "trusted"

[projects."/proj/shared"]
trust_level = "untrusted"
"#;
        let mut files = HashMap::new();
        files.insert(CONFIG_FILE_KEY.to_string(), snap.to_string());
        let payload = SecretPayload {
            files,
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["check_for_update_on_startup"].as_bool(), Some(false));
        let projects = doc["projects"].as_table().unwrap();
        assert_eq!(
            projects["/proj/host-new"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            projects["/proj/shared"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            projects["/proj/snap-only"]["trust_level"].as_str(),
            Some("trusted")
        );
    }

    #[test]
    fn codex_glm_env_key_removes_bearer_and_disables_web_search() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("codexModelProvider".into(), "zai-glm".into());
        provider_options.insert("codexWireApi".into(), "responses".into());
        provider_options.insert("codexEnvKey".into(), "ZAI_API_KEY".into());

        let payload = SecretPayload {
            api_key: Some("zai-glm-key-777".into()),
            base_url: Some("https://open.bigmodel.cn/api/v1".into()),
            model: Some("glm-5.3".into()),
            provider_options,
            ..Default::default()
        };

        let provider = CodexProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let toml_after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        let doc = toml_after.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["web_search"].as_str(), Some("disabled"));
        let p_tbl = doc["model_providers"]["zai_glm"].as_table().unwrap();
        // I-080: explicit codexEnvKey → env_key only; the inline bearer token
        // must be removed, not coexist.
        assert!(p_tbl.get("experimental_bearer_token").is_none());
        assert_eq!(p_tbl["env_key"].as_str(), Some("ZAI_API_KEY"));

        // auth.json key name follows codexEnvKey for consistency.
        let auth: Value =
            serde_json::from_str(&fs::read_to_string(codex_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["ZAI_API_KEY"], "zai-glm-key-777");
        assert!(auth.get("OPENAI_API_KEY").is_none());
    }

    #[test]
    fn codex_web_search_explicit_enabled_wins() {
        let mut provider_options = HashMap::new();
        provider_options.insert("codexWebSearch".into(), "enabled".into());
        let payload = SecretPayload {
            api_key: Some("sk-zai-8888".into()),
            base_url: Some("https://api.z.ai/api/v1".into()),
            model: Some("glm-5.3".into()),
            provider_options,
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        assert!(doc.get("web_search").is_none());
    }

    #[test]
    fn codex_web_search_disabled_for_zai_host_and_glm_model_prefix() {
        // z.ai host triggers the guard even with a non-glm model.
        let payload = SecretPayload {
            api_key: Some("sk-zai-9999".into()),
            base_url: Some("https://api.z.ai/api/v1".into()),
            model: Some("glm-5.3-flash".into()),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
        assert!(merged.contains("web_search = \"disabled\""));

        // glm* model prefix triggers the guard even on a neutral relay host.
        let payload_glm = SecretPayload {
            api_key: Some("sk-relay-0000".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            model: Some("GLM-5.3".into()),
            ..Default::default()
        };
        let merged_glm = CodexProvider::merge_config_toml(None, &payload_glm).unwrap();
        assert!(merged_glm.contains("web_search = \"disabled\""));

        // Neutral host + non-glm model leaves web search untouched.
        let payload_neutral = SecretPayload {
            api_key: Some("sk-openai-1111".into()),
            base_url: Some("https://openai-relay.example.com/v1".into()),
            model: Some("gpt-5-codex".into()),
            ..Default::default()
        };
        let merged_neutral = CodexProvider::merge_config_toml(None, &payload_neutral).unwrap();
        assert!(!merged_neutral.contains("web_search"));
    }

    #[test]
    fn codex_reasoning_effort_accepts_minimal_and_max() {
        for effort in ["minimal", "max", "MAX"] {
            let payload = SecretPayload {
                api_key: Some("sk-effort-0001".into()),
                base_url: Some("https://relay.example.com/v1".into()),
                model: Some("gpt-5-codex".into()),
                provider_options: HashMap::from([(
                    "codexReasoningEffort".into(),
                    effort.to_string(),
                )]),
                ..Default::default()
            };
            let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
            let doc = merged.parse::<DocumentMut>().unwrap();
            assert_eq!(
                doc["model_reasoning_effort"].as_str(),
                Some(effort.to_ascii_lowercase().as_str()),
                "effort {effort} must pass the whitelist"
            );
        }
    }

    #[test]
    fn codex_subagent_model_writes_agents_table_without_clobbering_siblings() {
        let existing = r#"
model = "gpt-5-codex"

[agents]
max_threads = 4
max_depth = 3

[agents.web_researcher]
model = "gpt-5-mini"
tools = ["web_search"]
"#;
        let payload = SecretPayload {
            api_key: Some("sk-agents-0001".into()),
            provider_options: HashMap::from([(
                "codexSubagentModel".into(),
                "gpt-5-codex-agent".into(),
            )]),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        let agents = doc["agents"].as_table().unwrap();
        assert_eq!(
            agents["default_subagent_model"].as_str(),
            Some("gpt-5-codex-agent")
        );
        // Pre-existing `[agents]` scalars and sub-tables must survive untouched.
        assert_eq!(agents["max_threads"].as_integer(), Some(4));
        assert_eq!(agents["max_depth"].as_integer(), Some(3));
        assert_eq!(
            agents["web_researcher"]["model"].as_str(),
            Some("gpt-5-mini")
        );
        assert_eq!(doc["model"].as_str(), Some("gpt-5-codex"));
    }

    #[test]
    fn codex_subagent_model_falls_back_to_generic_key_and_clear_keeps_siblings() {
        // Generic `subagentModel` fallback creates `[agents]` when absent.
        let payload_set = SecretPayload {
            api_key: Some("sk-agents-0002".into()),
            provider_options: HashMap::from([(
                "subagentModel".into(),
                "agent-from-generic-key".into(),
            )]),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(None, &payload_set).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        assert_eq!(
            doc["agents"]["default_subagent_model"].as_str(),
            Some("agent-from-generic-key")
        );

        // `subagentModelClear` (generic flag) removes only default_subagent_model.
        let existing = r#"
[agents]
default_subagent_model = "stale-agent"
max_threads = 2

[agents.web_researcher]
model = "gpt-5-mini"
"#;
        let payload_clear_generic = SecretPayload {
            api_key: Some("sk-agents-0003".into()),
            provider_options: HashMap::from([("subagentModelClear".into(), "true".into())]),
            ..Default::default()
        };
        let merged_clear =
            CodexProvider::merge_config_toml(Some(existing), &payload_clear_generic).unwrap();
        let doc_clear = merged_clear.parse::<DocumentMut>().unwrap();
        let agents_clear = doc_clear["agents"].as_table().unwrap();
        assert!(agents_clear.get("default_subagent_model").is_none());
        assert_eq!(agents_clear["max_threads"].as_integer(), Some(2));
        assert_eq!(
            agents_clear["web_researcher"]["model"].as_str(),
            Some("gpt-5-mini")
        );

        // `codexSubagentModelClear` (prefixed flag) behaves identically.
        let payload_clear_prefixed = SecretPayload {
            api_key: Some("sk-agents-0004".into()),
            provider_options: HashMap::from([(
                "codexSubagentModelClear".into(),
                "true".into(),
            )]),
            ..Default::default()
        };
        let merged_clear_prefixed =
            CodexProvider::merge_config_toml(Some(existing), &payload_clear_prefixed).unwrap();
        let doc_clear_prefixed = merged_clear_prefixed.parse::<DocumentMut>().unwrap();
        let agents_prefixed = doc_clear_prefixed["agents"].as_table().unwrap();
        assert!(agents_prefixed.get("default_subagent_model").is_none());
        assert_eq!(
            agents_prefixed["web_researcher"]["model"].as_str(),
            Some("gpt-5-mini")
        );

        // Clear flag with no existing `[agents]` table is a no-op.
        let merged_no_agents =
            CodexProvider::merge_config_toml(None, &payload_clear_prefixed).unwrap();
        assert!(merged_no_agents.parse::<DocumentMut>().unwrap().get("agents").is_none());
    }

    #[test]
    fn codex_build_model_catalog_generates_full_contract_fields() {
        let configs = json!([
            {
                "id": "glm-5.4",
                "displayName": "GLM-5.4",
                "contextWindow": 200000,
                "input": ["text", "image"],
                "reasoningLevels": ["max", "low", "high"],
                "defaultReasoningLevel": "high",
                "supportsParallelToolCalls": false
            },
            {
                "model": "glm-5.3-flash",
                "name": "GLM-5.3 Flash",
                "reasoningLevels": []
            },
            {
                "slug": "gpt-5.5",
                "defaultReasoningLevel": "ULTRA",
                "supports_parallel_tool_calls": true
            },
            {
                "id": "relay-m4",
                "reasoningLevels": ["low", "high"],
                "defaultReasoningLevel": "max"
            }
        ]);
        let payload = SecretPayload {
            api_key: Some("sk-catalog-0001".into()),
            base_url: Some("https://open.bigmodel.cn/api/v1".into()),
            provider_options: HashMap::from([(
                "codexModelConfigs".to_string(),
                configs.to_string(),
            )]),
            ..Default::default()
        };

        let bytes = CodexProvider::build_codex_model_catalog_json(&payload).unwrap();
        let catalog: Value = serde_json::from_slice(&bytes).unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models.len(), 4);

        // Row 0: every required catalog field with explicit user values.
        let m0 = &models[0];
        assert_eq!(m0["slug"], "glm-5.4");
        assert_eq!(m0["display_name"], "GLM-5.4");
        assert_eq!(m0["description"], "GLM-5.4");
        // I-080 official-doc alignment: empty string keeps Codex's native
        // system prompt (the key itself must stay present).
        assert_eq!(m0["base_instructions"], "");
        assert_eq!(m0["apply_patch_tool_type"], "freeform");
        assert_eq!(m0["context_window"], 200000);
        assert_eq!(m0["max_context_window"], 200000);
        assert_eq!(m0["effective_context_window_percent"], 95);
        assert_eq!(m0["input_modalities"], json!(["text", "image"]));
        assert_eq!(m0["priority"], 1000);
        assert_eq!(m0["shell_type"], "shell_command");
        assert_eq!(m0["supported_in_api"], true);
        assert_eq!(m0["default_reasoning_summary"], "none");
        assert_eq!(m0["supports_parallel_tool_calls"], false);
        assert_eq!(m0["supports_reasoning_summaries"], true);
        assert_eq!(m0["supports_image_detail_original"], false);
        assert_eq!(m0["supports_search_tool"], false);
        assert_eq!(m0["support_verbosity"], false);
        assert_eq!(m0["additional_speed_tiers"], json!([]));
        assert_eq!(m0["service_tiers"], json!([]));
        assert_eq!(m0["experimental_supported_tools"], json!([]));
        assert_eq!(m0["truncation_policy"]["limit"], 10000);
        assert_eq!(m0["truncation_policy"]["mode"], "bytes");
        assert!(m0["availability_nux"].is_null());
        assert!(m0["upgrade"].is_null());
        assert_eq!(m0["visibility"], "list");
        // Declared levels re-ordered into canonical (lowest → highest) order.
        let ladder: Vec<&str> = m0["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect();
        assert_eq!(ladder, vec!["low", "high", "max"]);
        assert_eq!(
            m0["supported_reasoning_levels"][0]["description"],
            "Fast responses with lighter reasoning"
        );
        assert_eq!(
            m0["supported_reasoning_levels"][2]["description"],
            "Maximum reasoning depth for the hardest problems"
        );
        assert_eq!(m0["default_reasoning_level"], "high");

        // Row 1: camelCase `model`/`name` fallbacks; explicit empty ladder
        // stays `[]` with default "none"; defaults apply for missing fields.
        let m1 = &models[1];
        assert_eq!(m1["slug"], "glm-5.3-flash");
        assert_eq!(m1["display_name"], "GLM-5.3 Flash");
        assert_eq!(m1["priority"], 1001);
        assert_eq!(m1["supported_reasoning_levels"], json!([]));
        assert_eq!(m1["default_reasoning_level"], "none");
        assert_eq!(m1["context_window"], 128000);
        assert_eq!(m1["max_context_window"], 128000);
        assert_eq!(m1["input_modalities"], json!(["text"]));
        assert_eq!(m1["supports_parallel_tool_calls"], true);

        // Row 2: missing reasoningLevels key → full canonical ladder;
        // declared default validated case-insensitively.
        let m2 = &models[2];
        assert_eq!(m2["slug"], "gpt-5.5");
        assert_eq!(m2["display_name"], "gpt-5.5");
        assert_eq!(m2["priority"], 1002);
        let full_ladder: Vec<&str> = m2["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect();
        assert_eq!(
            full_ladder,
            vec![
                "none",
                "minimal",
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );
        assert_eq!(
            m2["supported_reasoning_levels"][0]["description"],
            "Disable Thinking"
        );
        assert_eq!(m2["default_reasoning_level"], "ultra");
        assert_eq!(m2["supports_parallel_tool_calls"], true);

        // Row 3: declared default outside the selected ladder falls back to
        // the first selected level (medium is not offered).
        let m3 = &models[3];
        assert_eq!(m3["priority"], 1003);
        let partial_ladder: Vec<&str> = m3["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect();
        assert_eq!(partial_ladder, vec!["low", "high"]);
        assert_eq!(m3["default_reasoning_level"], "low");
    }

    #[test]
    fn codex_catalog_entry_default_reasoning_level_prefers_medium() {
        let spec = |levels: Option<Vec<&str>>| CodexCatalogModelSpec {
            slug: "m".to_string(),
            display_name: None,
            context_window: None,
            input_modalities: None,
            reasoning_levels: levels
                .map(|levels| levels.into_iter().map(str::to_string).collect()),
            default_reasoning_level: None,
            supports_parallel_tool_calls: None,
        };

        // R27 X7: no declared default -> medium, never the highest tier.
        let full = codex_catalog_entry(&spec(None), 0);
        assert_eq!(full["default_reasoning_level"], "medium");
        // medium is not offered -> first available level, not the highest.
        let partial = codex_catalog_entry(&spec(Some(vec!["low", "high"])), 0);
        assert_eq!(partial["default_reasoning_level"], "low");
        // Explicit empty ladder still means "no thinking".
        let none = codex_catalog_entry(&spec(Some(vec![])), 0);
        assert_eq!(none["default_reasoning_level"], "none");
    }

    #[test]
    fn codex_build_model_catalog_requires_base_url_and_usable_configs() {
        // No third-party base_url → never build a catalog.
        let payload = SecretPayload {
            provider_options: HashMap::from([(
                "codexModelConfigs".to_string(),
                json!([{ "id": "glm-5.4" }]).to_string(),
            )]),
            ..Default::default()
        };
        assert!(CodexProvider::build_codex_model_catalog_json(&payload).is_none());

        // Empty-string base_url is treated as absent.
        let payload_blank_url = SecretPayload {
            base_url: Some("   ".into()),
            provider_options: HashMap::from([(
                "codexModelConfigs".to_string(),
                json!([{ "id": "glm-5.4" }]).to_string(),
            )]),
            ..Default::default()
        };
        assert!(CodexProvider::build_codex_model_catalog_json(&payload_blank_url).is_none());

        let base = |configs: &str| SecretPayload {
            base_url: Some("https://relay.example.com/v1".into()),
            provider_options: HashMap::from([(
                "codexModelConfigs".to_string(),
                configs.to_string(),
            )]),
            ..Default::default()
        };
        // Missing / non-JSON / non-array / empty array / rows without a model id.
        assert!(CodexProvider::build_codex_model_catalog_json(&base("not-json")).is_none());
        assert!(CodexProvider::build_codex_model_catalog_json(&base("{\"id\":\"x\"}")).is_none());
        assert!(CodexProvider::build_codex_model_catalog_json(&base("[]")).is_none());
        assert!(
            CodexProvider::build_codex_model_catalog_json(&base("[{\"displayName\":\"X\"}]"))
                .is_none()
        );
    }

    #[test]
    fn codex_apply_writes_model_catalog_and_config_key_and_oauth_switchback_removes_it() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();

        let configs = json!([
            { "id": "glm-5.4", "reasoningLevels": ["low", "high", "max"], "defaultReasoningLevel": "max" }
        ]);
        let payload = SecretPayload {
            api_key: Some("sk-catalog-0002".into()),
            base_url: Some("https://open.bigmodel.cn/api/v1".into()),
            model: Some("glm-5.4".into()),
            provider_options: HashMap::from([(
                "codexModelConfigs".to_string(),
                configs.to_string(),
            )]),
            ..Default::default()
        };

        let provider = CodexProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let catalog_path = codex_dir.join(MODEL_CATALOG_FILE_NAME);
        assert!(catalog_path.exists());
        let catalog: Value =
            serde_json::from_slice(&fs::read(&catalog_path).unwrap()).unwrap();
        assert_eq!(catalog["models"][0]["slug"], "glm-5.4");
        assert_eq!(catalog["models"][0]["default_reasoning_level"], "max");

        let doc = fs::read_to_string(codex_dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            doc["model_catalog_json"].as_str(),
            Some(catalog_path.to_string_lossy().as_ref())
        );

        // Isolated instance dir gets its own catalog file and its own path.
        let inst_dir = tmp.path().join("inst-catalog");
        provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        let inst_catalog_path = inst_dir.join(MODEL_CATALOG_FILE_NAME);
        assert!(inst_catalog_path.exists());
        let inst_doc = fs::read_to_string(inst_dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            inst_doc["model_catalog_json"].as_str(),
            Some(inst_catalog_path.to_string_lossy().as_ref())
        );

        // Switch back to the official OAuth profile: no base_url and a
        // snapshot without model_catalog_json → key dropped from config.toml
        // even though the host config still carried it.
        let mut oauth_files = HashMap::new();
        oauth_files.insert(
            AUTH_FILE_KEY.to_string(),
            json!({ "tokens": { "id_token": "i", "access_token": "a", "refresh_token": "r" } })
                .to_string(),
        );
        let oauth_payload = SecretPayload {
            files: oauth_files,
            ..Default::default()
        };
        provider.apply_to_default(&home, &oauth_payload).unwrap();
        let doc_back = fs::read_to_string(codex_dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        assert!(doc_back.get("model_catalog_json").is_none());

        // A snapshot that itself carries model_catalog_json keeps the key.
        let mut snap_files = HashMap::new();
        snap_files.insert(
            CONFIG_FILE_KEY.to_string(),
            "model_provider = \"relay\"\nmodel_catalog_json = \"/snap/catalog.json\"\n".to_string(),
        );
        let snap_payload = SecretPayload {
            files: snap_files,
            ..Default::default()
        };
        let merged_keep = CodexProvider::merge_config_toml(
            Some("model_catalog_json = \"/old/catalog.json\"\n"),
            &snap_payload,
        )
        .unwrap();
        assert_eq!(
            merged_keep
                .parse::<DocumentMut>()
                .unwrap()["model_catalog_json"]
                .as_str(),
            Some("/old/catalog.json")
        );

        // No base_url + snapshot without the key → key removed at merge level.
        let merged_drop = CodexProvider::merge_config_toml(
            Some("model_catalog_json = \"/old/catalog.json\"\n"),
            &SecretPayload::default(),
        )
        .unwrap();
        assert!(merged_drop
            .parse::<DocumentMut>()
            .unwrap()
            .get("model_catalog_json")
            .is_none());
    }

    #[test]
    fn codex_subagent_reasoning_effort_writes_and_clears_within_agents_table() {
        let existing = "[agents]\nmax_threads = 4\n\n[agents.web_researcher]\nmodel = \"gpt-5-mini\"\n";

        // Valid effort (case-insensitive) writes into `[agents]` keeping siblings.
        let payload = SecretPayload {
            api_key: Some("sk-effort-agents-0001".into()),
            provider_options: HashMap::from([(
                "codexSubagentReasoningEffort".into(),
                "High".into(),
            )]),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        let agents = doc["agents"].as_table().unwrap();
        assert_eq!(agents["default_subagent_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(agents["max_threads"].as_integer(), Some(4));
        assert_eq!(agents["web_researcher"]["model"].as_str(), Some("gpt-5-mini"));

        // `none` and `ultra` are part of the canonical whitelist.
        for effort in ["none", "ultra"] {
            let payload = SecretPayload {
                api_key: Some("sk-effort-agents-0002".into()),
                provider_options: HashMap::from([(
                    "codexSubagentReasoningEffort".into(),
                    effort.to_string(),
                )]),
                ..Default::default()
            };
            let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
            let doc = merged.parse::<DocumentMut>().unwrap();
            assert_eq!(
                doc["agents"]["default_subagent_reasoning_effort"].as_str(),
                Some(effort)
            );
        }

        // Unknown effort is ignored and does not create an `[agents]` table.
        let payload_bad = SecretPayload {
            api_key: Some("sk-effort-agents-0003".into()),
            provider_options: HashMap::from([(
                "codexSubagentReasoningEffort".into(),
                "turbo".into(),
            )]),
            ..Default::default()
        };
        let merged_bad = CodexProvider::merge_config_toml(None, &payload_bad).unwrap();
        assert!(merged_bad.parse::<DocumentMut>().unwrap().get("agents").is_none());

        // Effort-specific clear removes only default_subagent_reasoning_effort.
        let existing_full = "[agents]\ndefault_subagent_model = \"agent-m\"\ndefault_subagent_reasoning_effort = \"high\"\nmax_threads = 2\n";
        let payload_clear = SecretPayload {
            api_key: Some("sk-effort-agents-0004".into()),
            provider_options: HashMap::from([(
                "codexSubagentReasoningEffortClear".into(),
                "true".into(),
            )]),
            ..Default::default()
        };
        let merged_clear =
            CodexProvider::merge_config_toml(Some(existing_full), &payload_clear).unwrap();
        let agents_clear = merged_clear.parse::<DocumentMut>().unwrap()["agents"]
            .as_table()
            .unwrap()
            .clone();
        assert!(agents_clear.get("default_subagent_reasoning_effort").is_none());
        assert_eq!(agents_clear["default_subagent_model"].as_str(), Some("agent-m"));
        assert_eq!(agents_clear["max_threads"].as_integer(), Some(2));

        // The model-clear flag wipes the effort key as well.
        let payload_model_clear = SecretPayload {
            api_key: Some("sk-effort-agents-0005".into()),
            provider_options: HashMap::from([(
                "codexSubagentModelClear".into(),
                "true".into(),
            )]),
            ..Default::default()
        };
        let merged_model_clear =
            CodexProvider::merge_config_toml(Some(existing_full), &payload_model_clear).unwrap();
        let agents_model_clear = merged_model_clear.parse::<DocumentMut>().unwrap()["agents"]
            .as_table()
            .unwrap()
            .clone();
        assert!(agents_model_clear.get("default_subagent_reasoning_effort").is_none());
        assert!(agents_model_clear.get("default_subagent_model").is_none());
        assert_eq!(agents_model_clear["max_threads"].as_integer(), Some(2));
    }

    #[test]
    fn codex_reasoning_effort_whitelist_supports_none_and_ultra() {
        for effort in ["none", "ultra", "XHIGH"] {
            let payload = SecretPayload {
                api_key: Some("sk-effort-top-0001".into()),
                base_url: Some("https://relay.example.com/v1".into()),
                provider_options: HashMap::from([(
                    "codexReasoningEffort".into(),
                    effort.to_string(),
                )]),
                ..Default::default()
            };
            let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
            let doc = merged.parse::<DocumentMut>().unwrap();
            assert_eq!(
                doc["model_reasoning_effort"].as_str(),
                Some(effort.to_ascii_lowercase().as_str()),
                "effort {effort} must pass the whitelist"
            );
        }
    }

    #[test]
    fn codex_runtime_settings_writes_persistent_reasoning_effort() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();

        let settings = ProfileRuntimeSettings {
            default_thinking_level: Some("Persistent".into()),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();

        let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(toml.contains("model_reasoning_effort = \"persistent\""));
    }

    #[test]
    fn codex_runtime_settings_writes_config_only_and_preserves_agents_siblings() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "model_reasoning_effort = \"low\"\nmodel_auto_compact_token_limit = 123456\n\n[agents]\ndefault_subagent_model = \"stale\"\ndefault_subagent_reasoning_effort = \"low\"\n\n[agents.web_researcher]\nmodel = \"keep-me\"\n",
        )
        .unwrap();
        fs::write(
            codex_dir.join("auth.json"),
            r#"{"OPENAI_API_KEY":"sk-codex-keep"}"#,
        )
        .unwrap();
        let stamp = |p: &Path| {
            let bytes = fs::read(p).unwrap_or_default();
            let mtime = fs::metadata(p).ok().and_then(|m| m.modified().ok());
            (bytes, mtime)
        };
        let auth_before = stamp(&codex_dir.join("auth.json"));

        let settings = ProfileRuntimeSettings {
            default_model: Some("gpt-5.1-codex".into()),
            default_thinking_level: Some("XHigh".into()),
            subagent_model: Some("gpt-5.1-codex-mini".into()),
            subagent_thinking_level: Some("minimal".into()),
            auto_compact_trigger_tokens: Some(200_000),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let touched = CodexProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![codex_dir.join("config.toml")]);

        let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(toml.contains("model = \"gpt-5.1-codex\""));
        assert!(toml.contains("model_reasoning_effort = \"xhigh\""));
        assert!(toml.contains("default_subagent_model = \"gpt-5.1-codex-mini\""));
        assert!(toml.contains("default_subagent_reasoning_effort = \"minimal\""));
        assert!(toml.contains("model_auto_compact_token_limit = 200000"));
        // Sibling [agents.web_researcher] must survive untouched.
        assert!(toml.contains("[agents.web_researcher]"));
        assert!(toml.contains("model = \"keep-me\""));

        // AT2 red line: auth.json stays byte- and mtime-identical.
        assert_eq!(auth_before, stamp(&codex_dir.join("auth.json")));

        // Unset settings clear the managed slots but keep sibling tables.
        let cleared = ProfileRuntimeSettings::default();
        CodexProvider
            .apply_runtime_settings_only(&home, &cleared, &ctx)
            .unwrap();
        let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(toml.contains("model = \"gpt-5.1-codex\""));
        assert!(!toml.contains("model_reasoning_effort"));
        assert!(!toml.contains("default_subagent_model"));
        assert!(!toml.contains("default_subagent_reasoning_effort"));
        assert!(!toml.contains("model_auto_compact_token_limit"));
        assert!(toml.contains("[agents.web_researcher]"));

        // Fresh home without settings produces no config.toml at all.
        let fresh = tempdir().unwrap();
        CodexProvider
            .apply_runtime_settings_only(
                fresh.path(),
                &ProfileRuntimeSettings::default(),
                &ctx,
            )
            .unwrap();
        assert!(!fresh.path().join(".codex").join("config.toml").exists());
        assert!(!fresh.path().join(".codex").join("auth.json").exists());
    }

    #[test]
    fn codex_runtime_settings_third_party_global_and_per_model_thinking_are_exclusive() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "model = \"gpt-5.1-codex\"\nmodel_reasoning_effort = \"low\"\n",
        )
        .unwrap();
        fs::write(
            codex_dir.join("agent-panel-model-catalog.json"),
            r#"{"models":[{"slug":"gpt-5.1-codex","default_reasoning_level":"low"},{"slug":"gpt-5-codex","default_reasoning_level":"high"}]}"#,
        )
        .unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let catalog = || {
            serde_json::from_str::<Value>(
                &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
            )
            .unwrap()
        };

        // Global effort wins even when per-model levels are supplied: the
        // catalog levels are cleared so Codex cannot apply a contradictory
        // per-model default behind the global key.
        let global = ProfileRuntimeSettings {
            default_thinking_level: Some("high".into()),
            model_thinking_levels: HashMap::from([
                ("gpt-5.1-codex".to_string(), "xhigh".to_string()),
                ("gpt-5-codex".to_string(), "low".to_string()),
            ]),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &global, &ctx)
            .unwrap();
        let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(toml.contains("model_reasoning_effort = \"high\""));
        let doc = catalog();
        assert!(doc["models"][0].get("default_reasoning_level").is_none());
        assert!(doc["models"][1].get("default_reasoning_level").is_none());

        // No global effort: the global key is removed and the per-model
        // levels are written into the catalog. A slug dropped back to
        // "follow global" loses its stale level.
        let per_model = ProfileRuntimeSettings {
            model_thinking_levels: HashMap::from([
                ("gpt-5.1-codex".to_string(), "xhigh".to_string()),
            ]),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &per_model, &ctx)
            .unwrap();
        let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(!toml.contains("model_reasoning_effort"));
        let doc = catalog();
        assert_eq!(doc["models"][0]["default_reasoning_level"], "xhigh");
        assert!(doc["models"][1].get("default_reasoning_level").is_none());
    }

    #[test]
    fn codex_runtime_settings_official_never_writes_per_model_catalog_fields() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(codex_dir.join("config.toml"), "model = \"gpt-5.1-codex\"\n").unwrap();
        let catalog_path = codex_dir.join("agent-panel-model-catalog.json");
        fs::write(
            &catalog_path,
            r#"{"models":[{"slug":"gpt-5.1-codex","default_reasoning_level":"low","auto_compact_token_limit":150000},{"slug":"gpt-5-codex"}]}"#,
        )
        .unwrap();
        let before = file_stamp(&catalog_path);

        let settings = ProfileRuntimeSettings {
            model_thinking_levels: HashMap::from([
                ("gpt-5.1-codex".to_string(), "xhigh".to_string()),
                ("gpt-5-codex".to_string(), "high".to_string()),
            ]),
            model_compact_overrides: HashMap::from([
                ("gpt-5.1-codex".to_string(), 200_000),
                ("gpt-5-codex".to_string(), 100_000),
            ]),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();

        // Official card: the catalog (including existing per-model thinking
        // and compact fields) stays byte- and mtime-identical; no new fields
        // are created on the model that had none.
        assert_eq!(file_stamp(&catalog_path), before);
        let doc: Value = serde_json::from_str(&fs::read_to_string(&catalog_path).unwrap()).unwrap();
        assert_eq!(doc["models"][0]["default_reasoning_level"], "low");
        assert_eq!(doc["models"][0]["auto_compact_token_limit"], 150_000);
        assert!(doc["models"][1].get("default_reasoning_level").is_none());
        assert!(doc["models"][1].get("auto_compact_token_limit").is_none());
    }

    #[test]
    fn codex_runtime_settings_updates_existing_catalog_and_official_cleanup() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "model = \"stale-third-party\"\n\n[agents]\ndefault_subagent_model = \"stale-sub\"\n\n[agents.web_researcher]\nmodel = \"keep\"\n",
        )
        .unwrap();
        fs::write(
            codex_dir.join("agent-panel-model-catalog.json"),
            r#"{"models":[{"slug":"gpt-5.1-codex","default_reasoning_level":"low"},{"slug":"gpt-5-codex","default_reasoning_level":"low"}]}"#,
        )
        .unwrap();

        // Catalog exists: per-model thinking / compact overrides update entries.
        let settings = ProfileRuntimeSettings {
            model_thinking_levels: HashMap::from([("gpt-5.1-codex".to_string(), "high".to_string())]),
            model_compact_overrides: HashMap::from([("gpt-5-codex".to_string(), 150_000)]),
            ..Default::default()
        };
        let ctx_third = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &settings, &ctx_third)
            .unwrap();
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(catalog["models"][0]["default_reasoning_level"], "high");
        assert_eq!(catalog["models"][1]["auto_compact_token_limit"], 150_000);
        // 写/删 semantics: the top-level `model` stays for a third-party
        // profile (no None-delete), but the [agents] subagent slot is cleared
        // when the setting is unset (contract: 写/删 default_subagent_model).
        let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(toml.contains("model = \"stale-third-party\""));
        assert!(!toml.contains("default_subagent_model"));
        assert!(toml.contains("[agents.web_researcher]"));

        // Official OAuth profile with no model settings: stale third-party
        // model keys are cleaned up; invalid effort values in the catalog are
        // ignored; the sibling [agents.web_researcher] table survives.
        let cleared = ProfileRuntimeSettings {
            model_thinking_levels: HashMap::from([
                ("gpt-5.1-codex".to_string(), "turbo".to_string()),
            ]),
            ..Default::default()
        };
        let ctx_official = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &cleared, &ctx_official)
            .unwrap();
        let toml = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(!toml.contains("model = \"stale-third-party\""));
        assert!(!toml.contains("default_subagent_model"));
        assert!(toml.contains("[agents.web_researcher]"));
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        // "turbo" is outside the whitelist: catalog entry unchanged.
        assert_eq!(catalog["models"][0]["default_reasoning_level"], "high");
        assert_eq!(catalog["models"][1]["auto_compact_token_limit"], 150_000);
        // auth.json untouched by both passes (still absent here).
        assert!(!codex_dir.join("auth.json").exists());
    }

    #[test]
    fn codex_runtime_settings_catalog_clears_stale_default_reasoning_level() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(codex_dir.join("config.toml"), "model = \"keep\"\n").unwrap();
        fs::write(
            codex_dir.join("agent-panel-model-catalog.json"),
            r#"{"models":[{"slug":"gpt-5.1-codex","default_reasoning_level":"low"},{"slug":"gpt-5-codex","default_reasoning_level":"low"}]}"#,
        )
        .unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };

        // gpt-5-codex was dropped back to "follow global": its stale
        // per-model reasoning level must not linger in the catalog.
        let settings = ProfileRuntimeSettings {
            model_thinking_levels: HashMap::from([
                ("gpt-5.1-codex".to_string(), "xhigh".to_string()),
            ]),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(catalog["models"][0]["default_reasoning_level"], "xhigh");
        assert!(catalog["models"][1].get("default_reasoning_level").is_none());

        // A slug still present in the snapshot but carrying a non-whitelisted
        // value keeps its existing entry (no removal), matching the official
        // cleanup semantics locked by
        // codex_runtime_settings_updates_existing_catalog_and_official_cleanup.
        let bogus = ProfileRuntimeSettings {
            model_thinking_levels: HashMap::from([
                ("gpt-5.1-codex".to_string(), "turbo".to_string()),
            ]),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &bogus, &ctx)
            .unwrap();
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(catalog["models"][0]["default_reasoning_level"], "xhigh");
        assert!(catalog["models"][1].get("default_reasoning_level").is_none());
    }

    #[test]
    fn codex_runtime_settings_third_party_clears_stale_auto_compact_limit() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(codex_dir.join("config.toml"), "model = \"keep\"\n").unwrap();
        fs::write(
            codex_dir.join("agent-panel-model-catalog.json"),
            r#"{"models":[{"slug":"gpt-5.1-codex","auto_compact_token_limit":999999},{"slug":"gpt-5-codex","auto_compact_token_limit":150000}]}"#,
        )
        .unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };

        // Third-party API profile: a slug absent from model_compact_overrides
        // loses its stale per-model limit; a slug still managed gets its
        // value updated.
        let settings = ProfileRuntimeSettings {
            model_compact_overrides: HashMap::from([("gpt-5-codex".to_string(), 120_000)]),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        assert!(catalog["models"][0].get("auto_compact_token_limit").is_none());
        assert_eq!(catalog["models"][1]["auto_compact_token_limit"], 120_000);

        // Fully clearing model_compact_overrides strips every stale per-model
        // limit on a third-party profile.
        CodexProvider
            .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
            .unwrap();
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        assert!(catalog["models"][0].get("auto_compact_token_limit").is_none());
        assert!(catalog["models"][1].get("auto_compact_token_limit").is_none());
    }

    #[test]
    fn codex_runtime_settings_enabled_models_rebuilds_catalog_in_place() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(codex_dir.join("config.toml"), "model = \"keep\"\n").unwrap();
        fs::write(
            codex_dir.join("agent-panel-model-catalog.json"),
            r#"{"models":[{"slug":"gpt-5.1-codex","display_name":"GPT-5.1 Codex","context_window":400000,"input_modalities":["text","image"],"supported_reasoning_levels":[{"effort":"high"}],"supports_parallel_tool_calls":false},{"slug":"gpt-5-codex","display_name":"GPT-5 Codex","context_window":272000}]}"#,
        )
        .unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let enabled = |ids: &[(&str, Option<&str>, Option<u64>)]| {
            Some(
                ids.iter()
                    .map(|(id, name, window)| RuntimeModelOption {
                        id: id.to_string(),
                        name: name.map(str::to_string),
                        context_window: *window,
                        reasoning_levels: None,
                    })
                    .collect::<Vec<_>>(),
            )
        };

        // Add a third model and keep the two existing ones, in snapshot order.
        // Existing entries keep their full original object; the new id gets a
        // canonical entry (display_name / context_window / full ladder).
        let add_third = ProfileRuntimeSettings {
            enabled_models: enabled(&[
                ("gpt-5.1-codex", None, None),
                ("brand-new-model", Some("Brand New"), Some(250_000)),
                ("gpt-5-codex", None, None),
            ]),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &add_third, &ctx)
            .unwrap();
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0]["slug"], "gpt-5.1-codex");
        // Original entry preserved verbatim (modalities / ladder / parallel).
        assert_eq!(models[0]["input_modalities"], serde_json::json!(["text", "image"]));
        assert_eq!(
            models[0]["supported_reasoning_levels"],
            serde_json::json!([{ "effort": "high" }])
        );
        assert_eq!(models[0]["supports_parallel_tool_calls"], false);
        assert_eq!(models[0]["context_window"], 400_000);
        // Snapshot order wins: brand-new-model sits at index 1.
        assert_eq!(models[1]["slug"], "brand-new-model");
        assert_eq!(models[1]["display_name"], "Brand New");
        assert_eq!(models[1]["context_window"], 250_000);
        assert_eq!(models[1]["priority"], 1001);
        assert!(models[1]["supported_reasoning_levels"].as_array().unwrap().len() > 1);
        assert_eq!(models[2]["slug"], "gpt-5-codex");
        assert_eq!(models[2]["context_window"], 272_000);

        // Drop gpt-5-codex: the rebuild removes it while the survivors keep
        // their entries, and the trailing per-slug override pass still runs.
        let drop_old = ProfileRuntimeSettings {
            enabled_models: enabled(&[
                ("gpt-5.1-codex", None, None),
                ("brand-new-model", None, None),
            ]),
            model_thinking_levels: HashMap::from([
                ("brand-new-model".to_string(), "xhigh".to_string()),
            ]),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &drop_old, &ctx)
            .unwrap();
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["slug"], "gpt-5.1-codex");
        assert_eq!(models[1]["slug"], "brand-new-model");
        assert_eq!(models[1]["default_reasoning_level"], "xhigh");

        // `enabled_models: None` keeps stage-027 behavior: no rebuild, no
        // add-back of the removed slug (existing catalog stays as-is).
        CodexProvider
            .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
            .unwrap();
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(catalog["models"].as_array().unwrap().len(), 2);

        // The rebuild is third-party-gated: an official OAuth profile with an
        // enabled_models snapshot must not touch the catalog shape.
        fs::write(
            codex_dir.join("agent-panel-model-catalog.json"),
            r#"{"models":[{"slug":"gpt-5.1-codex"},{"slug":"gpt-5-codex"}]}"#,
        )
        .unwrap();
        let ctx_official = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let official = ProfileRuntimeSettings {
            enabled_models: enabled(&[
                ("gpt-5.1-codex", None, None),
                ("gpt-5-codex", None, None),
                ("brand-new-model", None, None),
            ]),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &official, &ctx_official)
            .unwrap();
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        let slugs: Vec<&str> = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, vec!["gpt-5.1-codex", "gpt-5-codex"]);
        // auth.json is never touched by the config channel.
        assert!(!codex_dir.join("auth.json").exists());
    }

    #[test]
    fn codex_third_party_api_key_clears_stale_env_key_and_defaults_requires_openai_auth() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        // Old config.toml residue: the same provider block still carries the
        // default env_key (and requires_openai_auth) from earlier releases.
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"kimi\"\n\n[model_providers.kimi]\nname = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\nwire_api = \"responses\"\nenv_key = \"OPENAI_API_KEY\"\nrequires_openai_auth = true\n",
        )
        .unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-kimi-test-0001".into()),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            ..Default::default()
        };

        let provider = CodexProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let doc = fs::read_to_string(codex_dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let p_tbl = doc["model_providers"]["kimi"].as_table().unwrap();
        // Stale default env_key must be removed, not defaulted (I-068: Codex
        // 0.170+ rejects third-party providers carrying env_key).
        assert!(p_tbl.get("env_key").is_none());
        assert_eq!(
            p_tbl["experimental_bearer_token"].as_str(),
            Some("sk-kimi-test-0001")
        );
        assert_eq!(p_tbl["requires_openai_auth"].as_bool(), Some(false));

        // auth.json key-name fallback (OPENAI_API_KEY) stays untouched by this
        // repair (contract red line).
        let auth: Value =
            serde_json::from_str(&fs::read_to_string(codex_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["OPENAI_API_KEY"], "sk-kimi-test-0001");
    }

    #[test]
    fn codex_explicit_env_key_and_requires_openai_auth_win_over_defaults() {
        // (a) Explicit codexEnvKey: env_key written verbatim, the inline
        // bearer token is REMOVED (I-080 mutual exclusion), and the
        // requires_openai_auth default is NOT injected (default applies only
        // when codexEnvKey is unset).
        let payload = SecretPayload {
            api_key: Some("sk-kimi-explicit-0002".into()),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            provider_options: HashMap::from([("codexEnvKey".into(), "KIMI_API_KEY".into())]),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(None, &payload).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        let p_tbl = doc["model_providers"]["custom"].as_table().unwrap();
        assert_eq!(p_tbl["env_key"].as_str(), Some("KIMI_API_KEY"));
        assert!(p_tbl.get("requires_openai_auth").is_none());
        assert!(p_tbl.get("experimental_bearer_token").is_none());

        // (b) No codexEnvKey + explicit codexRequiresOpenaiAuth = "true": the
        // explicit value wins, stale env_key is still removed, and the inline
        // bearer token is written.
        let existing = "model_provider = \"kimi\"\n\n[model_providers.kimi]\nname = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\nenv_key = \"OPENAI_API_KEY\"\n";
        let payload_true = SecretPayload {
            api_key: Some("sk-kimi-explicit-0003".into()),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            provider_options: HashMap::from([(
                "codexRequiresOpenaiAuth".into(),
                "true".into(),
            )]),
            ..Default::default()
        };
        let merged_true =
            CodexProvider::merge_config_toml(Some(existing), &payload_true).unwrap();
        let doc_true = merged_true.parse::<DocumentMut>().unwrap();
        let p_tbl_true = doc_true["model_providers"]["kimi"].as_table().unwrap();
        assert!(p_tbl_true.get("env_key").is_none());
        assert_eq!(p_tbl_true["requires_openai_auth"].as_bool(), Some(true));
        assert_eq!(
            p_tbl_true["experimental_bearer_token"].as_str(),
            Some("sk-kimi-explicit-0003")
        );
    }

    #[test]
    fn codex_no_api_key_neither_writes_nor_removes_env_key() {
        // No codexEnvKey and no api_key: env_key residue is neither written
        // nor removed, and no requires_openai_auth default is injected.
        let existing = "model_provider = \"kimi\"\n\n[model_providers.kimi]\nname = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\nenv_key = \"OPENAI_API_KEY\"\n";
        let payload = SecretPayload {
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        let p_tbl = doc["model_providers"]["kimi"].as_table().unwrap();
        assert_eq!(p_tbl["env_key"].as_str(), Some("OPENAI_API_KEY"));
        assert!(p_tbl.get("requires_openai_auth").is_none());
        assert!(p_tbl.get("experimental_bearer_token").is_none());
    }

    /// I-080：显式 codexEnvKey 时 `env_key` 与 `experimental_bearer_token`
    /// 严格互斥 —— 旧卡残留的内联 bearer token 必须被移除而非并存；
    /// 无显式 codexEnvKey 时行为不变（env_key 被清、bearer 内联写入）。
    #[test]
    fn codex_explicit_env_key_removes_stale_bearer_residue() {
        let existing = "model_provider = \"kimi\"\n\n[model_providers.kimi]\nname = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\nwire_api = \"responses\"\nenv_key = \"OPENAI_API_KEY\"\nexperimental_bearer_token = \"sk-stale-0001\"\n";
        let payload = SecretPayload {
            api_key: Some("sk-kimi-switch-0002".into()),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            provider_options: HashMap::from([("codexEnvKey".into(), "KIMI_API_KEY".into())]),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        let p_tbl = doc["model_providers"]["kimi"].as_table().unwrap();
        assert_eq!(p_tbl["env_key"].as_str(), Some("KIMI_API_KEY"));
        assert!(p_tbl.get("experimental_bearer_token").is_none(), "stale inline bearer must go");

        // 对照：无显式 codexEnvKey → bearer 内联写入（既有行为不变）。
        let payload_bearer = SecretPayload {
            api_key: Some("sk-kimi-switch-0003".into()),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            ..Default::default()
        };
        let merged_bearer =
            CodexProvider::merge_config_toml(Some(existing), &payload_bearer).unwrap();
        let doc_bearer = merged_bearer.parse::<DocumentMut>().unwrap();
        let p_tbl_bearer = doc_bearer["model_providers"]["kimi"].as_table().unwrap();
        assert!(p_tbl_bearer.get("env_key").is_none());
        assert_eq!(
            p_tbl_bearer["experimental_bearer_token"].as_str(),
            Some("sk-kimi-switch-0003")
        );
    }

    /// I-080：每条生成的模型目录对象都是 `base_instructions: ""`（不再覆盖
    /// Codex 原生 system prompt）+ `apply_patch_tool_type: "freeform"`。
    #[test]
    fn codex_catalog_entries_are_freeform_with_empty_base_instructions() {
        let configs = json!([
            { "id": "kimi-k3", "reasoningLevels": ["low", "high"] },
            { "id": "kimi-k3-256k", "contextWindow": 262144, "reasoningLevels": [] }
        ]);
        let payload = SecretPayload {
            api_key: Some("sk-kimi-catalog-0004".into()),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            provider_options: HashMap::from([(
                "codexModelConfigs".to_string(),
                configs.to_string(),
            )]),
            ..Default::default()
        };
        let bytes = CodexProvider::build_codex_model_catalog_json(&payload).unwrap();
        let catalog: Value = serde_json::from_slice(&bytes).unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        for model in models {
            assert_eq!(model["base_instructions"], "");
            assert_eq!(model["apply_patch_tool_type"], "freeform");
        }
    }

    /// I-080：Kimi Coding 端点默认 `web_search = "live"`；显式
    /// codexWebSearch 仍优先（enabled → 键不落盘）；GLM 厂商默认
    /// `disabled` 不回退。
    #[test]
    fn codex_kimi_coding_defaults_web_search_live_and_explicit_wins() {
        let live = |base_url: &str| {
            let payload = SecretPayload {
                api_key: Some("sk-kimi-search-0005".into()),
                base_url: Some(base_url.into()),
                model: Some("kimi-for-coding".into()),
                ..Default::default()
            };
            CodexProvider::merge_config_toml(None, &payload).unwrap()
        };
        assert!(live("https://api.kimi.com/coding/v1").contains("web_search = \"live\""));
        assert!(live("https://api.kimi.ai/coding/v1").contains("web_search = \"live\""));

        // 显式 codexWebSearch 优先：Kimi 主机上 enabled → 键不落盘。
        let payload_enabled = SecretPayload {
            api_key: Some("sk-kimi-search-0006".into()),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            provider_options: HashMap::from([("codexWebSearch".into(), "enabled".into())]),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml(None, &payload_enabled).unwrap();
        assert!(!merged.contains("web_search"), "explicit enabled must suppress the default");

        // GLM 厂商默认仍是 disabled（不回退到 live）。
        let payload_glm = SecretPayload {
            api_key: Some("sk-glm-search-0007".into()),
            base_url: Some("https://open.bigmodel.cn/api/v1".into()),
            model: Some("glm-5.3".into()),
            ..Default::default()
        };
        let merged_glm = CodexProvider::merge_config_toml(None, &payload_glm).unwrap();
        assert!(merged_glm.contains("web_search = \"disabled\""));
        assert!(!merged_glm.contains("web_search = \"live\""));
    }

    /// I-080：生成了 model_catalog_json 且未显式 codexContextWindow 时，
    /// 残留的顶层 `model_context_window` 被清除（避免把 256K 模型拉成 1M）；
    /// 显式 codexContextWindow 时键保留。
    #[test]
    fn codex_catalog_clears_stale_top_level_model_context_window() {
        let existing = "model_context_window = 1000000\nmodel_provider = \"kimi\"\n";
        let payload = SecretPayload {
            api_key: Some("sk-kimi-window-0008".into()),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            provider_options: HashMap::from([(
                "codexModelConfigs".to_string(),
                json!([{ "id": "kimi-k3-256k", "contextWindow": 262144 }]).to_string(),
            )]),
            ..Default::default()
        };
        let merged = CodexProvider::merge_config_toml_with_catalog(
            Some(existing),
            &payload,
            Some(Path::new("/tmp/s053-catalog.json")),
        )
        .unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        assert!(doc.get("model_context_window").is_none());
        assert_eq!(
            doc["model_catalog_json"].as_str(),
            Some("/tmp/s053-catalog.json")
        );

        // 显式 codexContextWindow → 顶层键保留（键不存在时不凭空生成）。
        let payload_explicit = SecretPayload {
            provider_options: HashMap::from([
                (
                    "codexModelConfigs".to_string(),
                    json!([{ "id": "kimi-k3-256k" }]).to_string(),
                ),
                ("codexContextWindow".to_string(), "1000000".to_string()),
            ]),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            ..Default::default()
        };
        let merged_keep = CodexProvider::merge_config_toml_with_catalog(
            Some(existing),
            &payload_explicit,
            Some(Path::new("/tmp/s053-catalog.json")),
        )
        .unwrap();
        assert_eq!(
            merged_keep
                .parse::<DocumentMut>()
                .unwrap()
                .get("model_context_window")
                .and_then(|v| v.as_integer()),
            Some(1000000)
        );

        // 无目录生成（catalog_path = None）→ 残留键不被触碰。
        let merged_no_catalog = CodexProvider::merge_config_toml_with_catalog(
            Some(existing),
            &payload,
            None,
        )
        .unwrap();
        assert_eq!(
            merged_no_catalog
                .parse::<DocumentMut>()
                .unwrap()
                .get("model_context_window")
                .and_then(|v| v.as_integer()),
            Some(1000000)
        );
    }

    /// I-087：假 /proc 单测（零真实进程副作用）——同 `CODEX_HOME` 的
    /// `codex app-server --managed-daemon` 命中；`self_pid` 与非 PID 目录跳过。
    #[test]
    fn find_codex_managed_daemon_pids_matches_same_codex_home_daemon() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let target_home = tmp.path().join("instances").join("codex-iso-1");
        fs::create_dir_all(&target_home).unwrap();
        let daemon_dir = proc_root.join("4242");
        fs::create_dir_all(&daemon_dir).unwrap();
        fs::write(
            daemon_dir.join("cmdline"),
            b"/usr/local/bin/codex\0app-server\0--managed-daemon\0",
        )
        .unwrap();
        fs::write(
            daemon_dir.join("environ"),
            format!("PATH=/usr/bin\0CODEX_HOME={}\0", target_home.display()).as_bytes(),
        )
        .unwrap();

        let self_pid = std::process::id();
        let self_dir = proc_root.join(self_pid.to_string());
        fs::create_dir_all(&self_dir).unwrap();
        fs::write(self_dir.join("cmdline"), b"codex\0app-server\0--managed-daemon\0").unwrap();
        fs::write(
            self_dir.join("environ"),
            format!("CODEX_HOME={}\0", target_home.display()).as_bytes(),
        )
        .unwrap();
        // 非 PID 目录一律忽略
        fs::write(proc_root.join("notapid"), b"").unwrap();

        let default_home = tmp.path().join("home").join(".codex");
        let pids = find_codex_managed_daemon_pids(&proc_root, &target_home, &default_home, self_pid);
        assert_eq!(
            pids,
            vec![4242],
            "仅命中同 CODEX_HOME 的 managed-daemon，self_pid 必须跳过"
        );
    }

    /// I-087：交互式 `codex`（无 `app-server --managed-daemon` 参数）与缺失任
    /// 一 token 的变体一律不匹配，绝不误伤交互式主会话。
    #[test]
    fn find_codex_managed_daemon_pids_skips_interactive_codex() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        fs::create_dir_all(&proc_root).unwrap();
        let target_home = tmp.path().join("home").join(".codex");
        fs::create_dir_all(&target_home).unwrap();
        for (pid, cmdline) in [
            (4310u32, &b"codex\0"[..]),
            (4311, &b"codex\0--resume\0sess-1\0"[..]),
            (4312, &b"/usr/local/bin/codex\0app-server\0"[..]),
            (4313, &b"/usr/local/bin/codex\0--managed-daemon\0"[..]),
            (4314, &b"codexmancer\0app-server\0--managed-daemon\0"[..]),
        ] {
            let dir = proc_root.join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cmdline"), cmdline).unwrap();
        }
        let pids = find_codex_managed_daemon_pids(
            &proc_root,
            &target_home,
            &target_home,
            std::process::id(),
        );
        assert!(
            pids.is_empty(),
            "交互式 codex 与缺 token 变体一律跳过: {pids:?}"
        );
    }

    /// I-087：异 `CODEX_HOME` 的 managed-daemon 不命中（绝不误杀其他隔离
    /// 目录或宿主机默认目录的 daemon）。
    #[test]
    fn find_codex_managed_daemon_pids_skips_other_codex_home_daemon() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let target_home = tmp.path().join("instances").join("codex-iso-3");
        let other_home = tmp.path().join("instances").join("codex-iso-other");
        fs::create_dir_all(&other_home).unwrap();
        let daemon_dir = proc_root.join("4244");
        fs::create_dir_all(&daemon_dir).unwrap();
        fs::write(
            daemon_dir.join("cmdline"),
            b"codex\0app-server\0--managed-daemon\0",
        )
        .unwrap();
        fs::write(
            daemon_dir.join("environ"),
            format!("CODEX_HOME={}\0", other_home.display()).as_bytes(),
        )
        .unwrap();
        let default_home = tmp.path().join("home").join(".codex");
        let pids = find_codex_managed_daemon_pids(&proc_root, &target_home, &default_home, std::process::id());
        assert!(pids.is_empty(), "异 CODEX_HOME daemon 必须跳过: {pids:?}");
    }

    /// I-087：未设/空 `CODEX_HOME` 归默认目录（target == default 时命中；
    /// target 为隔离目录时绝不误收默认目录 daemon；`self_pid` 跳过）。
    #[test]
    fn find_codex_managed_daemon_pids_defaults_unset_codex_home_to_default_dir() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let default_home = tmp.path().join("home").join(".codex");
        fs::create_dir_all(&default_home).unwrap();
        for (pid, environ) in [
            (4242u32, &b"PATH=/usr/bin\0"[..]),
            (4243, &b"CODEX_HOME=\0PATH=/usr/bin\0"[..]),
        ] {
            let dir = proc_root.join(pid.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cmdline"), b"codex\0app-server\0--managed-daemon\0").unwrap();
            fs::write(dir.join("environ"), environ).unwrap();
        }

        let self_pid = std::process::id();
        let self_dir = proc_root.join(self_pid.to_string());
        fs::create_dir_all(&self_dir).unwrap();
        fs::write(self_dir.join("cmdline"), b"codex\0app-server\0--managed-daemon\0").unwrap();

        // target == default：未设/空 CODEX_HOME 的 daemon 归默认目录命中（self_pid 除外）
        let mut pids =
            find_codex_managed_daemon_pids(&proc_root, &default_home, &default_home, self_pid);
        pids.sort_unstable();
        assert_eq!(
            pids,
            vec![4242, 4243],
            "未设/空 CODEX_HOME 归默认目录，self_pid 跳过"
        );

        // target 为隔离目录：默认目录 daemon 绝不误收
        let iso = tmp.path().join("instances").join("codex-iso-4");
        fs::create_dir_all(&iso).unwrap();
        let pids = find_codex_managed_daemon_pids(&proc_root, &iso, &default_home, self_pid);
        assert!(pids.is_empty(), "默认目录 daemon 绝不误收: {pids:?}");
    }

    #[test]
    fn find_codex_managed_daemon_pids_skips_private_pane_app_server_without_managed_daemon() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let target_home = tmp.path().join("codex-home");
        fs::create_dir_all(&target_home).unwrap();

        let priv_dir = proc_root.join("5101");
        fs::create_dir_all(&priv_dir).unwrap();
        fs::write(
            priv_dir.join("cmdline"),
            b"codex\0app-server\0--listen\0unix:///tmp/codex-pane-x/codex.sock\0",
        )
        .unwrap();
        fs::write(
            priv_dir.join("environ"),
            format!("CODEX_HOME={}\0", target_home.display()),
        )
        .unwrap();

        let daemon_dir = proc_root.join("5102");
        fs::create_dir_all(&daemon_dir).unwrap();
        fs::write(
            daemon_dir.join("cmdline"),
            b"codex\0app-server\0--managed-daemon\0",
        )
        .unwrap();
        fs::write(
            daemon_dir.join("environ"),
            format!("CODEX_HOME={}\0", target_home.display()),
        )
        .unwrap();

        let pids = find_codex_managed_daemon_pids(
            &proc_root,
            &target_home,
            &target_home,
            std::process::id(),
        );
        assert_eq!(
            pids,
            vec![5102],
            "私有 pane app-server（无 --managed-daemon）绝不能被当成全局 daemon 误杀"
        );
    }
    /// D-017 S3：零拷贝卡 prepare_isolated_dir 只回 CODEX_HOME/BYPASS 目录环境、
    /// 绝不拷 auth.json/config.toml 进 instances/，并确保固定账号目录骨架。
    #[test]
    fn codex_zero_copy_prepare_returns_account_dir_env_without_copying_secrets() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("auth.json"),
            r#"{"tokens":{"access_token":"secret-access"}}"#,
        )
        .unwrap();
        let account_dir = tmp.path().join("accounts").join("codex-sub");

        let payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst");
        let env = CodexProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        assert_eq!(
            env.get("CODEX_HOME").map(String::as_str),
            Some(account_dir.to_str().unwrap()),
        );
        assert_eq!(env.get("CODEX_SHIM_BYPASS").map(String::as_str), Some("1"));
        assert!(account_dir.is_dir(), "固定账号目录骨架必须已确保");
        // 零拷贝红线：instances/ 内绝不能有任何凭据/配置拷贝。
        assert!(!inst_dir.join("auth.json").exists());
        assert!(!inst_dir.join("config.toml").exists());
    }

    /// D-017 S3：check_payload 只读检查账号目录 auth.json 登录态（零网络）；
    /// 缺失时给出「待原生 CLI 登录」引导。
    #[test]
    fn codex_zero_copy_check_reads_account_dir_auth_readonly() {
        let tmp = tempdir().unwrap();
        let account_dir = tmp.path().join("codex-sub");
        fs::create_dir_all(&account_dir).unwrap();
        let payload_with = || SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };

        let pending = CodexProvider.check_payload(&payload_with());
        assert!(!pending.ok);
        assert!(
            pending.message.contains("待原生 CLI 登录"),
            "{}",
            pending.message
        );

        fs::write(
            account_dir.join("auth.json"),
            r#"{"tokens":{"access_token":"tok","refresh_token":"rt"}}"#,
        )
        .unwrap();
        let ok = CodexProvider.check_payload(&payload_with());
        assert!(ok.ok);
        assert_eq!(ok.status, "valid");
        assert_eq!(
            ok.details.get("accountDir").map(String::as_str),
            Some(account_dir.to_str().unwrap())
        );
    }
    /// S3 返工项 2：宿主默认哨兵卡 check_payload_with_home 沿面板 user_home
    /// 只读检查 `~/.codex/auth.json`（绝不猜进程 HOME）。
    #[test]
    fn codex_check_with_home_resolves_host_default_sentinel() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let sentinel_payload = || SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL.to_string(),
            )]),
            ..Default::default()
        };

        let pending = CodexProvider.check_payload_with_home(&sentinel_payload(), &home);
        assert!(!pending.ok);
        assert!(
            pending.message.contains("待原生 CLI 登录"),
            "{}",
            pending.message
        );

        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex").join("auth.json"),
            r#"{"tokens":{"access_token":"tok"}}"#,
        )
        .unwrap();
        let ok = CodexProvider.check_payload_with_home(&sentinel_payload(), &home);
        assert!(ok.ok);
        assert_eq!(ok.status, "valid");
        assert_eq!(
            ok.details.get("accountDir").map(String::as_str),
            Some(home.join(".codex").to_str().unwrap())
        );
    }

    /// Stage-062 (I-099) S4 wiring primitive: `apply_runtime_settings_to_dir`
    /// targets `<dir>/config.toml`, returns false and creates nothing when
    /// nothing changes, returns true and writes the config when a setting
    /// lands; `auth.json` stays untouched and the daemon cleanup is a no-op
    /// under test builds.
    #[test]
    fn codex_apply_runtime_settings_to_dir_targets_dir_config_toml() {
        let tmp = tempdir().unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };

        // Nothing to change, no file: Ok(false), nothing created.
        let empty_dir = tmp.path().join("empty");
        fs::create_dir_all(&empty_dir).unwrap();
        let changed = CodexProvider::apply_runtime_settings_to_dir(
            &empty_dir,
            &ProfileRuntimeSettings::default(),
            &ctx,
            Path::new(""),
        )
        .unwrap();
        assert!(!changed);
        assert!(!empty_dir.join("config.toml").exists());

        // A setting lands: written into `<dir>/config.toml`; auth.json is
        // byte-identical; daemon cleanup is inert under test builds.
        let dir = tmp.path().join("acct");
        fs::create_dir_all(&dir).unwrap();
        let auth_bytes = br#"{"tokens":{"access_token":"tok"}}"#;
        fs::write(dir.join("auth.json"), auth_bytes).unwrap();
        let changed = CodexProvider::apply_runtime_settings_to_dir(
            &dir,
            &ProfileRuntimeSettings {
                subagent_model: Some("gpt-5.2".into()),
                subagent_thinking_level: Some("high".into()),
                ..Default::default()
            },
            &ctx,
            Path::new(""),
        )
        .unwrap();
        assert!(changed);
        let doc = fs::read_to_string(dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        let agents = doc["agents"].as_table().unwrap();
        assert_eq!(agents["default_subagent_model"].as_str(), Some("gpt-5.2"));
        assert_eq!(
            agents["default_subagent_reasoning_effort"].as_str(),
            Some("high")
        );
        assert_eq!(fs::read(dir.join("auth.json")).unwrap(), auth_bytes);
    }

    /// D-021：`apply_to_dir` 只写目标目录（宿主默认或共享 API 副本目录），
    /// 绝不写宿主默认目录；`default_codex_home = Path::new("")` 时绝不误杀
    /// 宿主默认 daemon。
    #[test]
    fn codex_apply_to_dir_targets_dir_and_never_touches_host() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_codex = home.join(".codex");
        fs::create_dir_all(&host_codex).unwrap();
        fs::write(
            host_codex.join("auth.json"),
            r#"{"tokens":{"access_token":"oauth-stub"},"auth_mode":"chatgpt"}"#,
        )
        .unwrap();
        fs::write(host_codex.join("config.toml"), "sandbox_mode = \"read-only\"\n").unwrap();
        let host_auth_before = file_stamp(&host_codex.join("auth.json"));
        let host_config_before = file_stamp(&host_codex.join("config.toml"));

        let api_shared = tmp.path().join("data/accounts/codex/api-shared");
        let payload = SecretPayload {
            api_key: Some("test-key-073".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            model: Some("gpt-5-codex".into()),
            ..Default::default()
        };
        let touched = CodexProvider
            .apply_to_dir(&api_shared, &payload, Path::new(""))
            .unwrap();

        // 全部落盘在 api-shared。
        assert!(touched.contains(&api_shared.join("auth.json")));
        assert!(touched.contains(&api_shared.join("config.toml")));
        let auth: Value =
            serde_json::from_str(&fs::read_to_string(api_shared.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["OPENAI_API_KEY"], "test-key-073");
        let toml_after = fs::read_to_string(api_shared.join("config.toml")).unwrap();
        assert!(toml_after.contains("https://relay.example.com/v1"));
        // 宿主默认目录字节 + mtime 100% 零改动。
        assert_eq!(file_stamp(&host_codex.join("auth.json")), host_auth_before);
        assert_eq!(
            file_stamp(&host_codex.join("config.toml")),
            host_config_before
        );
    }

    #[test]
    fn opencode_go_upgrades_legacy_chat_wire_api_to_responses() {
        let mut provider_options = HashMap::new();
        provider_options.insert("codexModelProvider".into(), "opencode-go".into());
        provider_options.insert("codexWireApi".into(), "chat".into());
        provider_options.insert("presetId".into(), "opencode-go".into());

        let payload = SecretPayload {
            api_key: Some("sk-ocg-0140".into()),
            base_url: Some("https://opencode.ai/zen/go/v1".into()),
            model: Some("deepseek-v4.1-flash".into()),
            provider_options,
            ..Default::default()
        };

        let existing = r#"
[model_providers.opencode_go]
name = "opencode-go"
base_url = "https://opencode.ai/zen/go/v1"
wire_api = "chat"
"#;
        let toml_after = CodexProvider::merge_config_toml(Some(existing), &payload).unwrap();
        let doc = toml_after.parse::<DocumentMut>().unwrap();
        let p_tbl = doc["model_providers"]["opencode_go"]
            .as_table()
            .unwrap();
        assert_eq!(p_tbl["wire_api"].as_str(), Some("responses"));
        assert!(!toml_after.contains(r#"wire_api = "chat""#));
    }

    fn codex_collect_symlinks(root: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                out.push(path);
            } else if meta.is_dir() {
                codex_collect_symlinks(&path, out);
            }
        }
    }

    /// Stage-094 (S4a)：API 卡 `full_copy=true` vs `full_copy=false` 对比 ——
    /// 会话数据建空、配置实体复制、auth.json 只含卡片自身 key、旧软链安全摘除。
    #[test]
    fn codex_full_copy_api_card_materializes_config_and_empties_session_data() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_codex = home.join(".codex");
        fs::create_dir_all(host_codex.join("sessions")).unwrap();
        fs::create_dir_all(host_codex.join("sqlite")).unwrap();
        fs::create_dir_all(host_codex.join("shell_snapshots")).unwrap();
        fs::create_dir_all(host_codex.join("rules")).unwrap();
        fs::create_dir_all(host_codex.join("skills")).unwrap();
        fs::create_dir_all(host_codex.join("agents")).unwrap();
        fs::write(host_codex.join("sessions").join("rollout-1.jsonl"), "{}\n").unwrap();
        fs::write(host_codex.join("sqlite").join("state.db"), b"db").unwrap();
        fs::write(host_codex.join("shell_snapshots").join("snap.sh"), "#!/bin/sh\n").unwrap();
        fs::write(host_codex.join("history.jsonl"), "host-history\n").unwrap();
        fs::write(host_codex.join("AGENTS.md"), "# host agents\n").unwrap();
        fs::write(host_codex.join("rules").join("rule-a.md"), "rule-body\n").unwrap();
        fs::write(host_codex.join("skills").join("SKILL.md"), "skill-body\n").unwrap();
        fs::write(host_codex.join("agents").join("agent.md"), "agent-body\n").unwrap();
        fs::write(host_codex.join("hooks.json"), "{\"hook\":1}").unwrap();
        fs::write(
            host_codex.join("auth.json"),
            r#"{"tokens":{"access_token":"host-secret"}}"#,
        )
        .unwrap();
        fs::write(host_codex.join("config.toml"), "model = \"host-model\"\n").unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-openai-test".into()),
            ..Default::default()
        };

        // 旧路（full_copy=false）：原有浅软链行为。
        let inst_shallow = tmp.path().join("inst-shallow");
        let shallow_env = CodexProvider
            .prepare_isolated_dir_with_options(
                &inst_shallow,
                &home,
                &payload,
                IsolatedDirOptions { full_copy: false },
            )
            .unwrap();
        assert_eq!(
            shallow_env.get("CODEX_HOME").map(String::as_str),
            Some(inst_shallow.to_string_lossy().as_ref())
        );
        #[cfg(unix)]
        for item in ["sessions", "history.jsonl", "sqlite"] {
            assert!(
                fs::symlink_metadata(inst_shallow.join(item))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{item} must stay a symlink on the legacy path"
            );
        }

        // 新路（full_copy=true），并预置旧软链模拟升级。
        let inst_full = tmp.path().join("inst-full");
        fs::create_dir_all(&inst_full).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(host_codex.join("sessions"), inst_full.join("sessions"))
                .unwrap();
            std::os::unix::fs::symlink(host_codex.join("AGENTS.md"), inst_full.join("AGENTS.md"))
                .unwrap();
        }
        let full_env = CodexProvider
            .prepare_isolated_dir_with_options(
                &inst_full,
                &home,
                &payload,
                IsolatedDirOptions { full_copy: true },
            )
            .unwrap();
        assert_eq!(
            full_env.get("CODEX_HOME").map(String::as_str),
            Some(inst_full.to_string_lossy().as_ref())
        );
        assert_eq!(
            full_env.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-openai-test")
        );

        // 会话数据：空真实目录 / 空真实文件。
        for item in ["sessions", "sqlite", "shell_snapshots"] {
            let path = inst_full.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{item} must be a real dir");
            assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{item} must be empty");
        }
        let history = inst_full.join("history.jsonl");
        let hist_meta = fs::symlink_metadata(&history).unwrap();
        assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
        assert_eq!(fs::metadata(&history).unwrap().len(), 0);

        // 配置类：真实副本。
        let agents_md = inst_full.join("AGENTS.md");
        assert!(!fs::symlink_metadata(&agents_md).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&agents_md).unwrap(), "# host agents\n");
        assert_eq!(
            fs::read_to_string(inst_full.join("rules").join("rule-a.md")).unwrap(),
            "rule-body\n"
        );
        assert_eq!(
            fs::read_to_string(inst_full.join("skills").join("SKILL.md")).unwrap(),
            "skill-body\n"
        );
        assert_eq!(
            fs::read_to_string(inst_full.join("agents").join("agent.md")).unwrap(),
            "agent-body\n"
        );
        assert_eq!(
            fs::read_to_string(inst_full.join("hooks.json")).unwrap(),
            "{\"hook\":1}"
        );

        // auth.json 仅含卡片自身 key，绝不复制宿主凭据；config.toml 真实文件。
        let auth_raw = fs::read_to_string(inst_full.join("auth.json")).unwrap();
        assert!(!fs::symlink_metadata(inst_full.join("auth.json"))
            .unwrap()
            .file_type()
            .is_symlink());
        let auth: Value = serde_json::from_str(&auth_raw).unwrap();
        assert_eq!(auth["OPENAI_API_KEY"], "sk-openai-test");
        assert!(!auth_raw.contains("host-secret"));
        assert!(!fs::symlink_metadata(inst_full.join("config.toml"))
            .unwrap()
            .file_type()
            .is_symlink());

        // 副本树零指向宿主 `.codex` 的软链；宿主数据原样。
        #[cfg(unix)]
        {
            let mut links = Vec::new();
            codex_collect_symlinks(&inst_full, &mut links);
            let host_canonical = fs::canonicalize(&host_codex).unwrap();
            for link in &links {
                let target = fs::read_link(link).unwrap();
                let resolved = if target.is_absolute() {
                    target
                } else {
                    link.parent().unwrap().join(target)
                };
                let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
                assert!(
                    !canonical.starts_with(&host_canonical),
                    "symlink {} must not point into host .codex",
                    link.display()
                );
            }
        }
        assert_eq!(
            fs::read_to_string(host_codex.join("auth.json")).unwrap(),
            r#"{"tokens":{"access_token":"host-secret"}}"#
        );
        assert_eq!(
            fs::read_to_string(host_codex.join("sessions").join("rollout-1.jsonl")).unwrap(),
            "{}\n"
        );
        assert_eq!(
            fs::read_to_string(host_codex.join("sqlite").join("state.db")).unwrap(),
            "db"
        );
        assert_eq!(
            fs::read_to_string(host_codex.join("AGENTS.md")).unwrap(),
            "# host agents\n"
        );
    }

    /// Stage-094 (S4a)：零拷贝账号卡 full_copy 走
    /// `account_dirs::ensure_account_dir_full_copy_skeleton` —— 配置实体复制、
    /// 会话数据建空、auth.json 绝不落副本、config.toml 一次性真实种子。
    #[test]
    fn codex_full_copy_zero_copy_account_card_materializes_skeleton() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_codex = home.join(".codex");
        fs::create_dir_all(host_codex.join("sessions")).unwrap();
        fs::create_dir_all(host_codex.join("sqlite")).unwrap();
        fs::create_dir_all(host_codex.join("shell_snapshots")).unwrap();
        fs::create_dir_all(host_codex.join("rules")).unwrap();
        fs::create_dir_all(host_codex.join("skills")).unwrap();
        fs::create_dir_all(host_codex.join("agents")).unwrap();
        fs::write(host_codex.join("sessions").join("rollout-1.jsonl"), "{}\n").unwrap();
        fs::write(host_codex.join("sqlite").join("state.db"), b"db").unwrap();
        fs::write(host_codex.join("history.jsonl"), "host-history\n").unwrap();
        fs::write(host_codex.join("AGENTS.md"), "# host agents\n").unwrap();
        fs::write(host_codex.join("rules").join("rule-a.md"), "rule-body\n").unwrap();
        fs::write(host_codex.join("skills").join("SKILL.md"), "skill-body\n").unwrap();
        fs::write(host_codex.join("agents").join("agent.md"), "agent-body\n").unwrap();
        fs::write(host_codex.join("hooks.json"), "{\"hook\":1}").unwrap();
        fs::write(
            host_codex.join("auth.json"),
            r#"{"tokens":{"access_token":"host-secret"}}"#,
        )
        .unwrap();
        fs::write(host_codex.join("config.toml"), "model = \"host-model\"\n").unwrap();

        let data_dir = tmp.path().join("data");
        let account_dir = data_dir.join("accounts").join("codex").join("account-abcd1234");
        let payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let inst = tmp.path().join("inst-account");
        let env = CodexProvider
            .prepare_isolated_dir_with_options(
                &inst,
                &home,
                &payload,
                IsolatedDirOptions { full_copy: true },
            )
            .unwrap();

        assert_eq!(
            env.get("CODEX_HOME").map(String::as_str),
            Some(account_dir.to_string_lossy().as_ref())
        );
        assert_eq!(env.get("CODEX_SHIM_BYPASS").map(String::as_str), Some("1"));
        // 会话数据建空。
        for item in ["sessions", "sqlite", "shell_snapshots"] {
            let path = account_dir.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{item} must be real");
            assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{item} must be empty");
        }
        let history = account_dir.join("history.jsonl");
        let hist_meta = fs::symlink_metadata(&history).unwrap();
        assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
        assert_eq!(fs::metadata(&history).unwrap().len(), 0);
        // 配置实体复制。
        assert_eq!(
            fs::read_to_string(account_dir.join("AGENTS.md")).unwrap(),
            "# host agents\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("rules").join("rule-a.md")).unwrap(),
            "rule-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("skills").join("SKILL.md")).unwrap(),
            "skill-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("agents").join("agent.md")).unwrap(),
            "agent-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("hooks.json")).unwrap(),
            "{\"hook\":1}"
        );
        // 核心凭据绝不落副本；config.toml 一次性真实种子（不软链）。
        assert!(fs::symlink_metadata(account_dir.join("auth.json")).is_err());
        let config = account_dir.join("config.toml");
        let config_meta = fs::symlink_metadata(&config).unwrap();
        assert!(config_meta.is_file() && !config_meta.file_type().is_symlink());
        assert_eq!(fs::read_to_string(&config).unwrap(), "model = \"host-model\"\n");
        // 副本顶层零指向宿主 `.codex` 的软链；宿主凭据原样。
        #[cfg(unix)]
        {
            let mut links = Vec::new();
            codex_collect_symlinks(&account_dir, &mut links);
            let host_canonical = fs::canonicalize(&host_codex).unwrap();
            for link in &links {
                let target = fs::read_link(link).unwrap();
                let resolved = if target.is_absolute() {
                    target
                } else {
                    link.parent().unwrap().join(target)
                };
                let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
                assert!(
                    !canonical.starts_with(&host_canonical),
                    "symlink {} must not point into host .codex",
                    link.display()
                );
            }
        }
        assert_eq!(
            fs::read_to_string(host_codex.join("auth.json")).unwrap(),
            r#"{"tokens":{"access_token":"host-secret"}}"#
        );
        assert_eq!(
            fs::read_to_string(host_codex.join("sessions").join("rollout-1.jsonl")).unwrap(),
            "{}\n"
        );
    }

    #[test]
    fn codex_config_toml_mode_0600_via_apply_and_runtime_channels() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("sk-openai-mode-6000".into()),
            base_url: Some("https://openai-relay.example.com/v1".into()),
            model: Some("gpt-5-codex".into()),
            ..Default::default()
        };
        CodexProvider.apply_to_default(&home, &payload).unwrap();
        let config_path = home.join(".codex/config.toml");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(home.join(".codex/auth.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        // Runtime-settings channel rewrites the same file at 0600.
        let settings = ProfileRuntimeSettings {
            default_model: Some("gpt-5-codex-mini".into()),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        CodexProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
