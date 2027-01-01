use crate::account_dirs;
use crate::api::AppState;
use crate::db::ProfileRow;
use crate::models::{AgentKind, AuthKind, QuotaSnapshot, QuotaWindow, SecretPayload};
use crate::oauth::{
    extract_codex_identity, read_response_text_limited, refresh_kimi_token_with_client,
    ERROR_RESPONSE_MAX_BYTES, KIMI_OAUTH_TOKEN_ENDPOINT,
};
use crate::providers::codex::{CodexProvider, AUTH_FILE_KEY as CODEX_AUTH_KEY};
use crate::providers::copilot::{
    CopilotProvider, CONFIG_FILE_KEY as COPILOT_CONFIG_KEY, OAUTH_FILE_KEY as COPILOT_OAUTH_KEY,
};
use crate::providers::grok::{GrokProvider, AUTH_FILE_KEY as GROK_AUTH_KEY};
use crate::providers::kimi::{
    KimiProvider, CONFIG_FILE_KEY as KIMI_CONFIG_KEY, KIMI_CODE_CREDENTIALS_KEY,
    KIMI_DEVICE_ID_KEY, CREDENTIALS_FILE_KEY as KIMI_CREDENTIALS_KEY,
};
use crate::providers::zcode::{ZcodeProvider, CREDENTIALS_KEY as ZCODE_CREDENTIALS_KEY};
use crate::providers::{decode_snapshot_bytes, inspect_jwt};
use anyhow::{bail, Context, Result};
use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use tokio::sync::Mutex as TokioMutex;
pub use crate::vendor_query::*;

mod common;
pub use common::*;
mod codex;
pub use codex::*;
mod claude;
use claude::*;
mod kimi;
use kimi::*;
mod grok;
pub use grok::*;
mod copilot;
pub use copilot::*;
mod zcode;
pub use zcode::*;
#[cfg(test)]
mod antigravity;
#[cfg(test)]
pub use antigravity::*;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod stage215b_tests;
