use super::*;

// ===========================================================================
// A. config/vendors/*.toml 预设加载
// ===========================================================================

/// 内置供应商预设 id（与前端 `vendorRegistry.ts` 一一对应）。
pub const VENDOR_IDS: [&str; 7] = [
    "glm",
    "kimi",
    "deepseek",
    "opencode",
    "volcengine",
    "commandcode",
    "custom",
];

pub(super) const EMBEDDED_VENDOR_CONFIGS: [(&str, &str); 7] = [
    ("glm", include_str!("../../../../config/vendors/glm.toml")),
    ("kimi", include_str!("../../../../config/vendors/kimi.toml")),
    (
        "deepseek",
        include_str!("../../../../config/vendors/deepseek.toml"),
    ),
    (
        "opencode",
        include_str!("../../../../config/vendors/opencode.toml"),
    ),
    (
        "volcengine",
        include_str!("../../../../config/vendors/volcengine.toml"),
    ),
    (
        "commandcode",
        include_str!("../../../../config/vendors/commandcode.toml"),
    ),
    ("custom", include_str!("../../../../config/vendors/custom.toml")),
];

#[derive(Debug, Clone, Default, Deserialize)]
pub struct VendorBindingFile {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub default_model: String,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub default_subagent_model: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub claude_model_slot: Option<String>,
    #[serde(default)]
    pub claude_sonnet_model: Option<String>,
    #[serde(default)]
    pub claude_fable_model: Option<String>,
    #[serde(default)]
    pub claude_enable_1m_suffix: Option<bool>,
    #[serde(default)]
    pub claude_auth_mode: Option<String>,
    #[serde(default)]
    pub claude_extra_options: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub codex_wire_api: Option<String>,
    #[serde(default)]
    pub pi_native_builtin: Option<bool>,
    #[serde(default)]
    pub pi_exclusive_provider: Option<bool>,
    #[serde(default)]
    pub pi_display_name: Option<String>,
    #[serde(default)]
    pub models_url_override: Option<String>,
    #[serde(default)]
    pub protocol_badge: Option<String>,
    #[serde(default)]
    pub hint: Option<String>,
    #[serde(default)]
    pub compat_notice: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VendorVariantFile {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub label_en: Option<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub billing_note: Option<String>,
    #[serde(default)]
    pub claude: Option<VendorBindingFile>,
    #[serde(default)]
    pub codex: Option<VendorBindingFile>,
    #[serde(default)]
    pub pi: Option<VendorBindingFile>,
    #[serde(default)]
    pub generic: Option<VendorBindingFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VendorPresetFile {
    #[serde(default)]
    pub schema_version: Option<i64>,
    pub id: String,
    #[serde(default)]
    pub order: Option<i64>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub label_en: Option<String>,
    #[serde(default)]
    pub short_label: String,
    #[serde(default)]
    pub short_label_en: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub description_en: Option<String>,
    #[serde(default)]
    pub api_key_placeholder: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub variants: Vec<VendorVariantFile>,
    /// 阶段 137 S1（I-284）：可选逐模型思考等级兜底表
    /// （`[reasoning_levels]`，模型 id → 等级数组）。上游未返回等级时
    /// 刷新/读取路径据此兜底；未配置的供应商为 `None`。
    #[serde(default)]
    pub reasoning_levels: Option<BTreeMap<String, Vec<String>>>,
}

pub(super) fn toml_table_to_json(table: &Table) -> Value {
    let mut obj = serde_json::Map::new();
    for (key, item) in table.iter() {
        obj.insert(key.to_string(), toml_item_to_json(item));
    }
    Value::Object(obj)
}

pub(super) fn toml_value_to_json(value: &toml_edit::Value) -> Value {
    match value {
        toml_edit::Value::String(s) => Value::String(s.value().clone()),
        toml_edit::Value::Integer(i) => json!(i.value()),
        toml_edit::Value::Float(f) => serde_json::Number::from_f64(*f.value())
            .map(Value::Number)
            .unwrap_or(Value::Null),
        toml_edit::Value::Boolean(b) => Value::Bool(*b.value()),
        toml_edit::Value::Datetime(dt) => Value::String(dt.to_string()),
        // 阶段 137 S1：数组/内联表须递归转换（`[reasoning_levels]` 的等级
        // 数组及绑定 `models` 数组在此前会被误转成 null）。
        toml_edit::Value::Array(arr) => {
            Value::Array(arr.iter().map(toml_value_to_json).collect())
        }
        toml_edit::Value::InlineTable(table) => Value::Object(
            table
                .iter()
                .map(|(key, value)| (key.to_string(), toml_value_to_json(value)))
                .collect(),
        ),
    }
}

pub(super) fn toml_item_to_json(item: &Item) -> Value {
    match item {
        Item::None => Value::Null,
        Item::Value(value) => toml_value_to_json(value),
        Item::Table(table) => toml_table_to_json(table),
        Item::ArrayOfTables(arr) => {
            Value::Array(arr.iter().map(toml_table_to_json).collect())
        }
    }
}

/// 解析并校验一份供应商预设 TOML（schema_version=1、id 非空、variants 非空）。
pub fn parse_vendor_preset_toml(raw: &str) -> Result<VendorPresetFile, String> {
    let doc: DocumentMut = raw
        .parse()
        .map_err(|e| format!("vendor presets TOML parse failed: {e}"))?;
    let value = toml_table_to_json(doc.as_table());
    let preset: VendorPresetFile =
        serde_json::from_value(value).map_err(|e| format!("vendor presets shape invalid: {e}"))?;
    if preset.schema_version != Some(1) {
        return Err(format!(
            "vendor {} schema_version must be 1",
            preset.id
        ));
    }
    if preset.id.trim().is_empty() || preset.variants.is_empty() {
        return Err("vendor preset id/variants must be non-empty".to_string());
    }
    Ok(preset)
}

pub(super) fn embedded_vendor_preset(id: &str) -> VendorPresetFile {
    let raw = EMBEDDED_VENDOR_CONFIGS
        .iter()
        .find(|(k, _)| *k == id)
        .map(|(_, v)| *v)
        .unwrap_or_else(|| panic!("no embedded vendor preset for id {id}"));
    parse_vendor_preset_toml(raw)
        .unwrap_or_else(|err| panic!("embedded config/vendors/{id}.toml is invalid: {err}"))
}

pub(super) fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).and_then(|value| {
        let text = value.to_string_lossy();
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    })
}

