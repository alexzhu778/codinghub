//! 阶段 135 S2a（T566 + C568 最终口径）：`config/vendors/*.toml` 预设加载
//! （`GET /api/v1/system/vendor-presets`）与 API 账号池后端（`/api/v1/api-pool*`）。
//!
//! 口径要点：
//! - 账号池只管账号：加密 `api_key`、端点/供应商、已勾选模型、查额快照；
//!   **无** `claude_mapping` / `default_model` 列，任何接口绝不回传明文 key。
//! - 受管卡以 `notes` 含 `managed-by: api-pool:<pool_id>` 标记关联；池条目
//!   更新只同步「新 key + 按 TOML×agent 解析的 base_url + cached_models」到
//!   受管卡，绝不覆盖卡上用户改过的 `providerOptions` / `runtime_settings`。
//! - 预设供应商仅对 `claude` / `codex` / `pi` 提供接入地址；`kimi` /
//!   `grok` / `copilot` / `muse` 对预设供应商一律 400「该供应商未预设此
//!   agent 的接入地址」，只有 `custom` 条目可选（按 `customUrls.openai`）。
use super::{api_environment, profiles, usage, vendors, ApiError, AppState};
use crate::db::ApiPoolRow;
use crate::models::{
    AgentKind, AuthKind, CreateProfileRequest, ProfileSummary, QuotaSnapshot, RuntimeModelOption,
    SecretPayload, TestEndpointRequest,
};
use crate::providers::mask_secret;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path as FsPath, PathBuf};
use toml_edit::{DocumentMut, Item, Table};
use uuid::Uuid;

mod presets;
pub use presets::{
    load_vendor_presets, parse_vendor_preset_toml, VendorBindingFile, VendorPresetFile,
    VendorVariantFile, VENDOR_IDS,
};
pub(crate) use presets::{load_builtin_vendor_presets, vendor_to_view};
#[cfg(test)]
pub(crate) use presets::load_builtin_vendor_presets_with_dir;
use presets::*;
mod binding;
pub use binding::{ApiPoolEntryView, CustomUrls, ModelDetailView, is_agent_supported_for_pool};
pub(crate) use binding::{
    compute_pool_base_url, find_vendor, managed_profiles_for_pool, parse_custom_urls_json,
    resolve_entry_binding, validate_commandcode_profile, validate_commandcode_runtime,
    ResolvedBinding,
};
use binding::*;
mod entries;
pub use entries::{
    create_api_pool_entry, delete_api_pool_entry, list_api_pool, update_api_pool_entry,
};
pub(crate) use entries::build_managed_card_sync_update;
mod probe;
pub use probe::{
    fetch_models_for_entry, fetch_models_for_pool, get_entry_quota, refresh_entry_quota,
    refresh_pool_entry_models, test_entry_endpoint,
};
pub(crate) use probe::refresh_entry_quota_locked;
#[cfg(test)]
use probe::*;
mod managed;
pub use managed::{bind_api_pool, create_agent_entry};
use managed::*;
mod reconcile;
pub use reconcile::{import_existing, reconcile_api_pool};
pub(crate) use reconcile::normalize_url_for_compare;
use reconcile::*;

// ===========================================================================
// 测试（全部隔离于临时目录，零外网，零触碰 ~/.config）
// ===========================================================================

#[cfg(test)]
mod tests;
#[cfg(test)]
mod stage207_tests;
