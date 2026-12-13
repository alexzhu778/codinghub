//! 阶段 138 S3（T584 / I-303）：用户自定义供应商后端。
//!
//! - 存储：`<data_dir>/vendors/<id>.toml`，一家一文件，与内置预设同格式
//!   （单一端点变体 `default`；有 Anthropic 地址写 `claude` 组，有 OpenAI
//!   地址写 `codex` / `pi` / `generic` 组）。用 `toml_edit` 库组装文档并
//!   序列化落盘（绝不拼字符串），原子写入（临时文件 + `rename`）。
//! - **不存 key**；地址只收 `http` / `https`，带账号密码（userinfo）的
//!   地址一律拒绝（400）。
//! - 读取：内置 + 用户合并，用户的排在内置之后、`custom` 之前；内置 id
//!   不可被同名文件覆盖，坏文件只跳过该条并写日志。
//! - 改地址且有条目在用：与编辑池条目改地址走同一个同步函数
//!   （`build_managed_card_sync_update`），先在内存中全量校验并构建全部
//!   同步更新（任一已接入 agent 失去可用地址 → 409 零改动），再走多条目
//!   真单事务 `update_api_pools_and_managed_profiles_tx`：同一 SQLite
//!   事务内写全部池条目与受管卡 → `before_commit` 回调写供应商 TOML
//!   文件 → `tx.commit()`。写文件失败事务回滚（DB 零改动）；提交失败
//!   把文件还原到写前字节（文件与 DB 均零变化）。只改名只改文件。

use super::api_pool::{
    build_managed_card_sync_update, compute_pool_base_url, load_builtin_vendor_presets,
    managed_profiles_for_pool, normalize_url_for_compare, parse_vendor_preset_toml,
    resolve_entry_binding, vendor_to_view, CustomUrls, VendorPresetFile, VENDOR_IDS,
};
use super::{ApiError, AppState};
use crate::db::ApiPoolRow;
use crate::models::RuntimeModelOption;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use toml_edit::{value, ArrayOfTables, DocumentMut, Item, Table};
use uuid::Uuid;

// ===========================================================================
// 合并加载（单一读取路径：api_pool::load_vendor_presets 委托至此）
// ===========================================================================

pub(crate) fn user_vendors_dir(data_dir: &FsPath) -> PathBuf {
    data_dir.join("vendors")
}

pub(crate) fn user_vendor_file_path(data_dir: &FsPath, id: &str) -> PathBuf {
    user_vendors_dir(data_dir).join(format!("{id}.toml"))
}

pub(crate) fn is_builtin_vendor_id(id: &str) -> bool {
    let needle = id.trim().to_ascii_lowercase();
    VENDOR_IDS.iter().any(|builtin| *builtin == needle)
}

pub(crate) fn is_user_defined_vendor(vendor: &VendorPresetFile) -> bool {
    !is_builtin_vendor_id(&vendor.id)
}

/// 合并全部供应商预设：内置（按 `order`）+ 用户文件（按 id 升序，
/// 排在内置之后）+ `custom` 保持最后。坏文件 / 同名内置 id 文件只
/// 跳过该条并写日志，不影响其余供应商。
pub(crate) fn load_merged_vendor_presets(data_dir: &FsPath) -> Vec<VendorPresetFile> {
    let mut builtins = load_builtin_vendor_presets();
    let mut custom: Option<VendorPresetFile> = None;
    builtins.retain(|vendor| {
        if vendor.id == "custom" {
            custom = Some(vendor.clone());
            false
        } else {
            true
        }
    });

    let mut users: Vec<VendorPresetFile> = Vec::new();
    let dir = user_vendors_dir(data_dir);
    if dir.is_dir() {
        let mut paths: Vec<PathBuf> = Vec::new();
        match std::fs::read_dir(&dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    paths.push(entry.path());
                }
            }
            Err(err) => {
                eprintln!(
                    "user vendor presets {} 读取目录失败，跳过用户供应商: {err}",
                    dir.display()
                );
            }
        }
        paths.sort();
        for path in paths {
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            if !path.is_file() {
                eprintln!(
                    "user vendor presets {} 不是普通文件，跳过",
                    path.display()
                );
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            let raw = match std::fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(err) => {
                    eprintln!(
                        "user vendor presets {} 读取失败，跳过该条: {err}",
                        path.display()
                    );
                    continue;
                }
            };
            let preset = match parse_vendor_preset_toml(&raw) {
                Ok(preset) => preset,
                Err(err) => {
                    eprintln!(
                        "user vendor presets {} 校验失败，跳过该条: {err}",
                        path.display()
                    );
                    continue;
                }
            };
            if is_builtin_vendor_id(&preset.id) {
                eprintln!(
                    "user vendor presets {} 的 id={} 与内置供应商冲突，跳过（不得覆盖内置）",
                    path.display(),
                    preset.id
                );
                continue;
            }
            if preset.id != stem {
                eprintln!(
                    "user vendor presets {} 文件名与 id={} 不一致，跳过",
                    path.display(),
                    preset.id
                );
                continue;
            }
            if users.iter().any(|u| u.id == preset.id) {
                eprintln!(
                    "user vendor presets {} 重复 id={}，跳过",
                    path.display(),
                    preset.id
                );
                continue;
            }
            users.push(preset);
        }
        users.sort_by(|a, b| a.id.cmp(&b.id));
    }

    let mut out = builtins;
    out.extend(users);
    if let Some(custom) = custom {
        out.push(custom);
    }
    out
}

