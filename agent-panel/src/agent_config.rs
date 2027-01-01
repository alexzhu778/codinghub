//! Stage-088 S8 / D2.1–D2.2: read the authoritative agent definition files
//! (`config/agents/<id>.toml`) into the panel's runtime capability matrix.
//!
//! The parser deliberately stays on the already-vendored `toml_edit` crate
//! (`DocumentMut`) and reads a fixed structure by hand — adding `serde`/`toml`
//! would change `Cargo.toml` / `Cargo.lock` and break offline builds (C158).
//!
//! Resolution order is the exact sibling of `engines.rs` (which resolves
//! `engines.json`):
//!
//! 1. `CODINGHUB_AGENTS_DIR`
//! 2. `<data_dir>/agents/`
//! 3. `CARGO_MANIFEST_DIR/../config/agents`
//! 4. ancestors of `current_exe()` (and its canonicalized form) checking
//!    `config/agents` and `share/codinghub/config/agents`
//! 5. `$XDG_DATA_HOME/codinghub/config/agents`
//! 6. `<user_home>/.local/share/codinghub/config/agents`
//! 7. the compiled-in `include_str!` copies (9 files)
//!
//! Any per-file read/parse/validation failure is logged with `eprintln!` and
//! only that agent falls back to its embedded copy — the panel never fails to
//! start because one definition file is broken.

use crate::models::{AgentKind, AgentRuntimeCapabilities, AuthKind, RuntimeModelOption};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, Table};

/// The nine agent definition files the panel knows how to read.
#[cfg_attr(not(test), allow(dead_code))]
pub const AGENT_CONFIG_IDS: [&str; 9] = [
    "claude", "codex", "agy", "pi", "opencode", "omp", "kimi", "zcode", "grok",
];

/// The fixed nine runtime settings every definition file must declare.
pub const RUNTIME_SETTING_NAMES: [&str; 9] = [
    "default_model",
    "default_thinking",
    "per_model_thinking",
    "subagent_model",
    "subagent_thinking",
    "compact_toggle",
    "compact_trigger",
    "compact_keep_recent",
    "compact_per_model",
];

const THINKING_SETTINGS: [&str; 3] = [
    "default_thinking",
    "per_model_thinking",
    "subagent_thinking",
];

const COMPACT_NUMERIC_SETTINGS: [&str; 3] = [
    "compact_trigger",
    "compact_keep_recent",
    "compact_per_model",
];

const SUPPORT_VALUES: [&str; 3] = ["full", "partial", "no"];
const SCOPE_VALUES: [&str; 4] = ["global", "default_model_only", "per_model", "subagent_only"];
const LEVELS_SOURCE_VALUES: [&str; 2] = ["fixed", "per_model"];
const WRITE_FORMAT_VALUES: [&str; 5] = ["json", "toml", "yaml", "env", "argv"];
const VALUE_FORMAT_VALUES: [&str; 4] = ["tokens", "percent", "tokens_or_percent", "tokens_kmp"];
const LIVE_SOURCE_VALUES: [&str; 4] = ["command", "api", "cli_cache", "none"];

const EMBEDDED_AGENT_CONFIGS: [(&str, &str); 9] = [
    ("claude", include_str!("../../config/agents/claude.toml")),
    ("codex", include_str!("../../config/agents/codex.toml")),
    ("agy", include_str!("../../config/agents/agy.toml")),
    ("pi", include_str!("../../config/agents/pi.toml")),
    ("opencode", include_str!("../../config/agents/opencode.toml")),
    ("omp", include_str!("../../config/agents/omp.toml")),
    ("kimi", include_str!("../../config/agents/kimi.toml")),
    ("zcode", include_str!("../../config/agents/zcode.toml")),
    ("grok", include_str!("../../config/agents/grok.toml")),
];

/// Panel `AgentKind` → definition file id. `agy` is the only file whose id
/// differs from `AgentKind::as_str()`. Agents that have no definition file
/// (gemini / copilot / devin / muse) stay unsupported.
pub fn config_id_for_agent(agent: AgentKind) -> Option<&'static str> {
    match agent {
        AgentKind::Claude => Some("claude"),
        AgentKind::Codex => Some("codex"),
        AgentKind::Antigravity => Some("agy"),
        AgentKind::Pi => Some("pi"),
        AgentKind::Opencode => Some("opencode"),
        AgentKind::Omp => Some("omp"),
        AgentKind::Kimi => Some("kimi"),
        AgentKind::Zcode => Some("zcode"),
        AgentKind::Grok => Some("grok"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RuntimeSupport {
    Full,
    Partial,
    #[default]
    No,
}

impl RuntimeSupport {
    fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim() {
            "full" => Ok(Self::Full),
            "partial" => Ok(Self::Partial),
            "no" => Ok(Self::No),
            other => anyhow::bail!(
                "support 取值 \"{other}\" 非法（允许: {}）",
                SUPPORT_VALUES.join("/")
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Partial => "partial",
            Self::No => "no",
        }
    }

    pub fn is_supported(self) -> bool {
        self != Self::No
    }
}

/// One `[runtime.<name>]` entry (base values + optional per-auth overlays).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeSettingSpec {
    pub name: String,
    pub support: RuntimeSupport,
    pub partial_note: Option<String>,
    pub scope: Option<String>,
    pub levels_source: Option<String>,
    pub levels: Vec<String>,
    pub value_format: Option<String>,
    pub min_tokens: Option<u64>,
    pub write_file: Option<String>,
    pub write_key: Option<String>,
    pub write_format: Option<String>,
    pub precedence: Option<String>,
    pub evidence: Option<String>,
    pub auth_official: Option<RuntimeSettingOverride>,
    pub auth_api_key: Option<RuntimeSettingOverride>,
}

/// Optional overlay from `[runtime.<name>.auth.<kind>]`. Every field is
/// optional because a card may override nothing but `support` (or vice versa).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeSettingOverride {
    pub support: Option<RuntimeSupport>,
    pub partial_note: Option<String>,
    pub scope: Option<String>,
    pub levels_source: Option<String>,
    pub levels: Option<Vec<String>>,
    pub value_format: Option<String>,
    pub min_tokens: Option<u64>,
    pub write_file: Option<String>,
    pub write_key: Option<String>,
    pub write_format: Option<String>,
    pub precedence: Option<String>,
    pub evidence: Option<String>,
}

impl RuntimeSettingSpec {
    /// Merge the auth-specific overlay for `auth_kind`.
    ///
    /// `None` keeps the base declaration untouched (legacy
    /// `runtime_capabilities(agent)` compatibility); `ApiKey` applies
    /// `auth.api_key`; every other concrete kind applies `auth.official`.
    pub fn effective(&self, auth_kind: Option<AuthKind>) -> Self {
        let Some(overlay) = auth_override_for(self, auth_kind) else {
            return self.clone();
        };
        let mut out = self.clone();
        if let Some(support) = overlay.support {
            out.support = support;
        }
        merge_option(&mut out.partial_note, &overlay.partial_note);
        merge_option(&mut out.scope, &overlay.scope);
        merge_option(&mut out.levels_source, &overlay.levels_source);
        if let Some(levels) = &overlay.levels {
            out.levels = levels.clone();
        }
        merge_option(&mut out.value_format, &overlay.value_format);
        if let Some(min_tokens) = overlay.min_tokens {
            out.min_tokens = Some(min_tokens);
        }
        merge_option(&mut out.write_file, &overlay.write_file);
        merge_option(&mut out.write_key, &overlay.write_key);
        merge_option(&mut out.write_format, &overlay.write_format);
        merge_option(&mut out.precedence, &overlay.precedence);
        merge_option(&mut out.evidence, &overlay.evidence);
        out
    }
}

fn merge_option(target: &mut Option<String>, overlay: &Option<String>) {
    if overlay.is_some() {
        *target = overlay.clone();
    }
}

fn auth_override_for(
    spec: &RuntimeSettingSpec,
    auth_kind: Option<AuthKind>,
) -> Option<&RuntimeSettingOverride> {
    match auth_kind {
        Some(AuthKind::ApiKey) => spec.auth_api_key.as_ref(),
        Some(_) => spec.auth_official.as_ref(),
        None => None,
    }
}

/// One `[models.fallback."<id>"]` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FallbackModel {
    pub id: String,
    pub order: i64,
    pub display: String,
    pub levels: Vec<String>,
    pub default_level: Option<String>,
    pub labels: HashMap<String, String>,
}

/// Optional `[models.auth.<kind>]` overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCatalogOverride {
    pub live_source: Option<String>,
    pub live_command: Option<String>,
    pub live_parser: Option<String>,
}

/// `[models]` table (live source + fallback catalog).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCatalogSpec {
    pub live_source: String,
    pub live_command: Option<String>,
    pub live_parser: String,
    pub fallback_note: Option<String>,
    pub auth_official: Option<ModelCatalogOverride>,
    pub auth_api_key: Option<ModelCatalogOverride>,
    pub fallback: Vec<FallbackModel>,
}

impl ModelCatalogSpec {
    /// Effective live source/parser for a card auth kind. `None` keeps the
    /// base declaration (same convention as `RuntimeSettingSpec::effective`).
    #[allow(dead_code)]
    pub fn effective(
        &self,
        auth_kind: Option<AuthKind>,
    ) -> (String, Option<String>, String) {
        let overlay = match auth_kind {
            Some(AuthKind::ApiKey) => self.auth_api_key.as_ref(),
            Some(_) => self.auth_official.as_ref(),
            None => None,
        };
        let live_source = overlay
            .and_then(|o| o.live_source.clone())
            .unwrap_or_else(|| self.live_source.clone());
        let live_command = match overlay {
            Some(overlay) => overlay
                .live_command
                .clone()
                .or_else(|| {
                    // A different live source must not inherit the base
                    // command (e.g. base `command` → API overlay has none).
                    overlay
                        .live_source
                        .is_none()
                        .then(|| self.live_command.clone())
                        .flatten()
                }),
            None => self.live_command.clone(),
        };
        let live_parser = overlay
            .and_then(|o| o.live_parser.clone())
            .unwrap_or_else(|| self.live_parser.clone());
        (live_source, live_command, live_parser)
    }
}