/// 解析当前生效的 vendors 目录（首个存在者）：`CODINGHUB_VENDORS_DIR` 覆盖
/// → `CARGO_MANIFEST_DIR/../config/vendors`（运行与编译期）→
/// `../config/vendors`（相对当前工作目录）→ exe 祖先下 `config/vendors` /
/// `share/codinghub/config/vendors` → XDG / `~/.local/share` 下同构路径。
/// 全部缺失时返回 `None`，逐文件回退编译期内嵌副本。
pub(super) fn resolve_vendors_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = non_empty_env_path("CODINGHUB_VENDORS_DIR") {
        candidates.push(dir);
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("../config/vendors"));
        candidates.push(cwd.join("config/vendors"));
    }
    if let Some(manifest) = non_empty_env_path("CARGO_MANIFEST_DIR") {
        candidates.push(manifest.join("../config/vendors"));
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors() {
            candidates.push(ancestor.join("config/vendors"));
            candidates.push(ancestor.join("share/codinghub/config/vendors"));
        }
    }
    // 编译期清单目录兜底（仅 debug/test 启用；release 构建不把构建机绝对路径打进二进制）
    #[cfg(any(test, debug_assertions))]
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../config/vendors"));
    if let Some(xdg) = non_empty_env_path("XDG_DATA_HOME") {
        candidates.push(xdg.join("codinghub/config/vendors"));
    }
    if let Some(home) = non_empty_env_path("HOME") {
        candidates.push(home.join(".local/share/codinghub/config/vendors"));
    }
    candidates.into_iter().find(|dir| dir.is_dir())
}