// ===========================================================================
// 地址 / 名称校验与重复检测
// ===========================================================================

fn trimmed_non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// 地址只收 `http` / `https`，带账号密码（userinfo）一律拒绝；
/// 返回 trim 后的原样字符串（大小写 / 尾斜杠原样保留，规范化只用于比较）。
fn validate_vendor_url(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| ApiError::bad_request(format!("地址无效: {trimmed}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::bad_request(format!(
            "地址只支持 http / https: {trimmed}"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ApiError::bad_request("地址不得包含账号密码"));
    }
    if parsed
        .host_str()
        .map(|h| h.trim().is_empty())
        .unwrap_or(true)
    {
        return Err(ApiError::bad_request(format!("地址缺少主机名: {trimmed}")));
    }
    Ok(trimmed.to_string())
}

fn normalize_url_field(raw: Option<String>) -> Result<Option<String>, ApiError> {
    match raw {
        None => Ok(None),
        Some(value) => match trimmed_non_empty(&value) {
            None => Ok(None),
            Some(value) => validate_vendor_url(&value).map(Some),
        },
    }
}

/// 从供应商文件提取 (anthropic, openai) 地址（首个变体；openai 依次取
/// codex / pi / generic 首个非空）。
fn vendor_addresses(vendor: &VendorPresetFile) -> (Option<String>, Option<String>) {
    let Some(variant) = vendor.variants.first() else {
        return (None, None);
    };
    let anthropic = variant
        .claude
        .as_ref()
        .and_then(|b| trimmed_non_empty(&b.base_url));
    let openai = [variant.codex.as_ref(), variant.pi.as_ref(), variant.generic.as_ref()]
        .into_iter()
        .flatten()
        .find_map(|b| trimmed_non_empty(&b.base_url));
    (anthropic, openai)
}

fn normalized_pair(
    anthropic: &Option<String>,
    openai: &Option<String>,
) -> (Option<String>, Option<String>) {
    (
        anthropic
            .as_ref()
            .map(|s| normalize_url_for_compare(s)),
        openai.as_ref().map(|s| normalize_url_for_compare(s)),
    )
}

fn duplicate_by_label<'a>(
    presets: &'a [VendorPresetFile],
    label: &str,
    exclude_id: Option<&str>,
) -> Option<&'a VendorPresetFile> {
    let needle = label.trim().to_lowercase();
    presets.iter().find(|vendor| {
        exclude_id
            .map(|ex| !vendor.id.eq_ignore_ascii_case(ex))
            .unwrap_or(true)
            && vendor.label.trim().to_lowercase() == needle
    })
}

/// 两地址规范化后都与某现有用户供应商相同才算重地址（成对比较）。
fn duplicate_by_addresses<'a>(
    presets: &'a [VendorPresetFile],
    anthropic: &Option<String>,
    openai: &Option<String>,
    exclude_id: Option<&str>,
) -> Option<&'a VendorPresetFile> {
    let candidate = normalized_pair(anthropic, openai);
    presets.iter().find(|vendor| {
        if !is_user_defined_vendor(vendor) {
            return false;
        }
        if let Some(exclude) = exclude_id {
            if vendor.id.eq_ignore_ascii_case(exclude) {
                return false;
            }
        }
        let (existing_anthropic, existing_openai) = vendor_addresses(vendor);
        normalized_pair(&existing_anthropic, &existing_openai) == candidate
    })
}