/// Read-only `[engine]` seat metadata (C231). `[engine]` is optional (`grok`
/// has none), so an absent section means "not a seat engine, no effort CLI".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentEngineMeta {
    /// `[engine].seat` — whether the engine may serve as a project seat
    /// (initializer binding + rotate target); mirrored into `engines.json`.
    pub seat: bool,
    /// Any `effortFlag` under `[engine]` (engine root or sub-tables).
    pub has_effort_flag: bool,
    /// Any `effortFormat` under `[engine]` (e.g. opencode's
    /// `[engine.subcli].effortFormat`).
    pub has_effort_format: bool,
}

/// Fully validated in-memory representation of one definition file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfig {
    pub id: String,
    pub display_name: String,
    pub panel_kind: Option<String>,
    pub panel_config: bool,
    pub herdr_names: Vec<String>,
    pub registry_order: Option<i64>,
    pub engine: Option<AgentEngineMeta>,
    pub runtime: HashMap<String, RuntimeSettingSpec>,
    pub models: ModelCatalogSpec,
}

impl AgentConfig {
    /// Parse + validate one definition file. This is fail-closed: every
    /// structural problem returns an error and the caller falls back to the
    /// embedded copy.
    pub fn from_toml(expected_id: &str, raw: &str) -> anyhow::Result<Self> {
        let doc: DocumentMut = raw
            .parse()
            .map_err(|e| anyhow::anyhow!("TOML 解析失败: {e}"))?;

        let schema_version = doc
            .get("schema_version")
            .and_then(Item::as_integer)
            .ok_or_else(|| anyhow::anyhow!("缺少整数 schema_version"))?;
        if schema_version != 1 {
            anyhow::bail!("schema_version 必须为 1（当前 {schema_version}）");
        }

        let identity = doc
            .get("identity")
            .and_then(Item::as_table)
            .ok_or_else(|| anyhow::anyhow!("缺少 [identity] 表"))?;
        let id = required_str(identity, "id", "[identity]")?;
        if id != expected_id {
            anyhow::bail!("[identity].id = \"{id}\" 与文件名 \"{expected_id}\" 不一致");
        }
        let display_name = required_str(identity, "display_name", "[identity]")?;
        let panel_kind = optional_str(identity, "panel_kind");
        let panel_config = identity
            .get("panel_config")
            .and_then(Item::as_bool)
            .ok_or_else(|| anyhow::anyhow!("[identity].panel_config 必须是布尔值"))?;
        let herdr_names = optional_string_array(identity, "herdr_names")?;
        let registry_order = identity.get("registry_order").and_then(Item::as_integer);

        let engine = doc
            .get("engine")
            .and_then(Item::as_table)
            .map(parse_engine_meta);

        let runtime_table = doc
            .get("runtime")
            .and_then(Item::as_table)
            .ok_or_else(|| anyhow::anyhow!("缺少 [runtime] 表"))?;
        for name in RUNTIME_SETTING_NAMES {
            if runtime_table.get(name).and_then(Item::as_table).is_none() {
                anyhow::bail!("缺少 [runtime.{name}] 表");
            }
        }
        let mut runtime = HashMap::new();
        for name in RUNTIME_SETTING_NAMES {
            let table = runtime_table
                .get(name)
                .and_then(Item::as_table)
                .expect("runtime presence checked above");
            let spec = parse_runtime_setting(name, table)?;
            runtime.insert(name.to_string(), spec);
        }

        let models_table = doc
            .get("models")
            .and_then(Item::as_table)
            .ok_or_else(|| anyhow::anyhow!("缺少 [models] 表"))?;
        let models = parse_models(models_table)?;

        Ok(Self {
            id: id.to_string(),
            display_name,
            panel_kind,
            panel_config,
            herdr_names,
            registry_order,
            engine,
            runtime,
            models,
        })
    }

    /// C231: whether `config/agents/<id>.toml` marks this engine as
    /// seat-capable (`[engine].seat`, mirrored into `scripts/engines.json`).
    pub fn is_seat_engine(&self) -> bool {
        self.engine.as_ref().is_some_and(|meta| meta.seat)
    }

    /// C231: whether the definition declares an effort CLI surface —
    /// `effortFlag` anywhere under `[engine]`, or an `effortFormat`
    /// (opencode: `[engine.subcli].effortFormat = "hashVariant"`).
    pub fn declares_effort_cli(&self) -> bool {
        self.engine
            .as_ref()
            .is_some_and(|meta| meta.has_effort_flag || meta.has_effort_format)
    }

    fn effective_setting(
        &self,
        name: &str,
        auth_kind: Option<AuthKind>,
    ) -> Option<RuntimeSettingSpec> {
        self.runtime.get(name).map(|spec| spec.effective(auth_kind))
    }

    /// Stage-088 D2.2: the capability matrix is derived field-by-field from
    /// the TOML declaration instead of hard-coded per-agent functions.
    pub fn capabilities(
        &self,
        auth_kind: Option<AuthKind>,
        pi_subagents_installed: Option<bool>,
    ) -> AgentRuntimeCapabilities {
        let mut setting_notes = HashMap::new();
        let mut supported = false;
        let mut effective: HashMap<&str, RuntimeSettingSpec> = HashMap::new();
        for name in RUNTIME_SETTING_NAMES {
            let Some(spec) = self.effective_setting(name, auth_kind) else {
                continue;
            };
            if spec.support.is_supported() {
                supported = true;
            }
            if spec.support == RuntimeSupport::Partial {
                if let Some(note) = spec
                    .partial_note
                    .as_deref()
                    .map(str::trim)
                    .filter(|note| !note.is_empty())
                {
                    setting_notes.insert(name.to_string(), note.to_string());
                }
            }
            effective.insert(name, spec);
        }

        let support = |name: &str| {
            effective
                .get(name)
                .is_some_and(|spec| spec.support.is_supported())
        };
        let mut supports_subagent_model = support("subagent_model");
        let mut supports_subagent_thinking = support("subagent_thinking");
        // Stage-088 S6: the Pi subagent settings only take effect when the
        // `pi-subagents` extension is present. A probed-missing extension
        // greys both out while keeping their partial notes (D2.2).
        if self.id == "pi" && pi_subagents_installed == Some(false) {
            supports_subagent_model = false;
            supports_subagent_thinking = false;
        }

        let thinking_levels = self.setting_levels("default_thinking", auth_kind);
        let per_model_thinking_levels = self.setting_levels("per_model_thinking", auth_kind);
        let subagent_thinking_levels = self.setting_levels("subagent_thinking", auth_kind);
        let min_compact_tokens = effective
            .get("compact_trigger")
            .filter(|spec| spec.support.is_supported())
            .and_then(|spec| spec.min_tokens);

        let note = if supported {
            let summary: Vec<&str> = RUNTIME_SETTING_NAMES
                .iter()
                .filter_map(|name| setting_notes.get(*name).map(String::as_str))
                .collect();
            if summary.is_empty() {
                Some(format!(
                    "{} 运行设置能力来自 config/agents/{}.toml",
                    self.display_name, self.id
                ))
            } else {
                Some(summary.join("；"))
            }
        } else {
            Some(format!(
                "{} 暂不支持纯配置运行调优（config/agents/{}.toml 全部设置 support = no）",
                self.display_name, self.id
            ))
        };

        AgentRuntimeCapabilities {
            supported,
            supports_default_model: support("default_model"),
            supports_global_thinking: support("default_thinking"),
            supports_per_model_thinking: support("per_model_thinking"),
            thinking_levels,
            per_model_thinking_levels,
            supports_subagent_model,
            supports_subagent_thinking,
            subagent_thinking_levels,
            supports_auto_compact_toggle: support("compact_toggle"),
            supports_auto_compact_trigger: support("compact_trigger"),
            supports_per_model_compact: support("compact_per_model"),
            supports_keep_recent_tokens: support("compact_keep_recent"),
            min_compact_tokens,
            setting_notes,
            note,
        }
    }

    /// Resolve the levels exposed for one thinking setting:
    /// - `fixed` → the section's own `levels`;
    /// - `per_model` → ordered de-duplicated union of `[models.fallback]`
    ///   levels, falling back to `default_thinking.levels` when the fallback
    ///   catalog declares none (Pi: per-model thinking has no own catalog).
    pub fn setting_levels(&self, name: &str, auth_kind: Option<AuthKind>) -> Vec<String> {
        let Some(spec) = self.effective_setting(name, auth_kind) else {
            return Vec::new();
        };
        if !spec.support.is_supported() {
            return Vec::new();
        }
        match spec.levels_source.as_deref() {
            Some("fixed") => spec.levels,
            Some("per_model") => {
                let mut union: Vec<String> = Vec::new();
                for model in &self.models.fallback {
                    for level in &model.levels {
                        if !union.iter().any(|existing| existing == level) {
                            union.push(level.clone());
                        }
                    }
                }
                if union.is_empty() {
                    if let Some(default) = self.effective_setting("default_thinking", auth_kind) {
                        if default.support.is_supported()
                            && default.levels_source.as_deref() == Some("fixed")
                        {
                            union = default.levels;
                        }
                    }
                }
                union
            }
            _ => spec.levels,
        }
    }

    /// D2.3: official fallback models from `[models.fallback]` ordered by
    /// `order`. Models without `levels` get `Some(vec![])` only when a sibling
    /// declares levels (explicit "no thinking levels"); when no model in the
    /// catalog declares any levels the whole list keeps `None` (unknown).
    pub fn official_model_options(&self) -> Vec<RuntimeModelOption> {
        let mut models: Vec<&FallbackModel> = self.models.fallback.iter().collect();
        models.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
        let any_levels = models.iter().any(|model| !model.levels.is_empty());
        models
            .into_iter()
            .map(|model| RuntimeModelOption {
                id: model.id.clone(),
                name: (!model.display.trim().is_empty()).then(|| model.display.clone()),
                context_window: None,
                reasoning_levels: if !model.levels.is_empty() {
                    Some(model.levels.clone())
                } else if any_levels {
                    Some(Vec::new())
                } else {
                    None
                },
            })
            .collect()
    }
}