pub(crate) fn load_builtin_vendor_presets_with_dir(
    dir: Option<&FsPath>,
) -> Vec<VendorPresetFile> {
    let mut out: Vec<VendorPresetFile> = Vec::new();
    for id in VENDOR_IDS {
        let loaded = dir.and_then(|dir| {
            let path = dir.join(format!("{id}.toml"));
            if !path.is_file() {
                return None;
            }
            let raw = match std::fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(err) => {
                    eprintln!(
                        "vendor presets {} 读取失败，回退内嵌版本: {err}",
                        path.display()
                    );
                    return None;
                }
            };
            match parse_vendor_preset_toml(&raw) {
                Ok(preset) if preset.id == id => Some(preset),
                Ok(other) => {
                    eprintln!(
                        "vendor presets {} 校验失败（id={}），回退内嵌版本",
                        path.display(),
                        other.id
                    );
                    None
                }
                Err(err) => {
                    eprintln!(
                        "vendor presets {} 校验失败，回退内嵌版本: {err}",
                        path.display()
                    );
                    None
                }
            }
        });
        out.push(loaded.unwrap_or_else(|| embedded_vendor_preset(id)));
    }
    out.sort_by(|a, b| {
        a.order
            .unwrap_or(i64::MAX)
            .cmp(&b.order.unwrap_or(i64::MAX))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// 仅内置 6 供应商（磁盘优先、内嵌兜底），按 `order` 升序。
/// 阶段 138 S3：业务读取一律走 [`load_vendor_presets`] 合并版（内置 +
/// 用户、用户排在 `custom` 之前），不留第二条读取路径。
pub(crate) fn load_builtin_vendor_presets() -> Vec<VendorPresetFile> {
    load_builtin_vendor_presets_with_dir(resolve_vendors_dir().as_deref())
}

/// 合并加载全部供应商预设（内置 + `<data_dir>/vendors/*.toml` 用户供应商，
/// 排在内置之后、`custom` 之前）。全仓唯一的供应商预设读取入口。
pub fn load_vendor_presets(data_dir: &FsPath) -> Vec<VendorPresetFile> {
    super::vendors::load_merged_vendor_presets(data_dir)
}

// --- GET /system/vendor-presets 响应视图（camelCase 对齐 vendorRegistry.ts） ---

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VendorBindingView {
    pub base_url: String,
    pub default_model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_subagent_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_model_slot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_sonnet_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_fable_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_enable_1m_suffix: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_auth_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_extra_options: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_wire_api: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pi_native_builtin: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pi_exclusive_provider: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pi_display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_url_override: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_badge: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compat_notice: Option<String>,
}

pub(super) fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VendorVariantView {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_en: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub hidden: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude: Option<VendorBindingView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex: Option<VendorBindingView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pi: Option<VendorBindingView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generic: Option<VendorBindingView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VendorPresetView {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<i64>,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_en: Option<String>,
    pub short_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_label_en: Option<String>,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_en: Option<String>,
    pub api_key_placeholder: String,
    pub pinned: bool,
    pub variants: Vec<VendorVariantView>,
    /// 阶段 138 S3（I-303）：用户自定义供应商为 `true`，内置六家为 `false`。
    pub user_defined: bool,
    /// 阶段 138 S3（I-303）：引用该供应商的 API 池条目数。
    pub in_use: usize,
}

pub(super) fn binding_to_view(binding: &VendorBindingFile) -> VendorBindingView {
    VendorBindingView {
        base_url: binding.base_url.clone(),
        default_model: binding.default_model.clone(),
        models: binding.models.clone(),
        default_subagent_model: binding.default_subagent_model.clone(),
        provider_id: binding.provider_id.clone(),
        claude_model_slot: binding.claude_model_slot.clone(),
        claude_sonnet_model: binding.claude_sonnet_model.clone(),
        claude_fable_model: binding.claude_fable_model.clone(),
        claude_enable_1m_suffix: binding.claude_enable_1m_suffix,
        claude_auth_mode: binding.claude_auth_mode.clone(),
        claude_extra_options: binding.claude_extra_options.clone(),
        codex_wire_api: binding.codex_wire_api.clone(),
        pi_native_builtin: binding.pi_native_builtin,
        pi_exclusive_provider: binding.pi_exclusive_provider,
        pi_display_name: binding.pi_display_name.clone(),
        models_url_override: binding.models_url_override.clone(),
        protocol_badge: binding.protocol_badge.clone(),
        hint: binding.hint.clone(),
        compat_notice: binding.compat_notice.clone(),
    }
}

pub(crate) fn vendor_to_view(
    vendor: &VendorPresetFile,
    user_defined: bool,
    in_use: usize,
) -> VendorPresetView {
    VendorPresetView {
        id: vendor.id.clone(),
        order: vendor.order,
        label: vendor.label.clone(),
        label_en: vendor.label_en.clone(),
        short_label: vendor.short_label.clone(),
        short_label_en: vendor.short_label_en.clone(),
        description: vendor.description.clone(),
        description_en: vendor.description_en.clone(),
        api_key_placeholder: vendor.api_key_placeholder.clone(),
        pinned: vendor.pinned,
        user_defined,
        in_use,
        variants: vendor
            .variants
            .iter()
            .map(|v| VendorVariantView {
                id: v.id.clone(),
                label: v.label.clone(),
                label_en: v.label_en.clone(),
                hidden: v.hidden,
                billing_note: v.billing_note.clone(),
                claude: v.claude.as_ref().map(binding_to_view),
                codex: v.codex.as_ref().map(binding_to_view),
                pi: v.pi.as_ref().map(binding_to_view),
                generic: v.generic.as_ref().map(binding_to_view),
            })
            .collect(),
    }
}

#[cfg(test)]
mod t890_preset_tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

#[test]
fn commandcode_preset_shape_and_probe_urls() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../config/vendors");
    let presets = load_builtin_vendor_presets_with_dir(Some(&dir));
    let cc = presets
        .iter()
        .find(|v| v.id == "commandcode")
        .expect("commandcode preset must exist");
    assert_eq!(cc.variants.len(), 1);
    let goat = &cc.variants[0];
    assert_eq!(goat.label, "GOAT 及以上");
    assert_eq!(goat.label_en.as_deref(), Some("GOAT & above"));
    assert!(
        !goat.label.contains("Go ") && goat.label != "Go",
        "must not mention Go plan"
    );
    assert!(goat.pi.is_none(), "commandcode must have no pi variant");

    let claude = goat.claude.as_ref().expect("claude binding");
    assert_eq!(claude.base_url, "https://api.commandcode.ai/provider");
    assert_eq!(claude.claude_auth_mode.as_deref(), Some("auth_token"));
    assert_eq!(claude.default_model, "deepseek/deepseek-v4.1-flash");

    let codex = goat.codex.as_ref().expect("codex binding");
    assert_eq!(codex.base_url, "https://api.commandcode.ai/provider/v1");
    assert_eq!(codex.codex_wire_api.as_deref(), Some("responses"));
    assert_eq!(claude.default_subagent_model.as_deref(), Some("deepseek/deepseek-v4.1-flash"));
    assert_eq!(claude.claude_model_slot.as_deref(), Some("deepseek/deepseek-v4.1-flash"));
    assert_eq!(claude.claude_sonnet_model.as_deref(), Some("deepseek/deepseek-v4.1-flash"));
    assert_eq!(claude.claude_fable_model.as_deref(), Some("deepseek/deepseek-v4.1-flash"));
    assert_eq!(claude.models.as_deref(), Some(&["deepseek/deepseek-v4.1-flash".to_string()][..]));
    assert_eq!(codex.default_model, "deepseek/deepseek-v4.1-flash");
    assert_eq!(codex.default_subagent_model.as_deref(), Some("deepseek/deepseek-v4.1-flash"));
    assert_eq!(codex.models.as_deref(), Some(&["deepseek/deepseek-v4.1-flash".to_string()][..]));
    assert!(cc.reasoning_levels.is_none(), "commandcode has no reasoning levels");

    // Both claude (/provider) and codex (/provider/v1) probe /provider/v1/models
    let empty_opts = HashMap::new();
    assert_eq!(
        crate::vendor_query::build_endpoint_probe_url(
            AgentKind::Claude,
            &claude.base_url,
            &empty_opts
        ),
        "https://api.commandcode.ai/provider/v1/models"
    );
    assert_eq!(
        crate::vendor_query::build_endpoint_probe_url(
            AgentKind::Codex,
            &codex.base_url,
            &empty_opts
        ),
        "https://api.commandcode.ai/provider/v1/models"
    );
}

    #[test]
    fn c1962_commandcode_claude_all_slots_filled_and_no_claude_prefix() {
        let mut opts = HashMap::new();
        opts.insert("presetId".to_string(), "commandcode".to_string());
        let keys = [
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_FABLE_MODEL",
            "ANTHROPIC_SMALL_FAST_MODEL",
            "CLAUDE_CODE_SUBAGENT_MODEL",
        ];
        // Case 1: all unchanged -> all 7 slots default to deepseek/deepseek-v4.1-flash
        let p_default = crate::models::SecretPayload {
            base_url: Some("https://api.commandcode.ai/provider".to_string()),
            api_key: Some("fixture-cc-key".to_string()),
            model: None,
            provider_options: opts.clone(),
            ..Default::default()
        };
        let env_d: HashMap<String, String> = crate::providers::claude::ClaudeProvider::collect_claude_env_pairs(&p_default).into_iter().collect();
        for k in keys {
            let v = env_d.get(k).map(String::as_str).unwrap_or("");
            assert_eq!(v, "deepseek/deepseek-v4.1-flash", "default key={k}");
            assert!(!v.to_ascii_lowercase().starts_with("claude-"));
        }
        // Case 2: only main model changed -> main keeps user model, other 6 slots filled non-empty non-claude-*
        let p_main = crate::models::SecretPayload {
            model: Some("deepseek/deepseek-v4-pro".to_string()),
            provider_options: opts.clone(),
            ..Default::default()
        };
        let env_m: HashMap<String, String> = crate::providers::claude::ClaudeProvider::collect_claude_env_pairs(&p_main).into_iter().collect();
        assert_eq!(env_m.get("ANTHROPIC_MODEL").map(String::as_str), Some("deepseek/deepseek-v4-pro"));
        for k in &keys[1..] {
            let v = env_m.get(*k).map(String::as_str).unwrap_or("");
            assert_eq!(v, "deepseek/deepseek-v4.1-flash", "main-only key={k}");
            assert!(!v.to_ascii_lowercase().starts_with("claude-"));
        }
        // Case 3: claude-* prefix explicitly passed -> overridden with default
        opts.insert("claudeOpusModel".to_string(), "claude-opus-4".to_string());
        let p_bad = crate::models::SecretPayload { model: Some("claude-sonnet-4".to_string()), provider_options: opts, ..Default::default() };
        let env_b: HashMap<String, String> = crate::providers::claude::ClaudeProvider::collect_claude_env_pairs(&p_bad).into_iter().collect();
        for k in keys { assert_eq!(env_b.get(k).map(String::as_str), Some("deepseek/deepseek-v4.1-flash"), "bad key={k}"); }
    }
}