fn conflict_with_existing(error: String, existing: &VendorPresetFile) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": error,
            "existingId": existing.id,
            "existingLabel": existing.label,
        })),
    )
        .into_response()
}

fn vendor_in_use_counts(state: &AppState) -> Result<HashMap<String, usize>, ApiError> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for entry in state.db.list_api_pool_entries()? {
        *counts
            .entry(entry.vendor_id.trim().to_ascii_lowercase())
            .or_insert(0) += 1;
    }
    Ok(counts)
}

fn in_use_for(state: &AppState, vendor_id: &str) -> Result<usize, ApiError> {
    Ok(vendor_in_use_counts(state)?
        .get(&vendor_id.trim().to_ascii_lowercase())
        .copied()
        .unwrap_or(0))
}

// ===========================================================================
// TOML 组装（toml_edit 库序列化）与原子写入
// ===========================================================================

fn binding_table(
    base_url: &str,
    provider_id: Option<&str>,
    wire_api: Option<&str>,
    claude_auth_mode: Option<&str>,
) -> Table {
    let mut table = Table::new();
    table["base_url"] = value(base_url);
    table["default_model"] = value("");
    if let Some(provider_id) = provider_id {
        table["provider_id"] = value(provider_id);
    }
    if let Some(wire_api) = wire_api {
        table["codex_wire_api"] = value(wire_api);
    }
    if let Some(claude_auth_mode) = claude_auth_mode {
        table["claude_auth_mode"] = value(claude_auth_mode);
    }
    table
}

fn build_user_vendor_toml(
    id: &str,
    label: &str,
    anthropic_url: &Option<String>,
    openai_url: &Option<String>,
) -> String {
    let mut doc = DocumentMut::new();
    doc["schema_version"] = value(1i64);
    doc["id"] = value(id);
    doc["label"] = value(label);
    doc["short_label"] = value(label);
    doc["description"] = value("");
    doc["api_key_placeholder"] = value("");
    doc["pinned"] = value(false);

    let mut variant = Table::new();
    variant["id"] = value("default");
    variant["label"] = value(label);
    if let Some(url) = anthropic_url {
        // C632 #2：对齐内置 custom.toml 的 claude 组，固定写
        // claude_auth_mode = "auth_token"，避免同一地址改存为用户供应商
        // 后鉴权方式变化。
        variant["claude"] = Item::Table(binding_table(url, None, None, Some("auth_token")));
    }
    if let Some(url) = openai_url {
        variant["codex"] = Item::Table(binding_table(url, Some(id), Some("responses"), None));
        variant["pi"] = Item::Table(binding_table(url, Some(id), None, None));
        variant["generic"] = Item::Table(binding_table(url, None, None, None));
    }
    let mut variants = ArrayOfTables::new();
    variants.push(variant);
    doc["variants"] = Item::ArrayOfTables(variants);
    doc.to_string()
}

fn atomic_write(path: &FsPath, contents: &str) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| FsPath::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("vendor.toml");
    let tmp_path = parent.join(format!(".{file_name}.tmp-{}", Uuid::new_v4().simple()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn restore_vendor_file(path: &FsPath, old_bytes: Option<&[u8]>) {
    let result = match old_bytes {
        Some(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => atomic_write(path, text),
            Err(err) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                err.to_string(),
            )),
        },
        None => {
            if path.exists() {
                std::fs::remove_file(path)
            } else {
                Ok(())
            }
        }
    };
    if let Err(err) = result {
        eprintln!(
            "user vendor presets {} 回滚写文件失败: {err}",
            path.display()
        );
    }
}

fn generate_user_vendor_id(
    data_dir: &FsPath,
    presets: &[VendorPresetFile],
) -> Result<String, ApiError> {
    for _ in 0..32 {
        let candidate = format!("user-{}", &Uuid::new_v4().simple().to_string()[..8]);
        if presets.iter().any(|v| v.id.eq_ignore_ascii_case(&candidate)) {
            continue;
        }
        if user_vendor_file_path(data_dir, &candidate).exists() {
            continue;
        }
        return Ok(candidate);
    }
    Err(ApiError::internal("生成供应商 id 失败"))
}

// ===========================================================================
// 路由：GET / POST / PUT / DELETE /api/v1/system/vendor-presets
// ===========================================================================