fn parse_runtime_setting(name: &str, table: &Table) -> anyhow::Result<RuntimeSettingSpec> {
    let support = RuntimeSupport::parse(&required_str(table, "support", name)?)?;
    let levels = optional_string_array(table, "levels")?;
    let spec = RuntimeSettingSpec {
        name: name.to_string(),
        support,
        partial_note: optional_str(table, "partial_note"),
        scope: optional_str(table, "scope"),
        levels_source: optional_str(table, "levels_source"),
        levels,
        value_format: optional_str(table, "value_format"),
        min_tokens: optional_u64(table, "min_tokens")?,
        write_file: optional_str(table, "write_file"),
        write_key: optional_str(table, "write_key"),
        write_format: optional_str(table, "write_format"),
        precedence: optional_str(table, "precedence"),
        evidence: optional_str(table, "evidence"),
        auth_official: None,
        auth_api_key: None,
    };
    validate_runtime_setting(&spec)?;

    let (auth_official, auth_api_key) = match table.get("auth").and_then(Item::as_table) {
        Some(auth) => {
            for key in auth.iter().map(|(key, _)| key) {
                if key != "official" && key != "api_key" {
                    anyhow::bail!("[runtime.{name}.auth] 只允许 official / api_key 子表（发现 {key}）");
                }
            }
            (
                auth.get("official")
                    .and_then(Item::as_table)
                    .map(|t| parse_runtime_override(name, "official", t))
                    .transpose()?,
                auth.get("api_key")
                    .and_then(Item::as_table)
                    .map(|t| parse_runtime_override(name, "api_key", t))
                    .transpose()?,
            )
        }
        None => (None, None),
    };

    Ok(RuntimeSettingSpec {
        auth_official,
        auth_api_key,
        ..spec
    })
}

fn parse_runtime_override(
    name: &str,
    kind: &str,
    table: &Table,
) -> anyhow::Result<RuntimeSettingOverride> {
    let support = table
        .get("support")
        .map(|item| {
            item.as_str()
                .ok_or_else(|| anyhow::anyhow!("[runtime.{name}.auth.{kind}].support 必须是字符串"))
                .and_then(RuntimeSupport::parse)
        })
        .transpose()?;
    Ok(RuntimeSettingOverride {
        support,
        partial_note: optional_str(table, "partial_note"),
        scope: optional_str(table, "scope"),
        levels_source: optional_str(table, "levels_source"),
        levels: table
            .get("levels")
            .map(|_| optional_string_array(table, "levels"))
            .transpose()?,
        value_format: optional_str(table, "value_format"),
        min_tokens: optional_u64(table, "min_tokens")?,
        write_file: optional_str(table, "write_file"),
        write_key: optional_str(table, "write_key"),
        write_format: optional_str(table, "write_format"),
        precedence: optional_str(table, "precedence"),
        evidence: optional_str(table, "evidence"),
    })
}

fn validate_runtime_setting(spec: &RuntimeSettingSpec) -> anyhow::Result<()> {
    if let Some(scope) = spec.scope.as_deref() {
        if !SCOPE_VALUES.contains(&scope) {
            anyhow::bail!(
                "[runtime.{}].scope = \"{scope}\" 非法（允许: {}）",
                spec.name,
                SCOPE_VALUES.join("/")
            );
        }
    }
    if let Some(levels_source) = spec.levels_source.as_deref() {
        if !LEVELS_SOURCE_VALUES.contains(&levels_source) {
            anyhow::bail!(
                "[runtime.{}].levels_source = \"{levels_source}\" 非法（允许: {}）",
                spec.name,
                LEVELS_SOURCE_VALUES.join("/")
            );
        }
    }
    ensure_unique(&spec.levels, &format!("[runtime.{}].levels", spec.name))?;
    if let Some(write_format) = spec.write_format.as_deref() {
        if !WRITE_FORMAT_VALUES.contains(&write_format) {
            anyhow::bail!(
                "[runtime.{}].write_format = \"{write_format}\" 非法（允许: {}）",
                spec.name,
                WRITE_FORMAT_VALUES.join("/")
            );
        }
    }
    if let Some(value_format) = spec.value_format.as_deref() {
        if !VALUE_FORMAT_VALUES.contains(&value_format) {
            anyhow::bail!(
                "[runtime.{}].value_format = \"{value_format}\" 非法（允许: {}）",
                spec.name,
                VALUE_FORMAT_VALUES.join("/")
            );
        }
    }

    if spec.support.is_supported() {
        for (key, value) in [
            ("scope", spec.scope.as_deref()),
            ("write_file", spec.write_file.as_deref()),
            ("write_key", spec.write_key.as_deref()),
            ("write_format", spec.write_format.as_deref()),
        ] {
            if value.map(str::trim).filter(|v| !v.is_empty()).is_none() {
                anyhow::bail!(
                    "[runtime.{}] support = \"{}\" 时缺少必填键 {key}",
                    spec.name,
                    spec.support.as_str()
                );
            }
        }
        if THINKING_SETTINGS.contains(&spec.name.as_str()) {
            let levels_source = spec.levels_source.as_deref().unwrap_or("");
            if !LEVELS_SOURCE_VALUES.contains(&levels_source) {
                anyhow::bail!(
                    "[runtime.{}] support ≠ no 时 levels_source 必须为 fixed/per_model",
                    spec.name
                );
            }
            if levels_source == "fixed" && spec.levels.is_empty() {
                anyhow::bail!(
                    "[runtime.{}] levels_source = fixed 时 levels 不得为空",
                    spec.name
                );
            }
        }
        if COMPACT_NUMERIC_SETTINGS.contains(&spec.name.as_str())
            && spec
                .value_format
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .is_none()
        {
            anyhow::bail!(
                "[runtime.{}] support ≠ no 时缺少必填键 value_format",
                spec.name
            );
        }
        let evidence_ok = spec
            .evidence
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| !value.is_empty());
        if !evidence_ok {
            anyhow::bail!("[runtime.{}] support ≠ no 时缺少必填键 evidence", spec.name);
        }
    }
    if spec.support == RuntimeSupport::Partial
        && spec
            .partial_note
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .is_none()
    {
        anyhow::bail!(
            "[runtime.{}] support = partial 时缺少必填键 partial_note",
            spec.name
        );
    }
    Ok(())
}

fn parse_models(table: &Table) -> anyhow::Result<ModelCatalogSpec> {
    let live_source = required_str(table, "live_source", "[models]")?;
    if !LIVE_SOURCE_VALUES.contains(&live_source.as_str()) {
        anyhow::bail!(
            "[models].live_source = \"{live_source}\" 非法（允许: {}）",
            LIVE_SOURCE_VALUES.join("/")
        );
    }
    let live_parser = required_str(table, "live_parser", "[models]")?;
    let live_command = optional_str(table, "live_command");
    if live_source == "command"
        && live_command
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .is_none()
    {
        anyhow::bail!("[models].live_source = command 时缺少 live_command");
    }
    let fallback_note = optional_str(table, "fallback_note");

    let parse_override = |kind: &str| -> anyhow::Result<Option<ModelCatalogOverride>> {
        table
            .get("auth")
            .and_then(Item::as_table)
            .and_then(|auth| auth.get(kind))
            .and_then(Item::as_table)
            .map(|overlay| {
                let live_source = optional_str(overlay, "live_source");
                if let Some(source) = live_source.as_deref() {
                    if !LIVE_SOURCE_VALUES.contains(&source) {
                        anyhow::bail!(
                            "[models.auth.{kind}].live_source = \"{source}\" 非法（允许: {}）",
                            LIVE_SOURCE_VALUES.join("/")
                        );
                    }
                }
                Ok(ModelCatalogOverride {
                    live_source,
                    live_command: optional_str(overlay, "live_command"),
                    live_parser: optional_str(overlay, "live_parser"),
                })
            })
            .transpose()
    };
    let auth_official = parse_override("official")?;
    let auth_api_key = parse_override("api_key")?;

    let mut fallback: Vec<FallbackModel> = Vec::new();
    if let Some(fallback_table) = table.get("fallback").and_then(Item::as_table) {
        for (id, item) in fallback_table.iter() {
            let entry = item
                .as_table()
                .ok_or_else(|| anyhow::anyhow!("[models.fallback.\"{id}\"] 必须是表"))?;
            let order = entry
                .get("order")
                .and_then(Item::as_integer)
                .ok_or_else(|| anyhow::anyhow!("[models.fallback.\"{id}\"].order 必须是整数"))?;
            if order < 0 {
                anyhow::bail!("[models.fallback.\"{id}\"].order 不得为负数");
            }
            if fallback.iter().any(|model| model.order == order) {
                anyhow::bail!("[models.fallback] order = {order} 重复");
            }
            let display = required_str(entry, "display", &format!("[models.fallback.\"{id}\"]"))?;
            let levels = optional_string_array(entry, "levels")?;
            ensure_unique(&levels, &format!("[models.fallback.\"{id}\"].levels"))?;
            let default_level = optional_str(entry, "default_level");
            if let Some(level) = default_level.as_deref() {
                if !levels.iter().any(|candidate| candidate == level) {
                    anyhow::bail!(
                        "[models.fallback.\"{id}\"].default_level = \"{level}\" 不在 levels 内"
                    );
                }
            }
            let mut labels = HashMap::new();
            if let Some(label_table) = entry.get("labels").and_then(Item::as_table) {
                for (level, value) in label_table.iter() {
                    let label = value.as_str().ok_or_else(|| {
                        anyhow::anyhow!(
                            "[models.fallback.\"{id}\".labels].{level} 必须是字符串"
                        )
                    })?;
                    labels.insert(level.to_string(), label.to_string());
                }
            }
            fallback.push(FallbackModel {
                id: id.to_string(),
                order,
                display,
                levels,
                default_level,
                labels,
            });
        }
    }
    fallback.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));

    Ok(ModelCatalogSpec {
        live_source,
        live_command,
        live_parser,
        fallback_note,
        auth_official,
        auth_api_key,
        fallback,
    })
}

