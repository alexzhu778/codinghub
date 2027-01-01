use super::{agent_defaults, api_environment, usage, ApiError, AppState};
use crate::account_dirs::{
    build_account_launch_env, build_account_login_command, clean_host_api_remnants_with_backup,
    inspect_host_api_remnants, load_manifest, resolve_account_dir, save_manifest,
    uses_shared_api_replica, AccountManifest, HOST_DEFAULT_DIR_SENTINEL, ZERO_COPY_AGENTS,
};
use crate::backup;
use crate::crypto::CryptoService;
use crate::db::{Db, ProfileRow};
use crate::herdr::{env_to_btree, RunTerminalParams};
use crate::models::{
    AgentKind, AgentRuntimeCapabilities, AuthKind, CreateAntigravityAccountRequest,
    CreateProfileRequest, FetchModelsResponse, FetchedModelDetail, GlobalRuntimeSettingsResponse,
    ImportLiveRequest, ImportOAuthRequest, ProfileCheckResult, ProfileDetail,
    ProfileRuntimeSettings, ProfileRuntimeSettingsResponse, ProfileSummary, QuotaSnapshot,
    RefreshQuotasRequest, RuntimeModelOption, SecretPayload, TestEndpointRequest,
    TestEndpointResponse, UpdateProfileRequest,
};
use crate::oauth;
use crate::providers::antigravity::{
    build_account_env, build_login_command, ensure_account_home_skeleton, inspect_account_home,
    read_runtime_settings_from_account_home, resolve_account_home, AGY_ACCOUNT_HOME_ENV,
    AGY_RUNTIME_THINKING_LEVELS, HOST_DEFAULT_HOME_SENTINEL,
};
use crate::providers::{mask_secret, provider_for, RuntimeApplyContext};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode},
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path as FsPath, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};
use uuid::Uuid;
pub use crate::vendor_query::{
    build_endpoint_probe_url, build_models_probe_candidates, classify_endpoint_probe,
    extract_all_models, extract_all_models_with_details,
};
pub(crate) use crate::vendor_query::{attach_probe_headers, default_base_url_for_agent};
#[cfg(test)]
pub(crate) use crate::vendor_query::{extract_default_reasoning_level, extract_reasoning_levels};

mod omp;
pub use omp::*;
mod crud;
pub use crud::*;
mod login_import;
pub use login_import::*;
mod pi_login;
pub use pi_login::*;
mod pi_providers;
pub use pi_providers::*;
mod attach_check;
pub use attach_check::*;
mod runtime_settings;
pub use runtime_settings::*;
mod runtime_validation;
pub use runtime_validation::*;
mod global_runtime;
pub use global_runtime::*;
mod models_pi;
pub use models_pi::*;
mod models_agy_opencode;
pub use models_agy_opencode::*;
mod models_generic;
pub use models_generic::*;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod stage207_tests;