/// `GET /api/v1/system/vendor-presets`：内置 + 用户合并列表，每项带
/// `userDefined` 与引用它的池条目数 `inUse`。
pub async fn list_vendor_presets(
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    let presets = load_merged_vendor_presets(&state.config.data_dir);
    let counts = vendor_in_use_counts(&state)?;
    let vendors: Vec<_> = presets
        .iter()
        .map(|vendor| {
            let in_use = counts
                .get(&vendor.id.trim().to_ascii_lowercase())
                .copied()
                .unwrap_or(0);
            vendor_to_view(vendor, is_user_defined_vendor(vendor), in_use)
        })
        .collect();
    Ok(Json(json!({ "vendors": vendors })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateVendorPresetRequest {
    pub label: String,
    #[serde(default)]
    pub anthropic_url: Option<String>,
    #[serde(default)]
    pub openai_url: Option<String>,
}

/// `POST /api/v1/system/vendor-presets`：新建用户供应商，201 返回视图。
pub async fn create_vendor_preset(
    State(state): State<AppState>,
    Json(req): Json<CreateVendorPresetRequest>,
) -> Result<Response, ApiError> {
    let label = trimmed_non_empty(&req.label)
        .ok_or_else(|| ApiError::bad_request("名称不能为空"))?;
    let anthropic_url = normalize_url_field(req.anthropic_url)?;
    let openai_url = normalize_url_field(req.openai_url)?;
    if anthropic_url.is_none() && openai_url.is_none() {
        return Err(ApiError::bad_request(
            "至少填写一个地址（anthropicUrl 或 openaiUrl）",
        ));
    }
    let presets = load_merged_vendor_presets(&state.config.data_dir);
    if let Some(existing) = duplicate_by_label(&presets, &label, None) {
        return Ok(conflict_with_existing(
            "供应商名称已存在".to_string(),
            existing,
        ));
    }
    if let Some(existing) =
        duplicate_by_addresses(&presets, &anthropic_url, &openai_url, None)
    {
        return Ok(conflict_with_existing(
            "供应商地址已存在".to_string(),
            existing,
        ));
    }
    let id = generate_user_vendor_id(&state.config.data_dir, &presets)?;
    let toml_text = build_user_vendor_toml(&id, &label, &anthropic_url, &openai_url);
    let path = user_vendor_file_path(&state.config.data_dir, &id);
    atomic_write(&path, &toml_text)
        .map_err(|e| ApiError::internal(format!("写入供应商文件失败: {e}")))?;
    let preset = parse_vendor_preset_toml(&toml_text)
        .map_err(|e| ApiError::internal(format!("生成的供应商配置无效: {e}")))?;
    Ok((
        StatusCode::CREATED,
        Json(vendor_to_view(&preset, true, 0)),
    )
        .into_response())
}

/// 三态更新字段：缺键保留、`null` 清除、字符串替换。普通
/// `Option<Option<String>>` 经 serde 的 `deserialize_option` 会把缺键
/// 与显式 `null` 都吞成外层 `None`，无法区分，故自定义反序列化。
#[derive(Debug, Clone, Default)]
pub enum UrlFieldUpdate {
    #[default]
    Missing,
    Null,
    Value(Value),
}

fn deserialize_url_field<'de, D>(deserializer: D) -> Result<UrlFieldUpdate, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};
    struct UrlFieldVisitor;
    impl<'de> Visitor<'de> for UrlFieldVisitor {
        type Value = UrlFieldUpdate;
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("an optional URL string, null, or absent")
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(UrlFieldUpdate::Null)
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(UrlFieldUpdate::Null)
        }
        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            Value::deserialize(deserializer).map(UrlFieldUpdate::Value)
        }
    }
    deserializer.deserialize_option(UrlFieldVisitor)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateVendorPresetRequest {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default, deserialize_with = "deserialize_url_field")]
    pub anthropic_url: UrlFieldUpdate,
    #[serde(default, deserialize_with = "deserialize_url_field")]
    pub openai_url: UrlFieldUpdate,
}

fn update_url_field(
    raw: &UrlFieldUpdate,
    old: &Option<String>,
) -> Result<Option<String>, ApiError> {
    match raw {
        UrlFieldUpdate::Missing => Ok(old.clone()),
        UrlFieldUpdate::Null => Ok(None),
        UrlFieldUpdate::Value(Value::String(value)) => {
            normalize_url_field(Some(value.clone()))
        }
        UrlFieldUpdate::Value(_) => Err(ApiError::bad_request("地址必须是字符串或 null")),
    }
}