/// Parse the optional `[engine]` table into the lightweight seat metadata the
/// rotate candidate list consumes. Fail-open only on absence: a missing
/// `[engine]` (grok) yields `None`; scalar keys keep their declared types.
fn parse_engine_meta(table: &Table) -> AgentEngineMeta {
    AgentEngineMeta {
        seat: table.get("seat").and_then(Item::as_bool).unwrap_or(false),
        has_effort_flag: table_contains_key_recursive(table, "effortFlag"),
        has_effort_format: table_contains_key_recursive(table, "effortFormat"),
    }
}

/// Depth-first key search inside one TOML table (sub-tables included; e.g.
/// opencode declares `effortFormat` under `[engine.subcli]`).
fn table_contains_key_recursive(table: &Table, key: &str) -> bool {
    table.iter().any(|(name, item)| {
        name == key
            || item
                .as_table()
                .is_some_and(|child| table_contains_key_recursive(child, key))
    })
}

fn required_str(table: &Table, key: &str, context: &str) -> anyhow::Result<String> {
    let value = table
        .get(key)
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{context}.{key} 缺失或为空"))?;
    Ok(value.to_string())
}

fn optional_str(table: &Table, key: &str) -> Option<String> {
    table
        .get(key)
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn optional_u64(table: &Table, key: &str) -> anyhow::Result<Option<u64>> {
    let Some(item) = table.get(key) else {
        return Ok(None);
    };
    let raw = item
        .as_integer()
        .ok_or_else(|| anyhow::anyhow!("{key} 必须是整数"))?;
    let value = u64::try_from(raw).map_err(|_| anyhow::anyhow!("{key} 不得为负数"))?;
    Ok(Some(value))
}

fn optional_string_array(table: &Table, key: &str) -> anyhow::Result<Vec<String>> {
    let Some(item) = table.get(key) else {
        return Ok(Vec::new());
    };
    let array = item
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("{key} 必须是字符串数组"))?;
    let mut out = Vec::new();
    for value in array.iter() {
        let text = value
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("{key} 数组元素必须是字符串"))?
            .trim();
        if text.is_empty() {
            anyhow::bail!("{key} 数组元素不得为空");
        }
        out.push(text.to_string());
    }
    Ok(out)
}

fn ensure_unique(values: &[String], context: &str) -> anyhow::Result<()> {
    for (index, value) in values.iter().enumerate() {
        if values[..index].iter().any(|existing| existing == value) {
            anyhow::bail!("{context} 存在重复值 \"{value}\"");
        }
    }
    Ok(())
}

fn embedded_config_raw(id: &str) -> Option<&'static str> {
    EMBEDDED_AGENT_CONFIGS
        .iter()
        .find(|(candidate, _)| *candidate == id)
        .map(|(_, raw)| *raw)
}

/// Embedded fallback used when the on-disk copy is missing/corrupt. Embedded
/// files are compile-time constants and part of the test suite, so a parse
/// failure here is a programming error rather than a runtime condition.
fn embedded_config(id: &str) -> AgentConfig {
    let raw = embedded_config_raw(id)
        .unwrap_or_else(|| panic!("no embedded agent config for id {id}"));
    AgentConfig::from_toml(id, raw)
        .unwrap_or_else(|err| panic!("embedded config/agents/{id}.toml is invalid: {err}"))
}

fn non_empty_env_path(get_env: &dyn Fn(&str) -> Option<OsString>, key: &str) -> Option<PathBuf> {
    get_env(key).and_then(|value| {
        let text = value.to_string_lossy();
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    })
}

/// Resolve the active agents directory at runtime. The order mirrors
/// `engines::resolve_engines_json_path` exactly (just with directories and
/// `config/agents` instead of a file and `scripts/`).
#[allow(dead_code)]
pub fn resolve_agents_dir(data_dir: &Path, user_home: &Path) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    resolve_agents_dir_with(data_dir, user_home, &|key| std::env::var_os(key), exe.as_deref())
}

pub(crate) fn resolve_agents_dir_with(
    data_dir: &Path,
    user_home: &Path,
    get_env: &dyn Fn(&str) -> Option<OsString>,
    exe: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = non_empty_env_path(get_env, "CODINGHUB_AGENTS_DIR") {
        return Some(dir);
    }

    if !data_dir.as_os_str().is_empty() {
        let candidate = data_dir.join("agents");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }

    if let Some(manifest_dir) = non_empty_env_path(get_env, "CARGO_MANIFEST_DIR") {
        let candidate = manifest_dir.join("../config/agents");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }

    if let Some(exe) = exe {
        let mut roots = vec![exe.to_path_buf()];
        if let Ok(canonical) = std::fs::canonicalize(exe) {
            if canonical != exe {
                roots.push(canonical);
            }
        }
        for root in roots {
            for ancestor in root.ancestors() {
                let direct = ancestor.join("config/agents");
                if direct.is_dir() {
                    return Some(direct);
                }
                let shared = ancestor.join("share/codinghub/config/agents");
                if shared.is_dir() {
                    return Some(shared);
                }
            }
        }
    }

    if let Some(xdg) = non_empty_env_path(get_env, "XDG_DATA_HOME") {
        let candidate = xdg.join("codinghub/config/agents");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }

    if !user_home.as_os_str().is_empty() {
        let candidate = user_home.join(".local/share/codinghub/config/agents");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }

    None
}

/// Load one agent definition, falling back to its embedded copy on any
/// per-file problem. `data_dir` / `user_home` are explicit so callers and
/// tests never depend on the process environment beyond the documented env
/// overrides.
pub fn load_agent_config(id: &str, data_dir: &Path, user_home: &Path) -> AgentConfig {
    let exe = std::env::current_exe().ok();
    load_agent_config_with(
        id,
        data_dir,
        user_home,
        &|key| std::env::var_os(key),
        exe.as_deref(),
    )
}

fn load_agent_config_with(
    id: &str,
    data_dir: &Path,
    user_home: &Path,
    get_env: &dyn Fn(&str) -> Option<OsString>,
    exe: Option<&Path>,
) -> AgentConfig {
    let Some(dir) = resolve_agents_dir_with(data_dir, user_home, get_env, exe) else {
        return embedded_config(id);
    };
    let path = dir.join(format!("{id}.toml"));
    if !path.is_file() {
        return embedded_config(id);
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) => {
            eprintln!(
                "agent config {} 读取失败，回退内嵌版本: {err}",
                path.display()
            );
            return embedded_config(id);
        }
    };
    match AgentConfig::from_toml(id, &raw) {
        Ok(config) => config,
        Err(err) => {
            eprintln!(
                "agent config {} 校验失败，回退内嵌版本: {err}",
                path.display()
            );
            embedded_config(id)
        }
    }
}

/// Explicit test entry (D2.1): resolve + load one agent with an injected
/// environment reader, independent of the process env. Used by the fallback /
/// priority tests.
#[cfg(test)]
pub(crate) fn load_agent_config_with_env<F>(
    id: &str,
    data_dir: &Path,
    user_home: &Path,
    get_env: F,
) -> AgentConfig
where
    F: Fn(&str) -> Option<OsString>,
{
    load_agent_config_with(id, data_dir, user_home, &get_env, None)
}