struct PreparedPoolSync {
    updated_entry: ApiPoolRow,
    managed_updates: Vec<(crate::db::ProfileRow, Option<Vec<RuntimeModelOption>>)>,
}

/// `PUT /api/v1/system/vendor-presets/{id}`：部分更新（未出现的键保留；
/// `null` / 空串清除地址，结果至少保留一个地址）。改地址且有条目在用时
/// 与编辑条目改地址走同一个同步函数单事务同步全部引用条目与受管卡；
/// 任一已接入 agent 失去可用地址 → 409 零改动。内置 id → 403，
/// 不存在的用户 id → 404。
pub async fn update_vendor_preset(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateVendorPresetRequest>,
) -> Result<Response, ApiError> {
    if is_builtin_vendor_id(&id) {
        return Err(ApiError::forbidden("内置供应商不可修改"));
    }
    let presets = load_merged_vendor_presets(&state.config.data_dir);
    let Some(existing) = presets
        .iter()
        .find(|v| v.id.eq_ignore_ascii_case(id.trim()))
        .cloned()
    else {
        return Err(ApiError::not_found(format!(
            "user vendor preset {id} not found"
        )));
    };
    let (old_anthropic, old_openai) = vendor_addresses(&existing);

    let label = match &req.label {
        Some(value) => trimmed_non_empty(value)
            .ok_or_else(|| ApiError::bad_request("名称不能为空"))?,
        None => existing.label.clone(),
    };
    let anthropic_url = update_url_field(&req.anthropic_url, &old_anthropic)?;
    let openai_url = update_url_field(&req.openai_url, &old_openai)?;
    if anthropic_url.is_none() && openai_url.is_none() {
        return Err(ApiError::bad_request(
            "至少保留一个地址（anthropicUrl 或 openaiUrl）",
        ));
    }
    if let Some(dup) = duplicate_by_label(&presets, &label, Some(&existing.id)) {
        return Ok(conflict_with_existing(
            "供应商名称已存在".to_string(),
            dup,
        ));
    }
    if let Some(dup) =
        duplicate_by_addresses(&presets, &anthropic_url, &openai_url, Some(&existing.id))
    {
        return Ok(conflict_with_existing(
            "供应商地址已存在".to_string(),
            dup,
        ));
    }

    let toml_text = build_user_vendor_toml(&existing.id, &label, &anthropic_url, &openai_url);
    let new_preset = parse_vendor_preset_toml(&toml_text)
        .map_err(|e| ApiError::internal(format!("生成的供应商配置无效: {e}")))?;
    let path = user_vendor_file_path(&state.config.data_dir, &existing.id);

    let addresses_changed =
        normalized_pair(&old_anthropic, &old_openai) != normalized_pair(&anthropic_url, &openai_url);
    if !addresses_changed {
        // 只改名（地址未变）：只改文件，不动 DB 与受管卡。
        atomic_write(&path, &toml_text)
            .map_err(|e| ApiError::internal(format!("写入供应商文件失败: {e}")))?;
        let in_use = in_use_for(&state, &existing.id)?;
        return Ok((
            StatusCode::OK,
            Json(vendor_to_view(&new_preset, true, in_use)),
        )
            .into_response());
    }

    // ---- 改地址：先全量校验 + 在内存构建同步更新，任一环节失败零改动 ----
    let mut new_presets = presets.clone();
    if let Some(slot) = new_presets
        .iter_mut()
        .find(|v| v.id.eq_ignore_ascii_case(&existing.id))
    {
        *slot = new_preset.clone();
    }
    let profiles_list = state.db.list_profiles(None)?;
    let referencing: Vec<ApiPoolRow> = state
        .db
        .list_api_pool_entries()?
        .into_iter()
        .filter(|entry| entry.vendor_id.trim().eq_ignore_ascii_case(&existing.id))
        .collect();

    let mut incompatible_agents: Vec<String> = Vec::new();
    for entry in &referencing {
        for profile in managed_profiles_for_pool(&profiles_list, &entry.id) {
            if resolve_entry_binding(entry, profile.agent, &new_presets).is_err() {
                let name = profile.agent.as_str().to_string();
                if !incompatible_agents.contains(&name) {
                    incompatible_agents.push(name);
                }
            }
        }
    }
    if !incompatible_agents.is_empty() {
        incompatible_agents.sort();
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!(
                    "以下 agent 已接入该供应商，改地址后将失去可用接入地址：{}",
                    incompatible_agents.join("、")
                ),
                "id": existing.id,
                "incompatibleAgents": incompatible_agents,
            })),
        )
            .into_response());
    }

    let now = chrono::Utc::now().to_rfc3339();
    let mut prepared: Vec<PreparedPoolSync> = Vec::new();
    for entry in &referencing {
        let mut updated_entry = entry.clone();
        updated_entry.base_url = compute_pool_base_url(
            &updated_entry.vendor_id,
            &updated_entry.endpoint_id,
            &CustomUrls::default(),
            None,
            &new_presets,
        );
        updated_entry.updated_at = now.clone();
        let mut managed_updates = Vec::new();
        for profile in managed_profiles_for_pool(&profiles_list, &entry.id) {
            // 同一个同步函数：解析 key / 新地址 / 模型到受管卡，
            // `providerOptions` / `runtime_settings` 列绝不触碰。
            if let Some(update) =
                build_managed_card_sync_update(&state, &profile.id, &updated_entry, &new_presets)?
            {
                managed_updates.push(update);
            }
        }
        prepared.push(PreparedPoolSync {
            updated_entry,
            managed_updates,
        });
    }

    // C632 #1 真单事务：同一 SQLite 事务内写全部池条目与受管卡 ->
    // `before_commit` 回调写供应商 TOML 文件 -> `tx.commit()`。
    // 写文件失败时事务自动回滚（DB 零变化）；`tx.commit()` 失败时把已写
    // 文件还原到写前字节（文件与 DB 均零变化）。绝不逐条提交再补偿回写。
    let old_bytes = std::fs::read(&path).ok();
    let batch: Vec<(ApiPoolRow, Vec<(crate::db::ProfileRow, Option<Vec<RuntimeModelOption>>)>)> =
        prepared
            .into_iter()
            .map(|prep| (prep.updated_entry, prep.managed_updates))
            .collect();
    let outcome = state
        .db
        .update_api_pools_and_managed_profiles_tx(&batch, || {
            atomic_write(&path, &toml_text)
                .map_err(|e| anyhow::anyhow!("写入供应商文件失败: {e}"))
        });
    match outcome {
        Ok(true) => {}
        Ok(false) => {
            restore_vendor_file(&path, old_bytes.as_deref());
            return Err(ApiError::internal(
                "同步供应商地址到账号池失败：池条目不存在，已还原供应商文件".to_string(),
            ));
        }
        Err(err) => {
            // before_commit 写文件失败时文件本就未变（原子写）；commit
            // 失败时把已写入文件还原到写前字节。两种失败下 DB 均已回滚。
            restore_vendor_file(&path, old_bytes.as_deref());
            return Err(ApiError::internal(format!(
                "同步供应商地址到账号池失败，已还原供应商文件: {err}"
            )));
        }
    }

    let in_use = referencing.len();
    Ok((
        StatusCode::OK,
        Json(vendor_to_view(&new_preset, true, in_use)),
    )
        .into_response())
}

/// `DELETE /api/v1/system/vendor-presets/{id}`：成功 204（无正文）；
/// `inUse > 0` → 409 `{error, inUse}`；内置 id → 403；不存在 → 404。
pub async fn delete_vendor_preset(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    if is_builtin_vendor_id(&id) {
        return Err(ApiError::forbidden("内置供应商不可删除"));
    }
    let presets = load_merged_vendor_presets(&state.config.data_dir);
    let Some(existing) = presets
        .iter()
        .find(|v| v.id.eq_ignore_ascii_case(id.trim()))
    else {
        return Err(ApiError::not_found(format!(
            "user vendor preset {id} not found"
        )));
    };
    let in_use = in_use_for(&state, &existing.id)?;
    if in_use > 0 {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "该供应商仍被 API 账号池条目引用，无法删除",
                "id": existing.id,
                "inUse": in_use,
            })),
        )
            .into_response());
    }
    let path = user_vendor_file_path(&state.config.data_dir, &existing.id);
    std::fs::remove_file(&path)
        .map_err(|e| ApiError::internal(format!("删除供应商文件失败: {e}")))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