/// Test/helper entry: parse a definition directory explicitly (no env or exe
/// probing), used by the consistency tests to compare runtime capabilities
/// against the real on-disk TOML files.
#[cfg_attr(not(test), allow(dead_code))]
pub fn load_agent_config_from_dir(dir: &Path, id: &str) -> anyhow::Result<AgentConfig> {
    let raw = std::fs::read_to_string(dir.join(format!("{id}.toml")))?;
    AgentConfig::from_toml(id, &raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn repo_agents_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../config/agents")
    }

    fn env_map<'a>(
        vars: &'a HashMap<String, String>,
    ) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| vars.get(key).map(OsString::from)
    }

    #[test]
    fn embedded_configs_parse_and_validate_all_nine() {
        for id in AGENT_CONFIG_IDS {
            let raw = embedded_config_raw(id).expect("embedded raw exists");
            let config = AgentConfig::from_toml(id, raw)
                .unwrap_or_else(|err| panic!("embedded {id} invalid: {err}"));
            assert_eq!(config.id, id);
            assert!(!config.display_name.is_empty());
            for name in RUNTIME_SETTING_NAMES {
                assert!(
                    config.runtime.contains_key(name),
                    "{id} missing runtime.{name}"
                );
            }
            assert!(config.models.live_parser.trim().len() > 0);
        }
        let codex = embedded_config("codex");
        assert_eq!(
            codex.models.effective(Some(AuthKind::ApiKey)),
            (
                "api".to_string(),
                None,
                "openai-models-api".to_string()
            )
        );
        let kimi = embedded_config("kimi");
        assert_eq!(kimi.registry_order, Some(6));
        assert_eq!(kimi.herdr_names, vec!["kimi-code", "kimi"]);
        let agy = embedded_config("agy");
        assert_eq!(agy.panel_kind.as_deref(), Some("antigravity"));
        assert_eq!(agy.registry_order, Some(3));
    }

    #[test]
    fn engine_seat_metadata_follows_definition_files() {
        let claude = embedded_config("claude");
        assert!(claude.is_seat_engine());
        assert!(claude.declares_effort_cli());
        assert_eq!(claude.display_name, "Claude Code");

        assert!(!embedded_config("zcode").is_seat_engine());

        let kimi = embedded_config("kimi");
        assert!(!kimi.is_seat_engine());
        assert!(!kimi.declares_effort_cli());

        // opencode has no root `effortFlag`; its effort surface lives in
        // `[engine.subcli].effortFormat = "hashVariant"`.
        let opencode = embedded_config("opencode");
        assert!(opencode.is_seat_engine());
        let meta = opencode.engine.as_ref().unwrap();
        assert!(!meta.has_effort_flag);
        assert!(meta.has_effort_format);
        assert!(opencode.declares_effort_cli());

        // grok has no `[engine]` section at all.
        let grok = embedded_config("grok");
        assert!(grok.engine.is_none());
        assert!(!grok.is_seat_engine());
        assert!(!grok.declares_effort_cli());
    }

    #[test]
    fn repo_configs_parse_and_match_embedded_semantics() {
        let dir = repo_agents_dir();
        for id in AGENT_CONFIG_IDS {
            let on_disk =
                load_agent_config_from_dir(&dir, id).unwrap_or_else(|err| panic!("{id}: {err}"));
            let embedded = embedded_config(id);
            assert_eq!(on_disk, embedded, "{id} differs from embedded copy");
        }
    }

    #[test]
    fn capabilities_derive_support_levels_notes_and_auth_overrides() {
        let claude = embedded_config("claude");
        let caps = claude.capabilities(Some(AuthKind::OAuth), None);
        assert!(caps.supported);
        assert!(caps.supports_default_model);
        assert_eq!(
            caps.thinking_levels,
            vec!["low", "medium", "high", "xhigh"]
        );
        assert_eq!(
            caps.subagent_thinking_levels,
            vec!["low", "medium", "high", "xhigh", "max"]
        );
        assert!(caps.setting_notes.contains_key("default_thinking"));
        assert!(caps.setting_notes.contains_key("subagent_model"));
        assert!(caps.supports_auto_compact_toggle);

        let codex = embedded_config("codex");
        let official = codex.capabilities(Some(AuthKind::OAuth), None);
        assert!(!official.supports_per_model_thinking);
        assert!(!official.supports_per_model_compact);
        let api = codex.capabilities(Some(AuthKind::ApiKey), None);
        assert!(api.supports_per_model_thinking);
        assert!(api.supports_per_model_compact);
        assert!(api.setting_notes.contains_key("per_model_thinking"));

        let pi = embedded_config("pi");
        let with_extension = pi.capabilities(Some(AuthKind::OAuth), Some(true));
        assert!(with_extension.supports_subagent_model);
        assert!(with_extension.supports_subagent_thinking);
        assert_eq!(
            with_extension.per_model_thinking_levels,
            vec!["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            "per_model_thinking falls back to default_thinking fixed levels"
        );
        let without_extension = pi.capabilities(Some(AuthKind::OAuth), Some(false));
        assert!(!without_extension.supports_subagent_model);
        assert!(!without_extension.supports_subagent_thinking);
        assert!(without_extension
            .setting_notes
            .contains_key("subagent_model"));
        assert!(without_extension
            .setting_notes
            .contains_key("subagent_thinking"));

        let grok = embedded_config("grok");
        let grok_caps = grok.capabilities(Some(AuthKind::OAuth), None);
        assert!(grok_caps.supported);
        assert!(grok_caps.supports_subagent_model);
        assert!(!grok_caps.supports_default_model);
        assert_eq!(
            grok.official_model_options()
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["grok-4.7", "grok-4"]
        );
    }

    #[test]
    fn official_model_options_follow_fallback_and_level_presence() {
        let agy = embedded_config("agy");
        let options = agy.official_model_options();
        let ids: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-4-hydrogen",
                "gemini-pro-orchestrator-neon",
                "gemini-pro-orchestrator",
                "gemini-pro-orchestrator-argon",
                "claude-opus-5-5",
                "claude-sonnet-5-5",
            ]
        );
        assert_eq!(
            options[0].reasoning_levels.as_deref(),
            Some(
                ["low", "medium", "high", "xhigh"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .as_slice()
            )
        );
        // Siblings without levels are explicitly "no thinking levels".
        assert_eq!(options[3].reasoning_levels.as_deref(), Some([].as_slice()));

        let opencode = embedded_config("opencode");
        let options = opencode.official_model_options();
        assert_eq!(options.len(), 10);
        assert!(
            options.iter().all(|o| o.reasoning_levels.is_none()),
            "no fallback model declares levels → None"
        );

        let pi = embedded_config("pi");
        assert!(pi.official_model_options().is_empty());
    }

    #[test]
    fn missing_directory_falls_back_to_embedded() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let vars = HashMap::from([(
            "CODINGHUB_AGENTS_DIR".to_string(),
            tmp.path().join("does-not-exist").display().to_string(),
        )]);
        let config = load_agent_config_with_env(
            "claude",
            &data_dir,
            &home,
            env_map(&vars),
        );
        assert_eq!(config, embedded_config("claude"));
    }

    #[test]
    fn corrupt_file_falls_back_for_that_agent_only() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("agents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("claude.toml"), "this is not = toml [").unwrap();
        let mut codex_raw = embedded_config_raw("codex").unwrap().to_string();
        codex_raw = codex_raw.replace(
            "display_name = \"Codex CLI\"",
            "display_name = \"Codex CLI (disk)\"",
        );
        fs::write(dir.join("codex.toml"), codex_raw).unwrap();
        let vars = HashMap::from([(
            "CODINGHUB_AGENTS_DIR".to_string(),
            dir.display().to_string(),
        )]);
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        let claude = load_agent_config_with_env(
            "claude",
            &data_dir,
            &home,
            env_map(&vars),
        );
        assert_eq!(claude, embedded_config("claude"));
        let codex =
            load_agent_config_with_env("codex", &data_dir, &home, env_map(&vars));
        assert_eq!(codex.display_name, "Codex CLI (disk)");
    }

    #[test]
    fn missing_runtime_section_is_rejected_and_falls_back() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("agents");
        fs::create_dir_all(&dir).unwrap();
        let raw = embedded_config_raw("claude")
            .unwrap()
            .replace("[runtime.compact_per_model]", "[runtime.removed_section]");
        fs::write(dir.join("claude.toml"), raw).unwrap();
        let vars = HashMap::from([(
            "CODINGHUB_AGENTS_DIR".to_string(),
            dir.display().to_string(),
        )]);
        let config = load_agent_config_with(
            "claude",
            &tmp.path().join("data"),
            &tmp.path().join("home"),
            &env_map(&vars),
            None,
        );
        assert_eq!(config, embedded_config("claude"));
    }

    #[test]
    fn resolution_priority_env_data_dir_manifest_exe_xdg_home() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        let env_agents = tmp.path().join("env-agents");
        let data_agents = data_dir.join("agents");
        let manifest_root = tmp.path().join("manifest");
        let manifest_agents = manifest_root.join("config/agents");
        fs::create_dir_all(manifest_root.join("agent-panel")).unwrap();
        let exe_root = tmp.path().join("install");
        let exe_agents = exe_root.join("config/agents");
        let exe_shared = exe_root.join("share/codinghub/config/agents");
        let xdg_agents = tmp.path().join("xdg/codinghub/config/agents");
        let local_agents = home.join(".local/share/codinghub/config/agents");
        for dir in [
            &env_agents,
            &data_agents,
            &manifest_agents,
            &exe_agents,
            &exe_shared,
            &xdg_agents,
            &local_agents,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let exe = exe_root.join("bin/agent-panel");

        let with_env = |pairs: &[(&str, &Path)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.display().to_string()))
                .collect()
        };

        // 1. CODINGHUB_AGENTS_DIR wins over everything.
        let vars = with_env(&[
            ("CODINGHUB_AGENTS_DIR", &env_agents),
            ("CARGO_MANIFEST_DIR", &manifest_root.join("agent-panel")),
            ("XDG_DATA_HOME", &tmp.path().join("xdg")),
        ]);
        assert_eq!(
            resolve_agents_dir_with(&data_dir, &home, &env_map(&vars), Some(&exe)),
            Some(env_agents.clone())
        );

        // 2. <data_dir>/agents beats manifest/exe/xdg/home.
        let vars = with_env(&[
            ("CARGO_MANIFEST_DIR", &manifest_root.join("agent-panel")),
            ("XDG_DATA_HOME", &tmp.path().join("xdg")),
        ]);
        assert_eq!(
            resolve_agents_dir_with(&data_dir, &home, &env_map(&vars), Some(&exe)),
            Some(data_agents.clone())
        );

        // 3. CARGO_MANIFEST_DIR/../config/agents beats exe/xdg/home.
        fs::remove_dir_all(&data_agents).unwrap();
        assert_eq!(
            resolve_agents_dir_with(&data_dir, &home, &env_map(&vars), Some(&exe)),
            Some(manifest_root.join("agent-panel/../config/agents"))
        );

        // 4. exe ancestor config/agents beats share/codinghub and later roots.
        let vars = with_env(&[("XDG_DATA_HOME", &tmp.path().join("xdg"))]);
        assert_eq!(
            resolve_agents_dir_with(&data_dir, &home, &env_map(&vars), Some(&exe)),
            Some(exe_agents.clone())
        );

        // 5. share/codinghub/config/agents when config/agents is absent.
        fs::remove_dir_all(&exe_agents).unwrap();
        assert_eq!(
            resolve_agents_dir_with(&data_dir, &home, &env_map(&vars), Some(&exe)),
            Some(exe_shared.clone())
        );

        // 6. XDG_DATA_HOME then ~/.local/share.
        fs::remove_dir_all(&exe_shared).unwrap();
        fs::remove_dir_all(&exe_root.join("config")).unwrap();
        assert_eq!(
            resolve_agents_dir_with(&data_dir, &home, &env_map(&vars), Some(&exe)),
            Some(xdg_agents.clone())
        );
        fs::remove_dir_all(&xdg_agents).unwrap();
        assert_eq!(
            resolve_agents_dir_with(&data_dir, &home, &env_map(&vars), Some(&exe)),
            Some(local_agents.clone())
        );
        fs::remove_dir_all(&local_agents).unwrap();
        assert_eq!(
            resolve_agents_dir_with(&data_dir, &home, &env_map(&vars), Some(&exe)),
            None
        );
    }

    #[test]
    fn at5_panel_capabilities_match_toml_for_every_agent_and_auth_kind() {
        let cases: [(&str, AgentKind); 9] = [
            ("claude", AgentKind::Claude),
            ("codex", AgentKind::Codex),
            ("agy", AgentKind::Antigravity),
            ("pi", AgentKind::Pi),
            ("opencode", AgentKind::Opencode),
            ("omp", AgentKind::Omp),
            ("kimi", AgentKind::Kimi),
            ("zcode", AgentKind::Zcode),
            ("grok", AgentKind::Grok),
        ];
        let dir = repo_agents_dir();
        for (id, agent) in cases {
            let config = load_agent_config_from_dir(&dir, id)
                .unwrap_or_else(|err| panic!("{id}: {err}"));
            for auth in [None, Some(AuthKind::OAuth), Some(AuthKind::ApiKey)] {
                for probe in [None, Some(true), Some(false)] {
                    let expected = config.capabilities(auth, probe);
                    let actual = crate::api::profiles::runtime_capabilities_for_paths(
                        agent,
                        auth,
                        probe,
                        Path::new(""),
                        Path::new(""),
                    );
                    assert_eq!(actual.supported, expected.supported, "{id}/{auth:?}/{probe:?}");
                    assert_eq!(
                        actual.supports_default_model, expected.supports_default_model,
                        "{id}/{auth:?}/{probe:?}"
                    );
                    assert_eq!(
                        actual.supports_global_thinking, expected.supports_global_thinking,
                        "{id}/{auth:?}/{probe:?}"
                    );
                    assert_eq!(
                        actual.supports_per_model_thinking,
                        expected.supports_per_model_thinking,
                        "{id}/{auth:?}/{probe:?}"
                    );
                    assert_eq!(actual.thinking_levels, expected.thinking_levels, "{id}/{auth:?}");
                    assert_eq!(
                        actual.per_model_thinking_levels, expected.per_model_thinking_levels,
                        "{id}/{auth:?}"
                    );
                    assert_eq!(
                        actual.supports_subagent_model, expected.supports_subagent_model,
                        "{id}/{auth:?}/{probe:?}"
                    );
                    assert_eq!(
                        actual.supports_subagent_thinking, expected.supports_subagent_thinking,
                        "{id}/{auth:?}/{probe:?}"
                    );
                    assert_eq!(
                        actual.subagent_thinking_levels, expected.subagent_thinking_levels,
                        "{id}/{auth:?}"
                    );
                    assert_eq!(
                        actual.supports_auto_compact_toggle,
                        expected.supports_auto_compact_toggle,
                        "{id}/{auth:?}"
                    );
                    assert_eq!(
                        actual.supports_auto_compact_trigger,
                        expected.supports_auto_compact_trigger,
                        "{id}/{auth:?}"
                    );
                    assert_eq!(
                        actual.supports_per_model_compact, expected.supports_per_model_compact,
                        "{id}/{auth:?}"
                    );
                    assert_eq!(
                        actual.supports_keep_recent_tokens,
                        expected.supports_keep_recent_tokens,
                        "{id}/{auth:?}"
                    );
                    assert_eq!(
                        actual.min_compact_tokens, expected.min_compact_tokens,
                        "{id}/{auth:?}"
                    );
                    assert_eq!(actual.setting_notes, expected.setting_notes, "{id}/{auth:?}");
                    assert_eq!(actual.note, expected.note, "{id}/{auth:?}");
                    assert_eq!(actual, expected, "{id}/{auth:?}/{probe:?} field drift");

                    // AT5 ②: every effective partial_note is surfaced under the
                    // TOML setting name.
                    for name in RUNTIME_SETTING_NAMES {
                        let spec = config
                            .runtime
                            .get(name)
                            .expect("runtime setting")
                            .effective(auth);
                        let expected_note = (spec.support == RuntimeSupport::Partial)
                            .then(|| spec.partial_note.clone())
                            .flatten()
                            .map(|note| note.trim().to_string())
                            .filter(|note| !note.is_empty());
                        assert_eq!(
                            actual.setting_notes.get(name).cloned(),
                            expected_note,
                            "{id}/{auth:?}/{name} setting_notes"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn d24_every_supported_setting_writes_its_declared_path_and_key() {
        use crate::models::ProfileRuntimeSettings;
        use crate::providers::RuntimeApplyContext;
        use crate::providers::antigravity;
        use crate::providers::claude::ClaudeProvider;
        use crate::providers::codex::CodexProvider;
        use crate::providers::grok::GrokProvider;
        use crate::providers::kimi;
        use crate::providers::opencode::OpencodeProvider;
        use crate::providers::pi;
        use crate::providers::AgentProvider;
        use serde_json::Value as JsonValue;

        fn read_json(path: &Path) -> JsonValue {
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
        }

        fn read_toml(path: &Path) -> DocumentMut {
            fs::read_to_string(path).unwrap().parse().unwrap()
        }

        fn assert_json_key(doc: &JsonValue, key: &str, context: &str) {
            let mut current = doc;
            for segment in key.split('.') {
                // `providers.<provider>.models.<model>.variants` etc. are
                // placeholders in the TOML; any non-empty object entry is
                // acceptable for the placeholder segment.
                if segment.starts_with('<') && segment.ends_with('>') {
                    let map = current.as_object().unwrap_or_else(|| {
                        panic!("{context}: placeholder {segment} parent is not an object")
                    });
                    let first = map.values().next().unwrap_or_else(|| {
                        panic!("{context}: placeholder {segment} has no entries")
                    });
                    current = first;
                } else if segment.contains('+') {
                    for part in segment.split('+') {
                        assert_json_key(current, part, context);
                    }
                    return;
                } else if segment.ends_with("[]") {
                    let name = segment.trim_end_matches("[]");
                    current = current
                        .get(name)
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .unwrap_or_else(|| panic!("{context}: missing {key}"));
                } else {
                    current = current
                        .get(segment)
                        .unwrap_or_else(|| panic!("{context}: missing {key}"));
                }
            }
        }

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let account_home = tmp.path().join("account");
        let codex_home = tmp.path().join("codex");
        let kimi_home = tmp.path().join("kimi");
        for dir in [&home, &account_home, &codex_home, &kimi_home] {
            fs::create_dir_all(dir).unwrap();
        }

        let model = "test-model";
        let level = "high";

        for id in AGENT_CONFIG_IDS {
            let config = embedded_config(id);
            for setting in RUNTIME_SETTING_NAMES {
                let spec = config.runtime.get(setting).unwrap();
                if !spec.support.is_supported() {
                    continue;
                }
                let write_file = spec.write_file.as_deref().unwrap();
                let write_key = spec.write_key.as_deref().unwrap();
                let write_format = spec.write_format.as_deref().unwrap();

                // Fresh per-setting target dirs so every assertion sees only
                // the write produced by this setting.
                let round = tmp.path().join(format!("{id}-{setting}"));
                let round_home = round.join("home");
                let round_account = round.join("account");
                let round_codex = round.join("codex");
                let round_kimi = round.join("kimi");
                for dir in [&round_home, &round_account, &round_codex, &round_kimi] {
                    fs::create_dir_all(dir).unwrap();
                }

                let mut ctx = RuntimeApplyContext {
                    is_third_party_api: false,
                    provider_id: Some("test-provider".to_string()),
                    ..Default::default()
                };
                ctx.model_windows
                    .insert(model.to_string(), 1_000_000);

                match (id, setting) {
                    ("claude", "default_model") => {
                        let path = round_home.join(".claude/settings.json");
                        let settings = ProfileRuntimeSettings {
                            default_model: Some(model.to_string()),
                            ..Default::default()
                        };
                        ClaudeProvider::apply_runtime_settings_to_file(&path, &settings, &ctx)
                            .unwrap();
                        let doc = read_json(&path);
                        assert_json_key(&doc, "model", "claude default_model");
                    }
                    ("claude", "default_thinking") => {
                        let path = round_home.join(".claude/settings.json");
                        let settings = ProfileRuntimeSettings {
                            default_model: Some(model.to_string()),
                            default_thinking_level: Some(level.to_string()),
                            ..Default::default()
                        };
                        ClaudeProvider::apply_runtime_settings_to_file(&path, &settings, &ctx)
                            .unwrap();
                        let doc = read_json(&path);
                        assert_json_key(&doc, "modelSettings.test-model.effortLevel", setting);
                    }
                    ("claude", "per_model_thinking") => {
                        let path = round_home.join(".claude/settings.json");
                        let settings = ProfileRuntimeSettings {
                            model_thinking_levels: HashMap::from([(
                                model.to_string(),
                                level.to_string(),
                            )]),
                            ..Default::default()
                        };
                        ClaudeProvider::apply_runtime_settings_to_file(&path, &settings, &ctx)
                            .unwrap();
                        assert_json_key(
                            &read_json(&path),
                            "modelSettings.test-model.effortLevel",
                            setting,
                        );
                    }
                    ("claude", "subagent_model") => {
                        let path = round_home.join(".claude/settings.json");
                        let settings = ProfileRuntimeSettings {
                            subagent_model: Some(model.to_string()),
                            ..Default::default()
                        };
                        ClaudeProvider::apply_runtime_settings_to_file(&path, &settings, &ctx)
                            .unwrap();
                        assert_json_key(
                            &read_json(&path),
                            "env.CLAUDE_CODE_SUBAGENT_MODEL",
                            setting,
                        );
                    }
                    ("claude", "subagent_thinking") => {
                        let path = round_home.join(".claude/settings.json");
                        let settings = ProfileRuntimeSettings {
                            subagent_thinking_level: Some(level.to_string()),
                            ..Default::default()
                        };
                        ClaudeProvider::apply_runtime_settings_to_file(&path, &settings, &ctx)
                            .unwrap();
                        assert_json_key(
                            &read_json(&path),
                            "env.CLAUDE_CODE_SUBAGENT_EFFORT",
                            setting,
                        );
                    }
                    ("claude", "compact_toggle") => {
                        let path = round_home.join(".claude/settings.json");
                        let settings = ProfileRuntimeSettings {
                            auto_compact_enabled: Some(true),
                            ..Default::default()
                        };
                        ClaudeProvider::apply_runtime_settings_to_file(&path, &settings, &ctx)
                            .unwrap();
                        assert_json_key(&read_json(&path), "autoCompactEnabled", setting);
                    }
                    ("claude", "compact_trigger") => {
                        let path = round_home.join(".claude/settings.json");
                        let settings = ProfileRuntimeSettings {
                            auto_compact_trigger_tokens: Some(200_000),
                            ..Default::default()
                        };
                        ClaudeProvider::apply_runtime_settings_to_file(&path, &settings, &ctx)
                            .unwrap();
                        assert_json_key(&read_json(&path), "autoCompactWindow", setting);
                    }
                    ("claude", "compact_per_model") => {
                        let path = round_home.join(".claude/settings.json");
                        let settings = ProfileRuntimeSettings {
                            model_compact_overrides: HashMap::from([(
                                model.to_string(),
                                200_000,
                            )]),
                            ..Default::default()
                        };
                        ClaudeProvider::apply_runtime_settings_to_file(&path, &settings, &ctx)
                            .unwrap();
                        assert_json_key(
                            &read_json(&path),
                            "modelSettings.test-model.autoCompactWindow",
                            setting,
                        );
                    }
                    ("codex", "default_model") => {
                        CodexProvider::apply_runtime_settings_to_dir(
                            &round_codex,
                            &ProfileRuntimeSettings {
                                default_model: Some(model.to_string()),
                                ..Default::default()
                            },
                            &ctx,
                            Path::new(""),
                        )
                        .unwrap();
                        let doc = read_toml(&round_codex.join("config.toml"));
                        assert!(doc.get("model").is_some(), "{setting}");
                    }
                    ("codex", "default_thinking") => {
                        CodexProvider::apply_runtime_settings_to_dir(
                            &round_codex,
                            &ProfileRuntimeSettings {
                                default_thinking_level: Some(level.to_string()),
                                ..Default::default()
                            },
                            &ctx,
                            Path::new(""),
                        )
                        .unwrap();
                        let doc = read_toml(&round_codex.join("config.toml"));
                        assert!(doc.get("model_reasoning_effort").is_some(), "{setting}");
                    }
                    ("codex", "per_model_thinking") => {
                        let ctx = RuntimeApplyContext {
                            is_third_party_api: true,
                            ..ctx.clone()
                        };
                        fs::write(
                            round_codex.join("agent-panel-model-catalog.json"),
                            format!("{{\"models\":[{{\"slug\":\"{model}\"}}]}}"),
                        )
                        .unwrap();
                        CodexProvider::apply_runtime_settings_to_dir(
                            &round_codex,
                            &ProfileRuntimeSettings {
                                model_thinking_levels: HashMap::from([(
                                    model.to_string(),
                                    level.to_string(),
                                )]),
                                ..Default::default()
                            },
                            &ctx,
                            Path::new(""),
                        )
                        .unwrap();
                        let catalog = read_json(
                            &round_codex.join("agent-panel-model-catalog.json"),
                        );
                        assert_json_key(
                            &catalog,
                            "models[].default_reasoning_level",
                            setting,
                        );
                    }
                    ("codex", "subagent_model") => {
                        CodexProvider::apply_runtime_settings_to_dir(
                            &round_codex,
                            &ProfileRuntimeSettings {
                                subagent_model: Some(model.to_string()),
                                ..Default::default()
                            },
                            &ctx,
                            Path::new(""),
                        )
                        .unwrap();
                        let doc = read_toml(&round_codex.join("config.toml"));
                        assert!(
                            doc.get("agents")
                                .and_then(Item::as_table)
                                .and_then(|t| t.get("default_subagent_model"))
                                .is_some(),
                            "{setting}"
                        );
                    }
                    ("codex", "subagent_thinking") => {
                        CodexProvider::apply_runtime_settings_to_dir(
                            &round_codex,
                            &ProfileRuntimeSettings {
                                subagent_thinking_level: Some(level.to_string()),
                                ..Default::default()
                            },
                            &ctx,
                            Path::new(""),
                        )
                        .unwrap();
                        let doc = read_toml(&round_codex.join("config.toml"));
                        assert!(
                            doc.get("agents")
                                .and_then(Item::as_table)
                                .and_then(|t| t.get("default_subagent_reasoning_effort"))
                                .is_some(),
                            "{setting}"
                        );
                    }
                    ("codex", "compact_trigger") => {
                        CodexProvider::apply_runtime_settings_to_dir(
                            &round_codex,
                            &ProfileRuntimeSettings {
                                auto_compact_trigger_tokens: Some(200_000),
                                ..Default::default()
                            },
                            &ctx,
                            Path::new(""),
                        )
                        .unwrap();
                        let doc = read_toml(&round_codex.join("config.toml"));
                        assert!(
                            doc.get("model_auto_compact_token_limit").is_some(),
                            "{setting}"
                        );
                    }
                    ("codex", "compact_per_model") => {
                        let ctx = RuntimeApplyContext {
                            is_third_party_api: true,
                            ..ctx.clone()
                        };
                        fs::write(
                            round_codex.join("agent-panel-model-catalog.json"),
                            format!("{{\"models\":[{{\"slug\":\"{model}\"}}]}}"),
                        )
                        .unwrap();
                        CodexProvider::apply_runtime_settings_to_dir(
                            &round_codex,
                            &ProfileRuntimeSettings {
                                model_compact_overrides: HashMap::from([(
                                    model.to_string(),
                                    200_000,
                                )]),
                                ..Default::default()
                            },
                            &ctx,
                            Path::new(""),
                        )
                        .unwrap();
                        let catalog = read_json(
                            &round_codex.join("agent-panel-model-catalog.json"),
                        );
                        assert_json_key(
                            &catalog,
                            "models[].auto_compact_token_limit",
                            setting,
                        );
                    }
                    ("agy", "default_model") => {
                        antigravity::apply_runtime_settings_to_account_home(
                            &round_account,
                            &ProfileRuntimeSettings {
                                default_model: Some(model.to_string()),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        let doc =
                            read_json(&round_account.join(".gemini/antigravity-cli/settings.json"));
                        assert_json_key(&doc, "model", setting);
                    }
                    ("agy", "default_thinking") => {
                        antigravity::apply_runtime_settings_to_account_home(
                            &round_account,
                            &ProfileRuntimeSettings {
                                default_model: Some(model.to_string()),
                                default_thinking_level: Some(level.to_string()),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        let doc =
                            read_json(&round_account.join(".gemini/antigravity-cli/settings.json"));
                        assert_json_key(&doc, "model", setting);
                    }
                    ("agy", "compact_trigger") => {
                        antigravity::apply_runtime_settings_to_account_home(
                            &round_account,
                            &ProfileRuntimeSettings {
                                auto_compact_trigger_tokens: Some(20_000),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        let env = fs::read_to_string(
                            round_account.join(".gemini/antigravity-cli/.codinghub-env"),
                        )
                        .unwrap();
                        assert!(env.contains("AGY_CLI_AUTO_COMPACT_OVERRIDE"), "{setting}");
                    }
                    ("pi", setting @ ("default_model"
                    | "default_thinking"
                    | "per_model_thinking"
                    | "subagent_model"
                    | "subagent_thinking"
                    | "compact_toggle"
                    | "compact_trigger"
                    | "compact_keep_recent"
                    | "compact_per_model")) => {
                        let path = round_home.join(".pi/agent/settings.json");
                        fs::create_dir_all(path.parent().unwrap()).unwrap();
                        let settings = match setting {
                            "default_model" => ProfileRuntimeSettings {
                                default_model: Some(model.to_string()),
                                ..Default::default()
                            },
                            "default_thinking" => ProfileRuntimeSettings {
                                default_thinking_level: Some(level.to_string()),
                                ..Default::default()
                            },
                            "per_model_thinking" => ProfileRuntimeSettings {
                                model_thinking_levels: HashMap::from([(
                                    model.to_string(),
                                    level.to_string(),
                                )]),
                                ..Default::default()
                            },
                            "subagent_model" => ProfileRuntimeSettings {
                                subagent_model: Some(model.to_string()),
                                ..Default::default()
                            },
                            "subagent_thinking" => ProfileRuntimeSettings {
                                subagent_thinking_level: Some(level.to_string()),
                                ..Default::default()
                            },
                            "compact_toggle" => ProfileRuntimeSettings {
                                auto_compact_enabled: Some(true),
                                ..Default::default()
                            },
                            "compact_trigger" => ProfileRuntimeSettings {
                                auto_compact_trigger_tokens: Some(200_000),
                                ..Default::default()
                            },
                            "compact_keep_recent" => ProfileRuntimeSettings {
                                auto_compact_keep_recent_tokens: Some(20_000),
                                ..Default::default()
                            },
                            _ => ProfileRuntimeSettings {
                                model_compact_overrides: HashMap::from([(
                                    model.to_string(),
                                    200_000,
                                )]),
                                model_keep_recent_overrides: HashMap::from([(
                                    model.to_string(),
                                    20_000,
                                )]),
                                ..Default::default()
                            },
                        };
                        pi::apply_runtime_settings_to_settings_path(
                            &path,
                            &settings,
                            &RuntimeApplyContext {
                                pi_subagents_installed: Some(true),
                                ..ctx.clone()
                            },
                        )
                        .unwrap();
                        let doc = read_json(&path);
                        match setting {
                            "default_model" => {
                                assert_json_key(&doc, "defaultProvider", setting);
                                assert_json_key(&doc, "defaultModel", setting);
                            }
                            "default_thinking" => {
                                assert_json_key(&doc, "defaultThinkingLevel", setting)
                            }
                            "per_model_thinking" => {
                                assert_json_key(&doc, "modelThinkingLevels", setting)
                            }
                            "subagent_model" => {
                                assert_json_key(&doc, "subagents.defaultModel", setting)
                            }
                            "subagent_thinking" => {
                                assert_json_key(&doc, "subagents.defaultThinking", setting)
                            }
                            "compact_toggle" => {
                                assert_json_key(&doc, "compaction.enabled", setting)
                            }
                            "compact_trigger" => {
                                assert_json_key(&doc, "compaction.reserveTokens", setting)
                            }
                            "compact_keep_recent" => {
                                assert_json_key(&doc, "compaction.keepRecentTokens", setting)
                            }
                            _ => {
                                assert_json_key(&doc, "compaction.modelOverrides", setting);
                                let overrides = doc
                                    .get("compaction")
                                    .and_then(|v| v.get("modelOverrides"))
                                    .and_then(|v| v.as_object())
                                    .expect("modelOverrides object");
                                let entry = overrides.values().next().expect("one override");
                                assert!(entry.get("reserveTokens").is_some(), "{setting}");
                                assert!(entry.get("keepRecentTokens").is_some(), "{setting}");
                            }
                        }
                    }
                    ("opencode", "default_model") => {
                        let mut settings = ProfileRuntimeSettings {
                            default_model: Some(model.to_string()),
                            ..Default::default()
                        };
                        let dir = round_home.join(".config/opencode");
                        fs::create_dir_all(&dir).unwrap();
                        let path = dir.join("opencode.json");
                        OpencodeProvider
                            .apply_runtime_settings_only(&round_home, &settings, &ctx)
                            .unwrap();
                        assert_json_key(&read_json(&path), "model", setting);
                        settings.default_model = None;
                    }
                    ("opencode", "per_model_thinking") => {
                        // OpenCode's per-model variants are written from the
                        // model catalog (`opencodeModelConfigs`) — the runtime
                        // settings channel only carries the provider id.
                        let dir = round_home.join(".config/opencode");
                        fs::create_dir_all(&dir).unwrap();
                        let payload = crate::models::SecretPayload {
                            provider_options: HashMap::from([
                                (
                                    "opencodeProviderId".to_string(),
                                    "test-provider".to_string(),
                                ),
                                (
                                    "opencodeModelConfigs".to_string(),
                                    format!(
                                        "[{{\"id\":\"{model}\",\"variants\":{{\"{level}\":{{\"reasoning_effort\":\"{level}\"}}}}}}]"
                                    ),
                                ),
                            ]),
                            ..Default::default()
                        };
                        OpencodeProvider
                            .apply_to_default(&round_home, &payload)
                            .unwrap();
                        let doc = read_json(&dir.join("opencode.json"));
                        // OpenCode's TOML declares the abstract `providers.*`
                        // path; the v2 config schema on disk uses the singular
                        // `provider.*` key. Assert the real written leaf path.
                        assert_json_key(
                            &doc,
                            "provider.test-provider.models.test-model.variants",
                            setting,
                        );
                    }
                    ("opencode", "subagent_model") => {
                        let dir = round_home.join(".config/opencode");
                        fs::create_dir_all(&dir).unwrap();
                        let path = dir.join("opencode.json");
                        OpencodeProvider
                            .apply_runtime_settings_only(
                                &round_home,
                                &ProfileRuntimeSettings {
                                    subagent_model: Some(model.to_string()),
                                    ..Default::default()
                                },
                                &ctx,
                            )
                            .unwrap();
                        let doc = read_json(&path);
                        // TOML `agents.*` maps to the on-disk `agent.*` key.
                        assert_json_key(&doc, "agent.explore.model", setting);
                        assert_json_key(&doc, "agent.general.model", setting);
                    }
                    ("opencode", "subagent_thinking") => {
                        let dir = round_home.join(".config/opencode");
                        fs::create_dir_all(&dir).unwrap();
                        let path = dir.join("opencode.json");
                        OpencodeProvider
                            .apply_runtime_settings_only(
                                &round_home,
                                &ProfileRuntimeSettings {
                                    subagent_model: Some(model.to_string()),
                                    subagent_thinking_level: Some(level.to_string()),
                                    ..Default::default()
                                },
                                &ctx,
                            )
                            .unwrap();
                        let doc = read_json(&path);
                        assert_json_key(&doc, "agent.explore.variant", setting);
                        assert_json_key(&doc, "agent.general.variant", setting);
                    }
                    ("opencode", "compact_toggle") => {
                        let dir = round_home.join(".config/opencode");
                        fs::create_dir_all(&dir).unwrap();
                        let path = dir.join("opencode.json");
                        OpencodeProvider
                            .apply_runtime_settings_only(
                                &round_home,
                                &ProfileRuntimeSettings {
                                    auto_compact_enabled: Some(true),
                                    ..Default::default()
                                },
                                &ctx,
                            )
                            .unwrap();
                        assert_json_key(&read_json(&path), "compaction.auto", setting);
                    }
                    ("opencode", "compact_trigger") => {
                        let dir = round_home.join(".config/opencode");
                        fs::create_dir_all(&dir).unwrap();
                        let path = dir.join("opencode.json");
                        OpencodeProvider
                            .apply_runtime_settings_only(
                                &round_home,
                                &ProfileRuntimeSettings {
                                    auto_compact_trigger_tokens: Some(20_000),
                                    ..Default::default()
                                },
                                &ctx,
                            )
                            .unwrap();
                        assert_json_key(&read_json(&path), "compaction.buffer", setting);
                    }
                    ("opencode", "compact_keep_recent") => {
                        let dir = round_home.join(".config/opencode");
                        fs::create_dir_all(&dir).unwrap();
                        let path = dir.join("opencode.json");
                        OpencodeProvider
                            .apply_runtime_settings_only(
                                &round_home,
                                &ProfileRuntimeSettings {
                                    auto_compact_keep_recent_tokens: Some(20_000),
                                    ..Default::default()
                                },
                                &ctx,
                            )
                            .unwrap();
                        assert_json_key(&read_json(&path), "compaction.keep.tokens", setting);
                    }
                    ("kimi", "default_model") => {
                        kimi::apply_kimi_runtime_settings(
                            &round_kimi,
                            &ProfileRuntimeSettings {
                                default_model: Some(model.to_string()),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        let doc = read_toml(&round_kimi.join("config.toml"));
                        assert!(doc.get("default_model").is_some(), "{setting}");
                    }
                    ("kimi", "default_thinking") => {
                        kimi::apply_kimi_runtime_settings(
                            &round_kimi,
                            &ProfileRuntimeSettings {
                                default_thinking_level: Some(level.to_string()),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        let doc = read_toml(&round_kimi.join("config.toml"));
                        assert!(
                            doc.get("thinking")
                                .and_then(Item::as_table)
                                .and_then(|t| t.get("effort"))
                                .is_some(),
                            "{setting}"
                        );
                    }
                    ("kimi", "subagent_model") => {
                        kimi::apply_kimi_runtime_settings(
                            &round_kimi,
                            &ProfileRuntimeSettings {
                                subagent_model: Some(model.to_string()),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        let doc = read_toml(&round_kimi.join("config.toml"));
                        assert!(
                            doc.get("secondary_model")
                                .and_then(Item::as_table)
                                .and_then(|t| t.get("default_model"))
                                .is_some(),
                            "{setting}"
                        );
                    }
                    ("kimi", "subagent_thinking") => {
                        kimi::apply_kimi_runtime_settings(
                            &round_kimi,
                            &ProfileRuntimeSettings {
                                subagent_model: Some(model.to_string()),
                                subagent_thinking_level: Some(level.to_string()),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        let doc = read_toml(&round_kimi.join("config.toml"));
                        assert!(
                            doc.get("secondary_model")
                                .and_then(Item::as_table)
                                .and_then(|t| t.get("default_effort"))
                                .is_some(),
                            "{setting}"
                        );
                    }
                    ("grok", "subagent_model") => {
                        let dir = round_home.join(".grok");
                        fs::create_dir_all(&dir).unwrap();
                        GrokProvider::apply_runtime_settings_to_dir(
                            &dir,
                            &ProfileRuntimeSettings {
                                subagent_model: Some(model.to_string()),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        let doc = read_toml(&dir.join("config.toml"));
                        assert!(
                            doc.get("subagents")
                                .and_then(Item::as_table)
                                .and_then(|t| t.get("models"))
                                .and_then(Item::as_table)
                                .and_then(|t| t.get("explore"))
                                .is_some(),
                            "{setting}"
                        );
                    }
                    ("agy", "subagent_model") => {
                        assert_eq!(write_file, "agent-default-runtime-settings.json");
                        continue;
                    }
                    other => panic!("unexpected supported setting {other:?}"),
                }

                // D2.4: the TOML-declared relative file must really exist,
                // with Codex mapped to the temp `$CODEX_HOME` and Kimi to the
                // temp `{account_home}` (C168 ②/①).
                let declared_path = if let Some(rest) = write_file.strip_prefix("{account_home}/") {
                    round_account.join(rest)
                } else if id == "codex" {
                    write_file
                        .strip_prefix("~/.codex/")
                        .map(|rest| round_codex.join(rest))
                        .unwrap_or_else(|| round_codex.join(write_file.trim_start_matches("~/")))
                } else if id == "kimi" {
                    write_file
                        .strip_prefix("~/.kimi/")
                        .map(|rest| round_kimi.join(rest))
                        .unwrap_or_else(|| round_kimi.join(write_file.trim_start_matches("~/")))
                } else {
                    write_file
                        .strip_prefix("~/")
                        .map(|rest| round_home.join(rest))
                        .unwrap_or_else(|| round_home.join(write_file))
                };
                assert!(
                    declared_path.is_file(),
                    "{id}/{setting}: TOML write_file {write_file:?} not written at {}",
                    declared_path.display()
                );
                if write_format == "env" {
                    let env_text = fs::read_to_string(&declared_path).unwrap();
                    assert!(
                        env_text.contains(write_key),
                        "{id}/{setting}: env key {write_key:?} missing from {}",
                        declared_path.display()
                    );
                }
            }
        }
    }
}
