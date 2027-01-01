use super::{
    decode_snapshot_bytes, mask_secret, now_iso, validate_api_key_basic, write_snapshot_file,
    AgentProvider, RuntimeApplyContext,
};
use crate::backup::atomic_write_file;
use crate::models::{ProfileCheckResult, ProfileRuntimeSettings, SecretPayload};
use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;

pub const CONFIG_FILE_KEY: &str = "opencode.json";
pub const CONFIG_JSONC_FILE_KEY: &str = "opencode.jsonc";
pub const DB_ACCOUNT_SNAPSHOT_KEY: &str = "opencode-db-account.json";
pub const OPENCODE_CONFIG_DIR: &str = ".config/opencode";
const DEFAULT_OPENCODE_NPM: &str = "@ai-sdk/openai-compatible";
const DEFAULT_PROVIDER_ID: &str = "agent_panel";

pub struct OpencodeProvider;

/// Sanitize a JSONC document into strict JSON: remove `//` line comments,
/// `/* */` block comments and trailing commas, without touching string
/// literals (escape-aware).
pub fn strip_json_comments(text: &str) -> String {
    remove_trailing_commas(&strip_comment_tokens(text))
}

/// Remove `//` line comments and `/* */` block comments without touching
/// string literals (escape-aware).
fn strip_comment_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' => match chars.peek() {
                Some('/') => {
                    for skip in chars.by_ref() {
                        if skip == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    while let Some(skip) = chars.next() {
                        if skip == '*' && chars.peek() == Some(&'/') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => out.push('/'),
            },
            _ => out.push(c),
        }
    }
    out
}

/// Drop JSONC trailing commas — a `,` whose next non-whitespace character
/// closes the current container (`}` or `]`) — while skipping string
/// literals (escape-aware). A no-op on strict JSON.
fn remove_trailing_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            ',' => {
                let closes_container = chars
                    .clone()
                    .find(|c: &char| !c.is_whitespace())
                    .is_some_and(|next| next == '}' || next == ']');
                if !closes_container {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Parse an OpenCode config document that may be plain JSON or JSONC
/// (comments and trailing commas allowed).
fn parse_config_text(raw: &str) -> Result<Value> {
    let stripped = strip_json_comments(raw);
    let val: Value =
        serde_json::from_str(&stripped).context("OpenCode 配置不是合法的 JSON/JSONC")?;
    if !val.is_object() {
        bail!("OpenCode 配置根节点必须是 JSON 对象");
    }
    Ok(val)
}

pub(crate) fn resolve_config_dir_with_env(
    user_home: &Path,
    opencode_config_dir: Option<&str>,
    xdg_config_home: Option<&str>,
) -> PathBuf {
    if let Some(dir) = opencode_config_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = xdg_config_home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(xdg).join("opencode");
    }
    user_home.join(OPENCODE_CONFIG_DIR)
}

pub(crate) fn resolve_config_dir(user_home: &Path) -> PathBuf {
    #[cfg(not(test))]
    {
        let oc_dir = std::env::var("OPENCODE_CONFIG_DIR").ok();
        let xdg = std::env::var("XDG_CONFIG_HOME").ok();
        return resolve_config_dir_with_env(user_home, oc_dir.as_deref(), xdg.as_deref());
    }
    #[cfg(test)]
    resolve_config_dir_with_env(user_home, None, None)
}

pub(crate) fn resolve_opencode_db_path_with_env(
    user_home: &Path,
    xdg_data_home: Option<&str>,
) -> PathBuf {
    if let Some(xdg) = xdg_data_home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(xdg).join("opencode").join("opencode.db");
    }
    user_home
        .join(".local")
        .join("share")
        .join("opencode")
        .join("opencode.db")
}

pub(crate) fn resolve_opencode_db_path(user_home: &Path) -> PathBuf {
    #[cfg(not(test))]
    {
        let xdg = std::env::var("XDG_DATA_HOME").ok();
        return resolve_opencode_db_path_with_env(user_home, xdg.as_deref());
    }
    #[cfg(test)]
    resolve_opencode_db_path_with_env(user_home, None)
}

#[derive(Debug, Clone, Default)]
struct OpencodeDbSnapshot {
    active_account_email: Option<String>,
    active_account_url: Option<String>,
    active_access_token: Option<String>,
    account_count: usize,
    credential_count: usize,
    first_credential_label: Option<String>,
    first_credential_secret: Option<String>,
}

impl OpencodeDbSnapshot {
    fn has_auth(&self) -> bool {
        self.account_count > 0 || self.credential_count > 0
    }
}

fn extract_secret_from_credential_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            for key in ["apiKey", "api_key", "key", "token", "access_token", "access"] {
                if let Some(s) = val
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(s.to_string());
                }
            }
        }
    }
    Some(trimmed.to_string())
}

/// Stage 166 (M2-2 / I-378 / M3-2): OpenCode 2.x 只读供应商扫描条目（零明文密钥，仅含 SHA-256 指纹）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OpencodeReadonlyProvider {
    pub slot: String,
    pub kind: String,
    pub raw_provider: String,
    pub endpoint_origin: String,
    pub key_fingerprint: String,
}

fn sha256_trimmed_hex(raw: &str) -> String {
    use sha2::{Digest, Sha256};
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn extract_opencode_endpoint_from_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return String::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return String::new();
    };
    for key in ["baseURL", "baseUrl", "base_url", "url", "endpoint"] {
        if let Some(s) = val
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return s.to_string();
        }
    }
    String::new()
}

fn is_oauth_credential_value(raw: &str) -> bool {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    if let Some(t) = val.get("type").and_then(Value::as_str) {
        let lower = t.trim().to_ascii_lowercase();
        if lower == "oauth" || lower == "login" || lower == "account" {
            return true;
        }
        if lower == "api" || lower == "api_key" || lower == "apikey" {
            return false;
        }
    }
    let has_api_key = ["apiKey", "api_key", "key"]
        .iter()
        .any(|k| val.get(*k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()));
    let has_refresh = ["refresh", "refresh_token", "refreshToken"]
        .iter()
        .any(|k| val.get(*k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()));
    has_refresh && !has_api_key
}

/// Stage 166 (M2-2 / I-378): 严格只读扫描 OpenCode 2.x `opencode.db`（`SQLITE_OPEN_READ_ONLY`）
/// 与 `opencode.json(c)`，返回 `(configured, providers)`。绝不写盘、绝不返回明文密钥。
pub(crate) fn scan_opencode_readonly_providers(
    user_home: &Path,
) -> (bool, Vec<OpencodeReadonlyProvider>) {
    let mut providers: Vec<OpencodeReadonlyProvider> = Vec::new();
    let mut configured = false;

    let db_path = resolve_opencode_db_path(user_home);
    if db_path.is_file() {
        if let Ok(conn) = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            // 1) account / control_account -> auth
            if let Ok(mut stmt) = conn.prepare(
                "SELECT id, COALESCE(email, ''), COALESCE(url, '') FROM account ORDER BY time_updated DESC",
            ) {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                }) {
                    for (id, email, url) in rows.flatten() {
                        configured = true;
                        let label = if !email.trim().is_empty() {
                            format!("OpenCode ({})", email.trim())
                        } else {
                            "OpenCode".to_string()
                        };
                        providers.push(OpencodeReadonlyProvider {
                            slot: format!("account:{}", id.trim()),
                            kind: "auth".to_string(),
                            raw_provider: label,
                            endpoint_origin: url.trim().to_string(),
                            key_fingerprint: String::new(),
                        });
                    }
                }
            }
            if providers.is_empty() {
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT COALESCE(email, ''), COALESCE(url, ''), COALESCE(active, 0) FROM control_account ORDER BY active DESC, time_updated DESC",
                ) {
                    if let Ok(rows) = stmt.query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    }) {
                        for (idx, (email, url, _active)) in rows.flatten().enumerate() {
                            configured = true;
                            let label = if !email.trim().is_empty() {
                                format!("OpenCode ({})", email.trim())
                            } else {
                                "OpenCode".to_string()
                            };
                            providers.push(OpencodeReadonlyProvider {
                                slot: format!("control_account:{idx}"),
                                kind: "auth".to_string(),
                                raw_provider: label,
                                endpoint_origin: url.trim().to_string(),
                                key_fingerprint: String::new(),
                            });
                        }
                    }
                }
            }

            // 2) credential 表（动态适配列结构，严格只读）
            let cred_cols: Vec<String> = conn
                .prepare("PRAGMA table_info(credential)")
                .and_then(|mut s| {
                    s.query_map([], |r| r.get::<_, String>(1))?
                        .collect::<std::result::Result<Vec<_>, _>>()
                })
                .unwrap_or_default();
            if !cred_cols.is_empty() {
                let has_col = |name: &str| cred_cols.iter().any(|c| c.eq_ignore_ascii_case(name));
                let id_expr = if has_col("id") {
                    "CAST(id AS TEXT)"
                } else {
                    "CAST(rowid AS TEXT)"
                };
                let label_expr = if has_col("label") && has_col("integration_id") {
                    "COALESCE(NULLIF(label, ''), NULLIF(integration_id, ''), CAST(id AS TEXT))"
                } else if has_col("integration_id") {
                    "COALESCE(NULLIF(integration_id, ''), CAST(id AS TEXT))"
                } else if has_col("provider") {
                    "COALESCE(NULLIF(provider, ''), CAST(rowid AS TEXT))"
                } else if has_col("label") {
                    "COALESCE(NULLIF(label, ''), CAST(rowid AS TEXT))"
                } else {
                    id_expr
                };
                let val_expr = if has_col("value") {
                    "COALESCE(value, '')"
                } else if has_col("api_key") {
                    "COALESCE(api_key, '')"
                } else if has_col("key") {
                    "COALESCE(key, '')"
                } else {
                    "''"
                };
                let active_expr = if has_col("active") {
                    "COALESCE(active, 1)"
                } else {
                    "1"
                };
                let url_expr = if has_col("base_url") {
                    "COALESCE(base_url, '')"
                } else if has_col("url") {
                    "COALESCE(url, '')"
                } else {
                    "''"
                };
                let order_expr = if has_col("time_updated") {
                    "ORDER BY is_active DESC, time_updated DESC"
                } else {
                    "ORDER BY is_active DESC"
                };
                let sql = format!(
                    "SELECT {id_expr}, {label_expr}, {val_expr}, {active_expr} AS is_active, {url_expr} FROM credential {order_expr}"
                );
                if let Ok(mut stmt) = conn.prepare(&sql) {
                    if let Ok(rows) = stmt.query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, String>(4)?,
                        ))
                    }) {
                        for (id, label, raw_val, is_active, col_url) in rows.flatten() {
                            if is_active == 0 {
                                continue;
                            }
                            let Some(secret) = extract_secret_from_credential_value(&raw_val) else {
                                continue;
                            };
                            configured = true;
                            let is_oauth = is_oauth_credential_value(&raw_val);
                            let endpoint = if !col_url.trim().is_empty() {
                                col_url.trim().to_string()
                            } else {
                                extract_opencode_endpoint_from_value(&raw_val)
                            };
                            let fp = if is_oauth {
                                String::new()
                            } else {
                                sha256_trimmed_hex(&secret)
                            };
                            drop(secret);
                            let raw_provider = {
                                let t = label.trim();
                                if t.is_empty() {
                                    "opencode".to_string()
                                } else {
                                    t.to_string()
                                }
                            };
                            providers.push(OpencodeReadonlyProvider {
                                slot: format!("cred:{}", id.trim()),
                                kind: if is_oauth { "auth" } else { "api" }.to_string(),
                                raw_provider,
                                endpoint_origin: endpoint,
                                key_fingerprint: fp,
                            });
                        }
                    }
                }
            }
        }
    }

    // 3) opencode.jsonc / opencode.json provider declarations
    if let Some((_, _, _, val)) = read_live_config(user_home) {
        if let Some(provider_map) = val.get("provider").and_then(Value::as_object) {
            for (pid, pval) in provider_map {
                let options = pval.get("options").and_then(Value::as_object);
                let api_key = options
                    .and_then(|o| {
                        o.get("apiKey")
                            .or_else(|| o.get("api_key"))
                            .and_then(Value::as_str)
                    })
                    .or_else(|| {
                        pval.get("apiKey")
                            .or_else(|| pval.get("api_key"))
                            .and_then(Value::as_str)
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let base_url = options
                    .and_then(|o| {
                        o.get("baseURL")
                            .or_else(|| o.get("baseUrl"))
                            .or_else(|| o.get("base_url"))
                            .and_then(Value::as_str)
                    })
                    .or_else(|| {
                        pval.get("baseURL")
                            .or_else(|| pval.get("baseUrl"))
                            .or_else(|| pval.get("base_url"))
                            .and_then(Value::as_str)
                    })
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                let display_name = pval
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(pid.as_str())
                    .to_string();
                if let Some(key) = api_key {
                    configured = true;
                    let fp = sha256_trimmed_hex(key);
                    let slot = format!("cfg:{pid}");
                    if !providers.iter().any(|p| p.slot == slot) {
                        providers.push(OpencodeReadonlyProvider {
                            slot,
                            kind: "api".to_string(),
                            raw_provider: display_name,
                            endpoint_origin: base_url,
                            key_fingerprint: fp,
                        });
                    }
                }
            }
        }
    }

    (configured, providers)
}

fn inspect_opencode_db_at(db_path: &Path) -> Option<OpencodeDbSnapshot> {
    if !db_path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let mut snap = OpencodeDbSnapshot::default();

    let active_id: Option<String> = conn
        .query_row(
            "SELECT active_account_id FROM account_state WHERE active_account_id IS NOT NULL AND active_account_id != '' LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, COALESCE(email, ''), COALESCE(url, ''), COALESCE(access_token, '') FROM account ORDER BY time_updated DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        }) {
            let mut matched_active = false;
            for item in rows.flatten() {
                snap.account_count += 1;
                let (id, email, url, access_token) = item;
                let is_target = active_id.as_deref() == Some(id.trim()) || !matched_active;
                if is_target {
                    let email_t = email.trim();
                    if !email_t.is_empty() {
                        snap.active_account_email = Some(email_t.to_string());
                    }
                    let url_t = url.trim();
                    if !url_t.is_empty() {
                        snap.active_account_url = Some(url_t.to_string());
                    }
                    let tok_t = access_token.trim();
                    if !tok_t.is_empty() {
                        snap.active_access_token = Some(tok_t.to_string());
                    }
                    if active_id.as_deref() == Some(id.trim()) {
                        matched_active = true;
                    }
                }
            }
        }
    }

    if let Ok(mut stmt) = conn.prepare(
        "SELECT COALESCE(email, ''), COALESCE(url, ''), COALESCE(access_token, ''), COALESCE(active, 0) FROM control_account ORDER BY active DESC, time_updated DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        }) {
            for (email, url, access_token, active) in rows.flatten() {
                if active != 0 || snap.account_count == 0 {
                    snap.account_count += 1;
                    if snap.active_account_email.is_none() && !email.trim().is_empty() {
                        snap.active_account_email = Some(email.trim().to_string());
                    }
                    if snap.active_account_url.is_none() && !url.trim().is_empty() {
                        snap.active_account_url = Some(url.trim().to_string());
                    }
                    if snap.active_access_token.is_none() && !access_token.trim().is_empty() {
                        snap.active_access_token = Some(access_token.trim().to_string());
                    }
                }
            }
        }
    }

    if let Ok(mut stmt) = conn.prepare(
        "SELECT COALESCE(NULLIF(label, ''), integration_id, id) AS lbl, value, COALESCE(active, 1) AS is_active FROM credential WHERE value IS NOT NULL AND value != '' ORDER BY is_active DESC, time_updated DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        }) {
            for (lbl, raw_val, is_active) in rows.flatten() {
                if is_active == 0 {
                    continue;
                }
                if let Some(secret) = extract_secret_from_credential_value(&raw_val) {
                    snap.credential_count += 1;
                    if snap.first_credential_secret.is_none() {
                        snap.first_credential_secret = Some(secret);
                        snap.first_credential_label =
                            lbl.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                    }
                }
            }
        }
    }

    snap.has_auth().then_some(snap)
}

fn resolve_config_paths(user_home: &Path) -> (PathBuf, PathBuf) {
    let dir = resolve_config_dir(user_home);
    (dir.join("opencode.jsonc"), dir.join("opencode.json"))
}

fn read_live_config(user_home: &Path) -> Option<(PathBuf, &'static str, String, Value)> {
    let (jsonc_path, json_path) = resolve_config_paths(user_home);
    for (path, key) in [
        (&jsonc_path, CONFIG_JSONC_FILE_KEY),
        (&json_path, CONFIG_FILE_KEY),
    ] {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(val) = parse_config_text(&raw) {
                return Some((path.clone(), key, raw, val));
            }
        }
    }
    None
}

fn valid_provider_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '#' | '"'))
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Derive a deterministic provider id from the base URL host
/// (e.g. `https://api.deepseek.com/v1` -> `deepseek.com`).
/// Derive the OpenCode provider id from a base URL (pure function on
/// non-secret fields; also used by the runtime-settings channel).
pub fn derive_provider_id(base_url: Option<&str>) -> String {
    let host = base_url
        .and_then(|u| Url::parse(u.trim()).ok())
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let cleaned = host
        .to_ascii_lowercase()
        .trim()
        .trim_start_matches("api.")
        .trim_start_matches("www.")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    if cleaned.is_empty() {
        DEFAULT_PROVIDER_ID.to_string()
    } else {
        cleaned
    }
}

/// Resolve the OpenCode provider id for a payload (explicit override wins,
/// otherwise derived from the base URL).
pub fn resolve_provider_id(payload: &SecretPayload) -> String {
    payload
        .provider_options
        .get("opencodeProviderId")
        .and_then(|v| valid_provider_id(v))
        .unwrap_or_else(|| derive_provider_id(payload.base_url.as_deref()))
}

fn parse_model_configs(raw: Option<&String>) -> Vec<(String, Value)> {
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
        let mut entry = Map::new();
        if let Some(name) = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.insert("name".to_string(), Value::String(name.to_string()));
        } else {
            entry.insert("name".to_string(), Value::String(id.to_string()));
        }
        entry.insert(
            "reasoning".to_string(),
            Value::Bool(
                obj.get("reasoning")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
        );
        let input: Vec<Value> = obj
            .get("input")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| Value::String(s.to_string()))
                    .collect()
            })
            .filter(|v: &Vec<Value>| !v.is_empty())
            .unwrap_or_else(|| vec![Value::String("text".to_string())]);
        entry.insert(
            "modalities".to_string(),
            json!({ "input": input, "output": ["text"] }),
        );
        let mut limit = Map::new();
        if let Some(ctx) = obj.get("contextWindow").and_then(Value::as_u64) {
            limit.insert("context".to_string(), Value::from(ctx));
        }
        if let Some(out) = obj.get("maxTokens").and_then(Value::as_u64) {
            limit.insert("output".to_string(), Value::from(out));
        }
        if !limit.is_empty() {
            entry.insert("limit".to_string(), Value::Object(limit));
        }
        if let Some(variants) = obj.get("variants").filter(|v| !v.is_null()) {
            entry.insert("variants".to_string(), variants.clone());
        }
        out.push((id.to_string(), Value::Object(entry)));
    }
    out
}

fn ensure_object<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
) -> Result<&'a mut Map<String, Value>> {
    if !parent.get(key).is_some_and(Value::is_object) {
        parent.insert(key.to_string(), Value::Object(Map::new()));
    }
    parent
        .get_mut(key)
        .and_then(Value::as_object_mut)
        .with_context(|| format!("OpenCode config key `{key}` must be a JSON object"))
}

fn has_opencode_config_options(payload: &SecretPayload) -> bool {
    payload.provider_options.keys().any(|k| {
        matches!(
            k.as_str(),
            "opencodeProviderId"
                | "opencodeNpm"
                | "opencodeDisplayName"
                | "opencodeSetCacheKey"
                | "opencodeModelConfigs"
                | "opencodeSubagentModel"
                | "subagentModel"
                | "subagentModelClear"
        )
    })
}

/// Merge payload credentials & model capabilities into an existing OpenCode
/// config root, preserving unrelated keys (theme, `model`, other providers).
fn merge_config_value(existing: Option<&Value>, payload: &SecretPayload) -> Result<Value> {
    let mut root: Value = match existing {
        Some(val) if val.is_object() => val.clone(),
        _ => Value::Object(Map::new()),
    };
    let has_options = has_opencode_config_options(payload);
    let has_api_bits = payload.api_key.is_some()
        || payload.base_url.is_some()
        || payload.model.is_some()
        || has_options;
    if !has_api_bits {
        return Ok(root);
    }

    let provider_id = resolve_provider_id(payload);
    let root_obj = root
        .as_object_mut()
        .context("OpenCode config root must be a JSON object")?;
    let providers = ensure_object(root_obj, "provider")?;
    let entry = ensure_object(providers, &provider_id)?;

    let npm = payload
        .provider_options
        .get("opencodeNpm")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_OPENCODE_NPM);
    entry.insert("npm".to_string(), Value::String(npm.to_string()));

    let display = payload
        .provider_options
        .get("opencodeDisplayName")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(provider_id.as_str());
    entry.insert("name".to_string(), Value::String(display.to_string()));

    let options = ensure_object(entry, "options")?;
    if let Some(base_url) = payload
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        options.insert("baseURL".to_string(), Value::String(base_url.to_string()));
    }
    if let Some(api_key) = payload
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        options.insert("apiKey".to_string(), Value::String(api_key.to_string()));
    }
    let set_cache_key = payload
        .provider_options
        .get("opencodeSetCacheKey")
        .map(|s| s.trim())
        .unwrap_or("");
    options.insert(
        "setCacheKey".to_string(),
        Value::Bool(set_cache_key != "false"),
    );

    let mut models = parse_model_configs(payload.provider_options.get("opencodeModelConfigs"));
    if models.is_empty() {
        if let Some(model) = payload
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            models.push((
                model.to_string(),
                json!({
                    "name": model,
                    "reasoning": false,
                    "modalities": { "input": ["text"], "output": ["text"] },
                }),
            ));
        }
    }
    if !models.is_empty() {
        let models_obj = ensure_object(entry, "models")?;
        for (id, entry_val) in models {
            models_obj.insert(id, entry_val);
        }
    }

    // Surface the default model as `"<provider_id>/<model_id>"` (OpenCode format).
    if let Some(model) = payload
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(obj) = root.as_object_mut() {
            obj.insert(
                "model".to_string(),
                Value::String(format!("{provider_id}/{model}")),
            );
        }
    }

    // Subagent routing (stage-088 D3, OpenCode v2.4.4): only the
    // explore/general agent slots are written. The legacy top-level
    // `small_model` slot is never written and is dropped on save.
    // `opencodeSubagentModel` wins over the generic `subagentModel`; a value
    // without a provider prefix is qualified with this payload's provider id.
    // `subagentModelClear` removes the slots instead; other keys of
    // `agent.explore` / `agent.general` stay untouched.
    let subagent_clear = payload
        .provider_options
        .get("subagentModelClear")
        .map(|s| s.trim())
        .is_some_and(|s| s == "true");
    let subagent_model = payload
        .provider_options
        .get("opencodeSubagentModel")
        .or_else(|| payload.provider_options.get("subagentModel"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    if subagent_clear || subagent_model.is_some() {
        let root_obj = root
            .as_object_mut()
            .context("OpenCode config root must be a JSON object")?;
        // D3: the legacy `small_model` slot is no longer a panel-managed slot.
        root_obj.remove("small_model");
        if subagent_clear {
            if let Some(agent) = root_obj.get_mut("agent").and_then(Value::as_object_mut) {
                for slot in ["explore", "general"] {
                    if let Some(entry) = agent.get_mut(slot).and_then(Value::as_object_mut) {
                        entry.remove("model");
                        entry.remove("variant");
                        entry.remove("reasoningEffort");
                    }
                }
            }
        } else if let Some(m) = subagent_model {
            let qualified = if m.contains('/') {
                m.to_string()
            } else {
                format!("{provider_id}/{m}")
            };
            let agent = ensure_object(root_obj, "agent")?;
            for slot in ["explore", "general"] {
                let entry = ensure_object(agent, slot)?;
                entry.insert("model".to_string(), Value::String(qualified.clone()));
                // D3: `reasoningEffort` is the superseded v1 spelling.
                entry.remove("reasoningEffort");
            }
        }
    }
    Ok(root)
}

fn provider_objects<'a>(val: &'a Value) -> impl Iterator<Item = &'a Map<String, Value>> {
    ["provider", "providers"]
        .into_iter()
        .filter_map(|key| val.get(key).and_then(Value::as_object))
}

/// Walk `provider.<id>.options.apiKey` (and plural `providers`) entries and return the first non-empty key.
fn extract_first_api_key(val: &Value) -> Option<String> {
    for providers in provider_objects(val) {
        for (_, entry) in providers {
            if let Some(key) = entry
                .get("options")
                .and_then(|o| o.get("apiKey"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(key.to_string());
            }
        }
    }
    None
}

fn extract_first_base_url(val: &Value) -> Option<String> {
    for providers in provider_objects(val) {
        for (_, entry) in providers {
            if let Some(url) = entry
                .get("options")
                .and_then(|o| o.get("baseURL"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(url.to_string());
            }
        }
    }
    None
}

fn provider_count(val: &Value) -> usize {
    provider_objects(val).map(|o| o.len()).sum()
}

fn provider_id_names(val: &Value) -> Vec<String> {
    let mut names = Vec::new();
    for providers in provider_objects(val) {
        for key in providers.keys() {
            if !names.contains(key) {
                names.push(key.clone());
            }
        }
    }
    names
}

impl AgentProvider for OpencodeProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let live_cfg = read_live_config(user_home);
        let db_snap = inspect_opencode_db_at(&resolve_opencode_db_path(user_home));

        if let Some((_, key, raw, val)) = live_cfg {
            let mut payload = SecretPayload::default();
            payload.files.insert(key.to_string(), raw);

            payload.api_key = extract_first_api_key(&val).or_else(|| {
                db_snap
                    .as_ref()
                    .and_then(|s| s.first_credential_secret.clone())
            });
            payload.base_url = extract_first_base_url(&val).or_else(|| {
                db_snap
                    .as_ref()
                    .and_then(|s| s.active_account_url.clone())
            });
            if let Some(model) = val
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                // OpenCode stores the default model as `"<provider_id>/<model_id>"`.
                let model_id = model.rsplit_once('/').map(|(_, m)| m).unwrap_or(model);
                payload.model = Some(model_id.to_string());
            }

            let hint = match payload.api_key.as_deref() {
                Some(k) => format!("OpenCode API Key ({})", mask_secret(k)),
                None => match provider_id_names(&val).first() {
                    Some(id) => format!("OpenCode 配置 ({id})"),
                    None => "OpenCode 配置".to_string(),
                },
            };
            return Ok((payload, hint));
        }

        if let Some(snap) = db_snap {
            let mut payload = SecretPayload::default();
            payload.api_key = snap.first_credential_secret.clone();
            payload.base_url = snap.active_account_url.clone();
            payload
                .provider_options
                .insert("opencodeDbSource".to_string(), "opencode.db".to_string());
            if let Some(email) = snap.active_account_email.as_deref() {
                payload
                    .provider_options
                    .insert("opencodeAccountEmail".to_string(), email.to_string());
            }
            if let Some(access_token) = snap.active_access_token.as_deref() {
                let snapshot = json!({
                    "source": "opencode.db",
                    "email": snap.active_account_email,
                    "url": snap.active_account_url,
                    "accessToken": access_token,
                });
                let serialized = serde_json::to_string_pretty(&snapshot)
                    .context("failed to serialize OpenCode 2.x DB account snapshot")?;
                payload
                    .files
                    .insert(DB_ACCOUNT_SNAPSHOT_KEY.to_string(), serialized);
            }
            let hint = if let Some(email) = snap.active_account_email.as_deref() {
                format!("OpenCode 2.x Account ({email})")
            } else if let Some(label) = snap.first_credential_label.as_deref() {
                format!("OpenCode 2.x ({label})")
            } else if let Some(key) = snap.first_credential_secret.as_deref() {
                format!("OpenCode 2.x Credential ({})", mask_secret(key))
            } else {
                "OpenCode 2.x DB".to_string()
            };
            return Ok((payload, hint));
        }

        bail!("未在本机检测到 OpenCode 配置（opencode.json(c) 或 OpenCode 2.x opencode.db）");
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let (jsonc_path, json_path) = resolve_config_paths(user_home);
        vec![jsonc_path, json_path]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        let (jsonc_path, json_path) = resolve_config_paths(user_home);
        let config_dir = resolve_config_dir(user_home);
        fs::create_dir_all(&config_dir)
            .with_context(|| format!("failed to create {}", config_dir.display()))?;

        // Snapshot verbatim: `.jsonc` snapshots keep their path, `.json` likewise.
        if let Some(raw) = payload.files.get(CONFIG_JSONC_FILE_KEY) {
            write_snapshot_file(&jsonc_path, raw, true)?;
            touched.push(jsonc_path.clone());
        } else if let Some(raw) = payload.files.get(CONFIG_FILE_KEY) {
            write_snapshot_file(&json_path, raw, true)?;
            touched.push(json_path.clone());
        }

        let has_api_bits = payload.api_key.is_some()
            || payload.base_url.is_some()
            || payload.model.is_some()
            || has_opencode_config_options(payload);
        if has_api_bits {
            let (target_path, existing) = if jsonc_path.exists() {
                let raw = fs::read_to_string(&jsonc_path)?;
                (jsonc_path.clone(), Some(parse_config_text(&raw)?))
            } else if json_path.exists() {
                let raw = fs::read_to_string(&json_path)?;
                (json_path.clone(), Some(parse_config_text(&raw)?))
            } else {
                (json_path.clone(), None)
            };
            let merged = merge_config_value(existing.as_ref(), payload)?;
            let bytes = serde_json::to_vec_pretty(&merged)
                .context("failed to serialize OpenCode config")?;
            atomic_write_file(&target_path, &bytes, true)?;
            touched.push(target_path);
        }

        Ok(touched)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        let xdg_cfg = instance_dir.join("config");
        let opencode_dir = xdg_cfg.join("opencode");
        fs::create_dir_all(&opencode_dir)
            .with_context(|| format!("failed to create {}", opencode_dir.display()))?;

        // Snapshot wins over live config; merge payload on top either way.
        let base = if let Some(raw) = payload
            .files
            .get(CONFIG_JSONC_FILE_KEY)
            .or_else(|| payload.files.get(CONFIG_FILE_KEY))
        {
            let bytes = decode_snapshot_bytes(raw)?;
            parse_config_text(&String::from_utf8_lossy(&bytes)).ok()
        } else {
            read_live_config(user_home).map(|(_, _, _, val)| val)
        };
        let merged = merge_config_value(base.as_ref(), payload)?;
        let config_path = opencode_dir.join("opencode.json");
        let bytes =
            serde_json::to_vec_pretty(&merged).context("failed to serialize OpenCode config")?;
        atomic_write_file(&config_path, &bytes, true)?;

        let mut env = HashMap::new();
        env.insert("XDG_CONFIG_HOME".to_string(), xdg_cfg.display().to_string());
        env.insert(
            "OPENCODE_CONFIG".to_string(),
            config_path.display().to_string(),
        );
        env.insert(
            "OPENCODE_CONFIG_DIR".to_string(),
            opencode_dir.display().to_string(),
        );
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let mut parts = Vec::new();
        if let Some((_, _, _, val)) = read_live_config(user_home) {
            parts.push(format!("{} providers", provider_count(&val)));
            if let Some(k) = extract_first_api_key(&val) {
                parts.push(mask_secret(&k));
            }
        }
        if let Some(snap) = inspect_opencode_db_at(&resolve_opencode_db_path(user_home)) {
            let mut db_parts = vec!["OpenCode 2.x DB".to_string()];
            if let Some(email) = snap.active_account_email.as_deref() {
                db_parts.push(email.to_string());
            }
            if snap.credential_count > 0 {
                db_parts.push(format!("{} credentials", snap.credential_count));
            }
            if snap.account_count > 0 && snap.active_account_email.is_none() {
                db_parts.push(format!("{} accounts", snap.account_count));
            }
            if let Some(secret) = snap.first_credential_secret.as_deref() {
                if !parts.iter().any(|p| p.contains("...")) {
                    db_parts.push(mask_secret(secret));
                }
            }
            parts.push(db_parts.join(" · "));
        }

        if parts.is_empty() {
            (false, "未检测到默认鉴权".to_string())
        } else {
            (true, parts.join(" · "))
        }
    }

    fn check_payload(&self, payload: &SecretPayload) -> ProfileCheckResult {
        let checked_at = now_iso();
        let mut details = HashMap::new();

        if let Some(config_raw) = payload
            .files
            .get(CONFIG_JSONC_FILE_KEY)
            .or_else(|| payload.files.get(CONFIG_FILE_KEY))
        {
            match decode_snapshot_bytes(config_raw)
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .and_then(|text| parse_config_text(&text))
            {
                Ok(val) => {
                    details.insert("authType".to_string(), "OpenCode Config".to_string());
                    if let Some(k) = extract_first_api_key(&val) {
                        details.insert("maskedKey".to_string(), mask_secret(&k));
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "OpenCode 配置快照包含有效 API Key".to_string(),
                            details,
                            checked_at,
                        };
                    }
                    if val.as_object().is_some_and(|o| !o.is_empty()) {
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "OpenCode 配置快照结构完整".to_string(),
                            details,
                            checked_at,
                        };
                    }
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: "OpenCode 配置快照缺少 provider / apiKey".to_string(),
                        details,
                        checked_at,
                    };
                }
                Err(e) => {
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: format!("OpenCode 配置快照解析失败: {e}"),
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
                message: "OpenCode API Key 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        if payload
            .provider_options
            .get("opencodeDbSource")
            .is_some_and(|v| !v.trim().is_empty())
            || payload
                .files
                .get(DB_ACCOUNT_SNAPSHOT_KEY)
                .is_some_and(|v| !v.trim().is_empty())
        {
            details.insert("authType".to_string(), "OpenCode 2.x DB".to_string());
            if let Some(email) = payload.provider_options.get("opencodeAccountEmail") {
                details.insert("account".to_string(), email.clone());
            }
            return ProfileCheckResult {
                ok: true,
                status: "valid".to_string(),
                message: "OpenCode 2.x 本地凭据库已导入".to_string(),
                details,
                checked_at,
            };
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 OpenCode API Key 或配置文件".to_string(),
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
        let (jsonc_path, json_path) = resolve_config_paths(user_home);
        // Same target resolution as the auth channel: an existing opencode.jsonc
        // wins, otherwise opencode.json. `provider.*.options.apiKey` keys are
        // never touched (only unrelated top-level slots are written).
        let (target_path, existing) = if jsonc_path.exists() {
            let raw = fs::read_to_string(&jsonc_path)?;
            (jsonc_path, Some(parse_config_text(&raw)?))
        } else if json_path.exists() {
            let raw = fs::read_to_string(&json_path)?;
            (json_path, Some(parse_config_text(&raw)?))
        } else {
            (json_path, None)
        };
        let mut root = existing.unwrap_or_else(|| json!({}));
        let changed = apply_runtime_settings_to_value(&mut root, settings, ctx);
        let is_empty = root.as_object().map(|o| o.is_empty()).unwrap_or(false);
        if !changed && (is_empty || !target_path.exists()) && !target_path.exists() {
            return Ok(Vec::new());
        }
        let bytes =
            serde_json::to_vec_pretty(&root).context("failed to serialize OpenCode config")?;
        atomic_write_file(&target_path, &bytes, true)?;
        Ok(vec![target_path])
    }

    fn apply_runtime_settings_to_isolated_dir(
        &self,
        instance_dir: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<()> {
        // prepare_isolated_dir keeps OpenCode config at
        // `<instance_dir>/config/opencode/opencode.json` (XDG layout).
        let config_path = instance_dir
            .join("config")
            .join("opencode")
            .join("opencode.json");
        let existing = if config_path.exists() {
            let raw = fs::read_to_string(&config_path)?;
            Some(parse_config_text(&raw)?)
        } else {
            None
        };
        let mut root = existing.unwrap_or_else(|| json!({}));
        apply_runtime_settings_to_value(&mut root, settings, ctx);
        let bytes =
            serde_json::to_vec_pretty(&root).context("failed to serialize OpenCode config")?;
        atomic_write_file(&config_path, &bytes, true)?;
        Ok(())
    }
}

/// Stage-088 (D3)：解析 `compaction.buffer` 的百分比写法。只接受 `"1%"`–`"99%"`
/// 区间内、可带小数的百分比（如 `"15%"` / `"12.5%"`）；合法时原样（trim 后）
/// 写入字符串。其余写法返回 `None`，由调用方回落整数 token。
fn parse_compaction_buffer_percent(expr: &str) -> Option<Value> {
    let expr = expr.trim();
    let number = expr.strip_suffix('%')?;
    let looks_numeric = !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit() || c == '.')
        && number.chars().filter(|c| *c == '.').count() <= 1
        && number.chars().any(|c| c.is_ascii_digit());
    if !looks_numeric {
        return None;
    }
    number
        .parse::<f64>()
        .ok()
        .filter(|percent| *percent > 0.0 && *percent < 100.0)
        .map(|_| Value::String(expr.to_string()))
}

/// Stage-088 (D3)：解析纯非负整数字符串（如 `"16000"`）为整数 token。
fn parse_compaction_buffer_tokens(expr: &str) -> Option<Value> {
    let expr = expr.trim();
    if expr.is_empty() || !expr.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    expr.parse::<u64>().ok().map(Value::from)
}

/// Stage-088 (D3)：本次保存要写入 `compaction.buffer` 的值。优先
/// `auto_compact_trigger_expr`（百分比 > 纯整数），非法表达式则回落
/// `auto_compact_trigger_tokens`；两者皆无 → `None`（清理旧键）。
fn resolve_compaction_buffer(settings: &ProfileRuntimeSettings) -> Option<Value> {
    if let Some(expr) = settings
        .auto_compact_trigger_expr
        .as_deref()
        .map(str::trim)
        .filter(|expr| !expr.is_empty())
    {
        if let Some(percent) = parse_compaction_buffer_percent(expr) {
            return Some(percent);
        }
        if let Some(tokens) = parse_compaction_buffer_tokens(expr) {
            return Some(tokens);
        }
    }
    settings.auto_compact_trigger_tokens.map(Value::from)
}

/// Merge runtime settings into an OpenCode config root value. Only the
/// panel-managed slots are touched (`model`, `agent.{explore,general}.{model,variant}`,
/// `compaction.{auto,keep.tokens,buffer}`); the superseded `small_model` /
/// `reasoningEffort` / `compaction.reserved` spellings are cleaned on save.
/// `provider.*.options.apiKey` and every unrelated key stay untouched.
/// Returns true when any managed slot changed.
fn apply_runtime_settings_to_value(
    root: &mut Value,
    settings: &ProfileRuntimeSettings,
    ctx: &RuntimeApplyContext,
) -> bool {
    if !root.is_object() {
        *root = json!({});
    }
    let obj = root
        .as_object_mut()
        .expect("OpenCode config root must be a JSON object");
    let mut changed = false;

    let qualify = |model: &str| -> String {
        if model.contains('/') {
            model.to_string()
        } else {
            match ctx.provider_id.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(provider) => format!("{}/{}", provider.trim(), model),
                None => model.to_string(),
            }
        }
    };

    // Default model: written when configured; never deleted (the auth channel
    // also writes `model` on activation and owns the fallback).
    // T582：补丁形态下未提交跳过；显式 null 才清除顶层 `model`。
    if ctx.allows_default_model() {
        match settings
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(model) => {
                let qualified = qualify(model);
                if obj.get("model").and_then(Value::as_str) != Some(qualified.as_str()) {
                    obj.insert("model".to_string(), Value::String(qualified));
                    changed = true;
                }
            }
            None if ctx.has_field_mask() => {
                if obj.remove("model").is_some() {
                    changed = true;
                }
            }
            None => {}
        }
    }

    // Subagent slots (stage-088 D3 / OpenCode v2.4.4): model and thinking are
    // written per agent as `agent.<id>.{model,variant}`; the legacy top-level
    // `small_model` and per-agent `reasoningEffort` slots are never written and
    // are cleaned on every save. Other keys of `agent.explore` /
    // `agent.general` stay untouched.
    let sub_model = settings
        .subagent_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sub_effort = settings
        .subagent_thinking_level
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // T582：subagent 模型/思考是两个独立字段，补丁形态下各自只写自己的键。
    let sub_model_allowed = ctx.allows_subagent_model();
    let sub_think_allowed = ctx.allows_subagent_thinking_level();
    if sub_model_allowed || sub_think_allowed {
        if obj.remove("small_model").is_some() {
            changed = true;
        }
    }
    if sub_model_allowed {
        if let Some(m) = sub_model {
            let qualified = qualify(m);
            let agent = match ensure_object(obj, "agent") {
                Ok(agent) => agent,
                Err(_) => return changed,
            };
            for slot in ["explore", "general"] {
                let entry = match ensure_object(agent, slot) {
                    Ok(entry) => entry,
                    Err(_) => continue,
                };
                if entry.get("model").and_then(Value::as_str) != Some(qualified.as_str()) {
                    entry.insert("model".to_string(), Value::String(qualified.clone()));
                    changed = true;
                }
                if sub_think_allowed {
                    match sub_effort {
                        Some(level) => {
                            if entry.get("variant").and_then(Value::as_str) != Some(level) {
                                entry.insert("variant".to_string(), Value::String(level.to_string()));
                                changed = true;
                            }
                        }
                        None => {
                            if entry.remove("variant").is_some() {
                                changed = true;
                            }
                        }
                    }
                }
                if entry.remove("reasoningEffort").is_some() {
                    changed = true;
                }
            }
        } else if let Some(agent) = obj.get_mut("agent").and_then(Value::as_object_mut) {
            for slot in ["explore", "general"] {
                let Some(entry) = agent.get_mut(slot).and_then(Value::as_object_mut) else {
                    continue;
                };
                if entry.remove("model").is_some() {
                    changed = true;
                }
                if sub_think_allowed && entry.remove("variant").is_some() {
                    changed = true;
                }
                if entry.remove("reasoningEffort").is_some() {
                    changed = true;
                }
            }
        }
    } else if sub_think_allowed {
        // 只提交思考等级：仅写/清 variant，不碰 model。
        for slot in ["explore", "general"] {
            if sub_effort.is_some() {
                let agent = match ensure_object(obj, "agent") {
                    Ok(agent) => agent,
                    Err(_) => return changed,
                };
                let entry = match ensure_object(agent, slot) {
                    Ok(entry) => entry,
                    Err(_) => continue,
                };
                let level = sub_effort.unwrap();
                if entry.get("variant").and_then(Value::as_str) != Some(level) {
                    entry.insert("variant".to_string(), Value::String(level.to_string()));
                    changed = true;
                }
                if entry.remove("reasoningEffort").is_some() {
                    changed = true;
                }
            } else if let Some(entry) = obj
                .get_mut("agent")
                .and_then(Value::as_object_mut)
                .and_then(|agent| agent.get_mut(slot))
                .and_then(Value::as_object_mut)
            {
                if entry.remove("variant").is_some() {
                    changed = true;
                }
                if entry.remove("reasoningEffort").is_some() {
                    changed = true;
                }
            }
        }
    }

    // Compaction (stage-088 D3 / OpenCode v2.4.4): `auto` follows the toggle,
    // `keep.tokens` mirrors the keep-recent tunable and the threshold is
    // written as `buffer` (percentage first). The legacy `reserved` key is no
    // longer derived from the default model window and is cleaned on save.
    let comp_trigger_expr = settings
        .auto_compact_trigger_expr
        .as_deref()
        .map(str::trim)
        .filter(|expr| !expr.is_empty());
    // T582：压缩段只在至少一个压缩字段被提交（或全量旧通道）时进入。
    let comp_touched = ctx.allows_auto_compact_enabled()
        || ctx.allows_auto_compact_trigger_tokens()
        || ctx.allows_auto_compact_trigger_expr()
        || ctx.allows_auto_compact_keep_recent_tokens();
    let comp_actionable = comp_touched
        && (settings.auto_compact_enabled.is_some()
            || settings.auto_compact_trigger_tokens.is_some()
            || comp_trigger_expr.is_some()
            || settings.auto_compact_keep_recent_tokens.is_some()
            || obj.contains_key("compaction"));
    if comp_actionable {
        let compaction = match ensure_object(obj, "compaction") {
            Ok(comp) => comp,
            Err(_) => return changed,
        };
        // Y2: 面板无表态（None）时清掉历史 `auto: false` 残留的标记。
        // T582：补丁形态下未提交 autoCompactEnabled 时整段不碰 `auto`；
        // 显式 null（has_field_mask 且已进入本段）清除任意 `auto` 值。
        if ctx.allows_auto_compact_enabled() {
        if let Some(enabled) = settings.auto_compact_enabled {
            if compaction.get("auto").and_then(Value::as_bool) != Some(enabled) {
                compaction.insert("auto".to_string(), Value::Bool(enabled));
                changed = true;
            }
        } else if ctx.has_field_mask() {
            if compaction.remove("auto").is_some() {
                changed = true;
            }
        } else if compaction.get("auto").and_then(Value::as_bool) == Some(false) {
            // Y2: 仅在原值恰为 false 时清理（true/缺省不动），OpenCode
            // 默认语义 = 键缺席，历史 false 不再每轮重写。
            compaction.remove("auto");
            changed = true;
        }
        }
        // `compaction.keep.tokens`：保留 `keep` 内其他键，清空后整键移除。
        if ctx.allows_auto_compact_keep_recent_tokens() {
        match settings.auto_compact_keep_recent_tokens {
            Some(tokens) => {
                let keep = match ensure_object(compaction, "keep") {
                    Ok(keep) => keep,
                    Err(_) => return changed,
                };
                if keep.get("tokens").and_then(Value::as_u64) != Some(tokens) {
                    keep.insert("tokens".to_string(), Value::from(tokens));
                    changed = true;
                }
            }
            None => {
                let mut drop_keep = false;
                if let Some(keep) = compaction.get_mut("keep").and_then(Value::as_object_mut) {
                    if keep.remove("tokens").is_some() {
                        changed = true;
                    }
                    drop_keep = keep.is_empty();
                }
                if drop_keep {
                    compaction.remove("keep");
                    changed = true;
                }
            }
        }
        }
        // D3：`compaction.reserved` 旧写法一律清理；阈值改写 `compaction.buffer`。
        // T582：仅触发字段被提交（或全量通道）时清理/重写阈值槽位。
        if ctx.allows_auto_compact_trigger_tokens() || ctx.allows_auto_compact_trigger_expr() {
        if compaction.remove("reserved").is_some() {
            changed = true;
        }
        let buffer_value = if ctx.has_field_mask() && !ctx.allows_auto_compact_trigger_expr() {
            settings.auto_compact_trigger_tokens.map(Value::from)
        } else {
            resolve_compaction_buffer(settings)
        };
        match buffer_value {
            Some(buffer) => {
                if compaction.get("buffer") != Some(&buffer) {
                    compaction.insert("buffer".to_string(), buffer);
                    changed = true;
                }
            }
            None => {
                if compaction.remove("buffer").is_some() {
                    changed = true;
                }
            }
        }
        }
    }

    // 清理后 `compaction` 变成空对象则一并移除（compaction 借用已随上一块
    // 结束，此处可安全改写 obj）。T582：本次未触碰压缩段时保持原样。
    if comp_touched
        && obj
        .get("compaction")
        .and_then(Value::as_object)
        .is_some_and(|m| m.is_empty())
    {
        obj.remove("compaction");
        changed = true;
    }

    // Stage-028 S1 `enabled_models` channel: in-place sync of the existing
    // `provider.<id>.models` object. Strictly conditional: only on a
    // third-party API profile with a non-empty `enabledModels` snapshot AND
    // an already-present `provider.<id>` node — the provider is never
    // created and `options.apiKey` / `options.baseURL` are never touched.
    // Existing keys keep their full original object; new keys get the
    // canonical minimal entry (`name`, `limit.context` only for a non-zero
    // window); keys absent from the snapshot are removed; key order follows
    // the snapshot.
    if let Some(enabled) = settings.enabled_models.as_ref().filter(|enabled| {
        ctx.allows_enabled_models()
            && !enabled.is_empty()
            && ctx.is_third_party_api
            && ctx
                .provider_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|id| !id.is_empty())
    }) {
        let provider_id = ctx
            .provider_id
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        if let Some(entry) = obj
            .get_mut("provider")
            .and_then(Value::as_object_mut)
            .and_then(|providers| providers.get_mut(provider_id))
            .and_then(Value::as_object_mut)
        {
            let existing_models = entry
                .get("models")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut rebuilt = Map::new();
            for option in enabled {
                let id = option.id.trim();
                if id.is_empty() || rebuilt.contains_key(id) {
                    continue;
                }
                if let Some(original) = existing_models.get(id) {
                    rebuilt.insert(id.to_string(), original.clone());
                } else {
                    let mut new_entry = Map::new();
                    new_entry.insert(
                        "name".to_string(),
                        Value::String(
                            option
                                .name
                                .clone()
                                .map(|name| name.trim().to_string())
                                .filter(|name| !name.is_empty())
                                .unwrap_or_else(|| id.to_string()),
                        ),
                    );
                    if let Some(window) = option.context_window.filter(|window| *window > 0) {
                        new_entry.insert("limit".to_string(), json!({ "context": window }));
                    }
                    rebuilt.insert(id.to_string(), Value::Object(new_entry));
                }
            }
            if rebuilt != existing_models {
                entry.insert("models".to_string(), Value::Object(rebuilt));
                changed = true;
            }
        }
    }

    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::RuntimeModelOption;
    use tempfile::tempdir;

    fn write_jsonc(home: &Path, content: &str) {
        let dir = home.join(".config").join("opencode");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("opencode.jsonc"), content).unwrap();
    }

    #[test]
    fn strip_json_comments_preserves_strings_and_blocks() {
        let raw = r#"{
        // line comment with "quotes" inside
        "url": "https://x.test/a//b", /* block
            comment */ "c": "*/ not a comment", "d": "esc \" quote // here",
        "e": 1,
        }"#;
        let stripped = strip_json_comments(raw);
        let val: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(val["url"], "https://x.test/a//b");
        assert_eq!(val["c"], "*/ not a comment");
        assert_eq!(val["d"], "esc \" quote // here");
        assert_eq!(val["e"], 1);
        assert!(!stripped.contains("line comment"));
        assert!(!stripped.contains("comment */"));
    }

    #[test]
    fn opencode_apply_accumulates_provider_and_preserves_existing_keys() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(
            &home,
            r#"{
            // user theme and default model must survive
            "theme": "dark",
            "model": "old-provider/old-model",
            "provider": {
                "old": {
                    "npm": "@ai-sdk/old",
                    "options": { "apiKey": "old-key-123456" }
                }
            },
        }"#,
        );

        let mut provider_options = HashMap::new();
        provider_options.insert(
            "opencodeModelConfigs".into(),
            r#"[{"id":"glm-5.4","name":"GLM 5.4","reasoning":true,"input":["text","image"],"contextWindow":1048576,"maxTokens":131072,"variants":{"high":{"reasoning_effort":"high"}}},{"id":"glm-5.3-flash"}]"#.into(),
        );
        provider_options.insert("opencodeDisplayName".into(), "Zhipu GLM".into());
        let payload = SecretPayload {
            api_key: Some("sk-zhipu-12345678".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.4".into()),
            provider_options,
            ..Default::default()
        };

        let provider = OpencodeProvider;
        let touched = provider.apply_to_default(&home, &payload).unwrap();
        let jsonc_path = home.join(".config/opencode/opencode.jsonc");
        // Payload carries no `files` snapshot, so only the merge touch fires.
        assert_eq!(touched, vec![jsonc_path.clone()]);

        let raw = fs::read_to_string(&jsonc_path).unwrap();
        let val = parse_config_text(&raw).unwrap();

        // Unrelated keys survive the JSONC comment-stripping merge.
        assert_eq!(val["theme"], "dark");
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");
        let old = &val["provider"]["old"];
        assert_eq!(old["npm"], "@ai-sdk/old");
        assert_eq!(old["options"]["apiKey"], "old-key-123456");

        let entry = &val["provider"]["open-bigmodel-cn"];
        assert_eq!(entry["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(entry["name"], "Zhipu GLM");
        assert_eq!(
            entry["options"]["baseURL"],
            "https://open.bigmodel.cn/api/coding/paas/v4"
        );
        assert_eq!(entry["options"]["apiKey"], "sk-zhipu-12345678");
        assert_eq!(entry["options"]["setCacheKey"], true);

        let glm54 = &entry["models"]["glm-5.4"];
        assert_eq!(glm54["name"], "GLM 5.4");
        assert_eq!(glm54["reasoning"], true);
        assert_eq!(glm54["modalities"]["input"][0], "text");
        assert_eq!(glm54["modalities"]["input"][1], "image");
        assert_eq!(glm54["modalities"]["output"][0], "text");
        assert_eq!(glm54["limit"]["context"], 1048576);
        assert_eq!(glm54["limit"]["output"], 131072);
        assert_eq!(glm54["variants"]["high"]["reasoning_effort"], "high");
        // Second configured model with defaults filled in.
        assert_eq!(entry["models"]["glm-5.3-flash"]["reasoning"], false);
        assert_eq!(
            entry["models"]["glm-5.3-flash"]["modalities"]["input"][0],
            "text"
        );

        // Re-apply with a second vendor must keep the first provider entry.
        let payload2 = SecretPayload {
            api_key: Some("sk-deepseek-87654321".into()),
            base_url: Some("https://api.deepseek.com/v1".into()),
            model: Some("deepseek-flash".into()),
            ..Default::default()
        };
        provider.apply_to_default(&home, &payload2).unwrap();
        let val2 = parse_config_text(&fs::read_to_string(&jsonc_path).unwrap()).unwrap();
        assert_eq!(
            val2["provider"]["open-bigmodel-cn"]["options"]["apiKey"],
            "sk-zhipu-12345678"
        );
        assert_eq!(
            val2["provider"]["deepseek-com"]["options"]["apiKey"],
            "sk-deepseek-87654321"
        );
        assert_eq!(val2["theme"], "dark");
    }

    #[test]
    fn opencode_defaults_write_main_model_and_respect_options() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");

        let payload = SecretPayload {
            api_key: Some("sk-opencode-111111".into()),
            base_url: Some("https://opencode.ai/zen/v1".into()),
            model: Some("gpt-6-sol".into()),
            ..Default::default()
        };
        OpencodeProvider.apply_to_default(&home, &payload).unwrap();
        let raw = fs::read_to_string(home.join(".config/opencode/opencode.json")).unwrap();
        let val: Value = serde_json::from_str(&raw).unwrap();
        let entry = &val["provider"]["opencode-ai"];
        assert_eq!(entry["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(entry["name"], "opencode-ai");
        assert_eq!(entry["options"]["setCacheKey"], true);
        assert_eq!(entry["models"]["gpt-6-sol"]["name"], "gpt-6-sol");
        assert_eq!(entry["models"]["gpt-6-sol"]["reasoning"], false);
        assert_eq!(
            entry["models"]["gpt-6-sol"]["modalities"]["output"][0],
            "text"
        );
        assert_eq!(val["model"], "opencode-ai/gpt-6-sol");

        let mut opts = HashMap::new();
        opts.insert("opencodeSetCacheKey".into(), "false".into());
        opts.insert("opencodeProviderId".into(), "zen_go".into());
        let payload_off = SecretPayload {
            api_key: Some("sk-opencode-222222".into()),
            base_url: Some("https://opencode.ai/zen/go/v1".into()),
            model: Some("kimi-k3.1-pro".into()),
            provider_options: opts,
            ..Default::default()
        };
        OpencodeProvider
            .apply_to_default(&home, &payload_off)
            .unwrap();
        let val2: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        let go_entry = &val2["provider"]["zen_go"];
        assert_eq!(go_entry["options"]["setCacheKey"], false);
        assert_eq!(go_entry["name"], "zen_go");
        assert!(val2["provider"]["opencode-ai"].is_object());
    }

    #[test]
    fn opencode_isolated_dir_sets_xdg_and_opencode_config_env() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(&home, r#"{ "theme": "dark" }"#);
        let payload = SecretPayload {
            api_key: Some("sk-isolated-9999".into()),
            base_url: Some("https://api.example.com/v1".into()),
            model: Some("test-model".into()),
            ..Default::default()
        };

        let inst_dir = tmp.path().join("inst-opencode");
        let env = OpencodeProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        let xdg = inst_dir.join("config");
        let cfg = inst_dir
            .join("config")
            .join("opencode")
            .join("opencode.json");
        assert_eq!(
            env.get("XDG_CONFIG_HOME").map(String::as_str),
            Some(xdg.to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("OPENCODE_CONFIG").map(String::as_str),
            Some(cfg.to_string_lossy().as_ref())
        );

        let val: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        // Host `api.example.com` derives id `example-com` (non [A-Za-z0-9_-]
        // chars, incl. dots, map to `-`), same convention as `bigmodel-cn`.
        assert_eq!(
            val["provider"]["example-com"]["options"]["apiKey"],
            "sk-isolated-9999"
        );
        // Live theme is carried into the isolated config, but the host file stays untouched.
        assert_eq!(val["theme"], "dark");
        assert!(
            fs::read_to_string(home.join(".config/opencode/opencode.jsonc"))
                .unwrap()
                .contains("dark")
        );
    }

    #[test]
    fn opencode_missing_api_key_reports_error() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let payload = SecretPayload::default();
        let check = OpencodeProvider.check_payload(&payload);
        assert!(!check.ok);
        assert_eq!(check.status, "error");
        assert!(check.message.contains("API Key"));
        assert!(check.message.contains("OpenCode"));

        let (detected, summary) = OpencodeProvider.detect_live_summary(&home);
        assert!(!detected);
        assert_eq!(summary, "未检测到默认鉴权");

        // Empty payload has nothing to write: apply must not create any config file.
        let touched = OpencodeProvider.apply_to_default(&home, &payload).unwrap();
        assert!(touched.is_empty());
        assert!(!home.join(".config/opencode/opencode.json").exists());
    }

    #[test]
    fn opencode_capture_live_reads_jsonc_strips_comments_and_masks_key() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(
            &home,
            r#"{
            // opencode zen config
            "theme": "opencode",
            "model": "zen/claude-sonnet-5-5",
            "provider": {
                "zen": {
                    "npm": "@ai-sdk/openai-compatible",
                    "options": {
                        "baseURL": "https://opencode.ai/zen/v1",
                        "apiKey": "sk-zen-live-token-42",
                        "setCacheKey": true
                    }
                }
            }
        }"#,
        );

        let (payload, hint) = OpencodeProvider.capture_live(&home).unwrap();
        assert_eq!(payload.api_key.as_deref(), Some("sk-zen-live-token-42"));
        assert_eq!(
            payload.base_url.as_deref(),
            Some("https://opencode.ai/zen/v1")
        );
        assert_eq!(payload.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(payload.files.contains_key(CONFIG_JSONC_FILE_KEY));
        assert!(hint.contains("sk"));
        assert!(hint.contains("..."));

        let check = OpencodeProvider.check_payload(&payload);
        assert!(check.ok);
        assert_eq!(check.status, "valid");

        let (detected, summary) = OpencodeProvider.detect_live_summary(&home);
        assert!(detected);
        assert!(summary.contains("1 providers"));

        // Import the captured payload into a fresh home: the `.jsonc` snapshot
        // is restored to its original path (comments preserved verbatim) and
        // the merged update lands in that same `.jsonc` — no plain `.json`.
        let home2 = tmp.path().join("home2");
        let home2_jsonc = home2.join(".config/opencode/opencode.jsonc");
        OpencodeProvider.apply_to_default(&home2, &payload).unwrap();
        assert!(!home2.join(".config/opencode/opencode.json").exists());
        let val = parse_config_text(&fs::read_to_string(&home2_jsonc).unwrap()).unwrap();
        // The snapshot's original `zen` provider entry survives the merge.
        assert_eq!(
            val["provider"]["zen"]["options"]["apiKey"],
            "sk-zen-live-token-42"
        );
        // Default model is surfaced as `<derived_provider_id>/<model_id>`
        // (`opencode.ai` host -> `opencode-ai`), same as the apply test above.
        assert_eq!(val["model"], "opencode-ai/claude-sonnet-5-5");
    }

    #[test]
    fn opencode_subagent_model_writes_agent_slots_without_small_model() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(
            &home,
            r#"{
            "theme": "dark",
            "agent": {
                "explore": { "description": "fast explore", "model": "old/explore" },
                "general": { "description": "general agent", "prompt": "be nice" }
            },
        }"#,
        );

        let mut provider_options = HashMap::new();
        provider_options.insert("opencodeSubagentModel".into(), "glm-5.3-flash".into());
        let payload = SecretPayload {
            api_key: Some("sk-oc-sub-1000".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.4".into()),
            provider_options,
            ..Default::default()
        };
        OpencodeProvider.apply_to_default(&home, &payload).unwrap();

        let val = parse_config_text(
            &fs::read_to_string(home.join(".config/opencode/opencode.jsonc")).unwrap(),
        )
        .unwrap();
        // AT6 / D3: the legacy `small_model` slot is no longer written.
        assert!(val.get("small_model").is_none());
        assert_eq!(
            val["agent"]["explore"]["model"],
            "open-bigmodel-cn/glm-5.3-flash"
        );
        assert_eq!(
            val["agent"]["general"]["model"],
            "open-bigmodel-cn/glm-5.3-flash"
        );
        // Other keys of agent.explore / agent.general must survive.
        assert_eq!(val["agent"]["explore"]["description"], "fast explore");
        assert_eq!(val["agent"]["general"]["description"], "general agent");
        assert_eq!(val["agent"]["general"]["prompt"], "be nice");
        assert_eq!(val["theme"], "dark");
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");

        // Generic fallback key `subagentModel`; a value that already carries a
        // provider prefix stays verbatim (no double qualification).
        let tmp2 = tempdir().unwrap();
        let home2 = tmp2.path().join("home");
        let mut generic = HashMap::new();
        generic.insert("subagentModel".into(), "zhipu/glm-5.3-flash".into());
        let payload2 = SecretPayload {
            api_key: Some("sk-oc-sub-1001".into()),
            base_url: Some("https://api.deepseek.com/v1".into()),
            model: Some("deepseek-chat".into()),
            provider_options: generic,
            ..Default::default()
        };
        OpencodeProvider
            .apply_to_default(&home2, &payload2)
            .unwrap();
        let val2 = parse_config_text(
            &fs::read_to_string(home2.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        assert!(val2.get("small_model").is_none());
        assert_eq!(val2["agent"]["explore"]["model"], "zhipu/glm-5.3-flash");
        assert_eq!(val2["agent"]["general"]["model"], "zhipu/glm-5.3-flash");
    }

    #[test]
    fn opencode_subagent_model_clear_removes_small_model_and_agent_models() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(
            &home,
            r#"{
            "small_model": "open-bigmodel-cn/glm-5.3-flash",
            "agent": {
                "explore": { "description": "keep me", "model": "old", "variant": "high", "reasoningEffort": "high" },
                "general": { "model": "old", "variant": "low" }
            },
        }"#,
        );

        let mut provider_options = HashMap::new();
        provider_options.insert("subagentModelClear".into(), "true".into());
        let payload = SecretPayload {
            api_key: Some("sk-oc-clear-1002".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.4".into()),
            provider_options,
            ..Default::default()
        };
        OpencodeProvider.apply_to_default(&home, &payload).unwrap();

        let val = parse_config_text(
            &fs::read_to_string(home.join(".config/opencode/opencode.jsonc")).unwrap(),
        )
        .unwrap();
        assert!(val.get("small_model").is_none());
        assert!(val["agent"]["explore"].get("model").is_none());
        assert!(val["agent"]["explore"].get("variant").is_none());
        assert!(val["agent"]["explore"].get("reasoningEffort").is_none());
        assert!(val["agent"]["general"].get("model").is_none());
        assert!(val["agent"]["general"].get("variant").is_none());
        // Non-model keys of the agent slots must survive the clear.
        assert_eq!(val["agent"]["explore"]["description"], "keep me");
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");
    }

    #[test]
    fn opencode_runtime_settings_writes_slots_and_preserves_api_keys() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let cfg_dir = home.join(".config").join("opencode");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(
            cfg_dir.join("opencode.json"),
            r#"{"theme":"dark","model":"open-bigmodel-cn/glm-5.4","small_model":"open-bigmodel-cn/glm-old-flash","provider":{"open-bigmodel-cn":{"options":{"apiKey":"sk-oc-keep","baseURL":"https://keep.test"}}},"agent":{"explore":{"description":"keep me","reasoningEffort":"low"},"plan":{"model":"untouched"}},"compaction":{"reserved":448576,"keep":{"turns":5}}}"#,
        )
        .unwrap();
        let stamp = |p: &Path| fs::read_to_string(p).unwrap_or_default();
        let json_before = stamp(&cfg_dir.join("opencode.json"));

        let settings = ProfileRuntimeSettings {
            default_model: Some("glm-5.4".into()),
            subagent_model: Some("open-bigmodel-cn/glm-5.3-flash".into()),
            subagent_thinking_level: Some("high".into()),
            auto_compact_enabled: Some(true),
            auto_compact_trigger_tokens: Some(600_000),
            auto_compact_trigger_expr: Some("15%".into()),
            auto_compact_keep_recent_tokens: Some(20_000),
            enabled_models: Some(vec![RuntimeModelOption {
                id: "glm-5.3-flash".into(),
                name: Some("GLM 5.3 Flash".into()),
                context_window: Some(1_048_576),
                reasoning_levels: None,
            }]),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::from([("glm-5.4".to_string(), 1_048_576)]),
            ..Default::default()
        };
        let touched = OpencodeProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![cfg_dir.join("opencode.json")]);

        let val: Value = serde_json::from_str(&stamp(&cfg_dir.join("opencode.json"))).unwrap();
        assert_eq!(val["theme"], "dark");
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");
        // AT6 / D3: `small_model` / `reasoningEffort` / `compaction.reserved`
        // are the superseded v1 spellings and are cleaned on save.
        assert!(val.get("small_model").is_none());
        assert_eq!(
            val["agent"]["explore"]["model"],
            "open-bigmodel-cn/glm-5.3-flash"
        );
        assert_eq!(val["agent"]["explore"]["variant"], "high");
        assert!(val["agent"]["explore"].get("reasoningEffort").is_none());
        assert_eq!(val["agent"]["general"]["variant"], "high");
        assert!(val["agent"]["general"].get("reasoningEffort").is_none());
        assert_eq!(val["agent"]["plan"]["model"], "untouched");
        assert_eq!(val["compaction"]["auto"], true);
        assert_eq!(val["compaction"]["keep"]["tokens"], 20_000);
        // Non-managed `keep` siblings survive.
        assert_eq!(val["compaction"]["keep"]["turns"], 5);
        // `autoCompactTriggerExpr "15%"` wins over the token fallback.
        assert_eq!(val["compaction"]["buffer"], "15%");
        assert!(val["compaction"].get("reserved").is_none());
        // AT2 red line: provider API keys survive byte-identical in value.
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["options"]["apiKey"],
            "sk-oc-keep"
        );
        // Stage-028 S1 zero regression: `enabled_models` still syncs in place.
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["models"]["glm-5.3-flash"]["name"],
            "GLM 5.3 Flash"
        );

        // Unset slots are cleared; other agent/compaction keys survive.
        let cleared = ProfileRuntimeSettings::default();
        OpencodeProvider
            .apply_runtime_settings_only(&home, &cleared, &ctx)
            .unwrap();
        let val: Value = serde_json::from_str(&stamp(&cfg_dir.join("opencode.json"))).unwrap();
        assert!(val.get("small_model").is_none());
        assert!(val["agent"]["explore"].get("model").is_none());
        assert!(val["agent"]["explore"].get("variant").is_none());
        assert!(val["agent"]["explore"].get("reasoningEffort").is_none());
        assert_eq!(val["agent"]["explore"]["description"], "keep me");
        // `model` has no None-delete semantics (auth channel owns the fallback).
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");
        assert_eq!(val["compaction"]["auto"], true);
        // `keep` 的其他键保留，仅清理 `tokens`。
        assert!(val["compaction"]["keep"].get("tokens").is_none());
        assert_eq!(val["compaction"]["keep"]["turns"], 5);
        assert!(val["compaction"].get("buffer").is_none());
        assert!(val["compaction"].get("reserved").is_none());
        // The model catalog and API key survive the cleared-settings save.
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["options"]["apiKey"],
            "sk-oc-keep"
        );
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["models"]["glm-5.3-flash"]["name"],
            "GLM 5.3 Flash"
        );
        assert!(json_before.contains("sk-oc-keep"));

        // Isolated dir: XDG layout target.
        let inst_dir = tmp.path().join("inst-oc-rt");
        OpencodeProvider
            .apply_runtime_settings_to_isolated_dir(
                &inst_dir,
                &ProfileRuntimeSettings {
                    default_model: Some("glm-5.4".into()),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        let val: Value = serde_json::from_str(
            &fs::read_to_string(
                inst_dir
                    .join("config")
                    .join("opencode")
                    .join("opencode.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");
    }

    // Y2 回归：面板无表态（autoCompactEnabled=None）时，历史
    // `compaction.auto: false` 被清理（仅 false；true/缺省不动），
    // 非托管兄弟键保留，清成空对象后 `compaction` 整键移除。
    #[test]
    fn opencode_runtime_settings_none_cleans_stale_compaction_auto_false() {
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };

        // ① 历史 false 被清理；非托管兄弟键保留（reserved 为面板托管键，
        // None 下的移除是既有语义，不在本断言范围）。
        let mut root = json!({"compaction":{"auto":false,"keepRecentTurns":5},"model":"m"});
        assert!(apply_runtime_settings_to_value(
            &mut root,
            &ProfileRuntimeSettings::default(),
            &ctx
        ));
        assert!(root["compaction"].get("auto").is_none());
        assert_eq!(root["compaction"]["keepRecentTurns"], 5);
        assert_eq!(root["model"], "m");

        // ② 清理后 compaction 变空对象 → 整键移除。
        let mut root = json!({"compaction":{"auto":false}});
        assert!(apply_runtime_settings_to_value(
            &mut root,
            &ProfileRuntimeSettings::default(),
            &ctx
        ));
        assert!(root.get("compaction").is_none());

        // ③ 原值 true 不动（无变更）。
        let mut root = json!({"compaction":{"auto":true}});
        assert!(!apply_runtime_settings_to_value(
            &mut root,
            &ProfileRuntimeSettings::default(),
            &ctx
        ));
        assert_eq!(root["compaction"]["auto"], true);

        // ④ 面板显式 Some(false) 仍写 auto=false（面板表态优先，不清理）。
        let mut root = json!({"compaction":{"auto":true}});
        let explicit_off = ProfileRuntimeSettings {
            auto_compact_enabled: Some(false),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_value(
            &mut root,
            &explicit_off,
            &ctx
        ));
        assert_eq!(root["compaction"]["auto"], false);
    }

    // AT6 / D3：opencode v2.4.4 写法 —— subagent 思考走
    // `agent.<id>.variant`，历史 `small_model` / `reasoningEffort` 保存时清理。
    #[test]
    fn opencode_runtime_settings_cleans_legacy_small_model_and_reasoning_effort() {
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };

        // ① 仅历史旧键：`small_model` 与两槽位的 `reasoningEffort` 被清理。
        let mut root = json!({
            "small_model": "open-bigmodel-cn/glm-old-flash",
            "agent": {
                "explore": {
                    "model": "open-bigmodel-cn/glm-old-flash",
                    "reasoningEffort": "high",
                    "description": "keep"
                },
                "general": { "reasoningEffort": "low" },
                "plan": { "model": "untouched", "reasoningEffort": "high" }
            }
        });
        assert!(apply_runtime_settings_to_value(
            &mut root,
            &ProfileRuntimeSettings::default(),
            &ctx
        ));
        assert!(root.get("small_model").is_none());
        assert!(root["agent"]["explore"].get("model").is_none());
        assert!(root["agent"]["explore"].get("reasoningEffort").is_none());
        assert_eq!(root["agent"]["explore"]["description"], "keep");
        assert!(root["agent"]["general"].get("reasoningEffort").is_none());
        // 未托管槽位（plan）不受影响。
        assert_eq!(root["agent"]["plan"]["model"], "untouched");
        assert_eq!(root["agent"]["plan"]["reasoningEffort"], "high");

        // ② 新写法：`agent.<id>.variant`，不再写 `small_model` /
        // `reasoningEffort`。
        let mut root = json!({
            "small_model": "old/flash",
            "agent": { "explore": { "reasoningEffort": "low" } }
        });
        let settings = ProfileRuntimeSettings {
            subagent_model: Some("glm-5.3-flash".into()),
            subagent_thinking_level: Some("xhigh".into()),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_value(&mut root, &settings, &ctx));
        assert!(root.get("small_model").is_none());
        for slot in ["explore", "general"] {
            assert_eq!(
                root["agent"][slot]["model"],
                "open-bigmodel-cn/glm-5.3-flash"
            );
            assert_eq!(root["agent"][slot]["variant"], "xhigh");
            assert!(root["agent"][slot].get("reasoningEffort").is_none());
        }

        // ③ 清空思考档位：移除 `variant`，保留 `model`。
        let settings = ProfileRuntimeSettings {
            subagent_model: Some("glm-5.3-flash".into()),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_value(&mut root, &settings, &ctx));
        assert_eq!(
            root["agent"]["explore"]["model"],
            "open-bigmodel-cn/glm-5.3-flash"
        );
        assert!(root["agent"]["explore"].get("variant").is_none());
        // ④ 幂等：同一配置重放不再变更。
        assert!(!apply_runtime_settings_to_value(&mut root, &settings, &ctx));
    }

    // AT6 / D3：`compaction.keep.tokens` 开放写入与清理（保留 keep 内其他键）。
    #[test]
    fn opencode_runtime_settings_writes_and_clears_compaction_keep_tokens() {
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            ..Default::default()
        };

        // ① 写入 `keep.tokens`，保留 `keep` 内其他键；清掉 `reserved`。
        let mut root = json!({"compaction": {"keep": {"turns": 5}, "reserved": 448_576}});
        let settings = ProfileRuntimeSettings {
            auto_compact_keep_recent_tokens: Some(20_000),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_value(&mut root, &settings, &ctx));
        assert_eq!(root["compaction"]["keep"]["tokens"], 20_000);
        assert_eq!(root["compaction"]["keep"]["turns"], 5);
        assert!(root["compaction"].get("reserved").is_none());
        // 幂等：同配置重放不再变更。
        assert!(!apply_runtime_settings_to_value(&mut root, &settings, &ctx));

        // ② None 清理 `keep.tokens`；`keep` 空后整键移除，
        // `compaction` 空后也整键移除。
        let mut root = json!({"compaction": {"keep": {"tokens": 20_000}}});
        assert!(apply_runtime_settings_to_value(
            &mut root,
            &ProfileRuntimeSettings::default(),
            &ctx
        ));
        assert!(root.get("compaction").is_none());

        // ③ `keep` 仍有其他键时只删 `tokens`。
        let mut root = json!({"compaction": {"keep": {"tokens": 20_000, "turns": 5}}});
        assert!(apply_runtime_settings_to_value(
            &mut root,
            &ProfileRuntimeSettings::default(),
            &ctx
        ));
        assert!(root["compaction"]["keep"].get("tokens").is_none());
        assert_eq!(root["compaction"]["keep"]["turns"], 5);
    }

    // AT6 / D3：阈值改写 `compaction.buffer`（百分比优先），不再按默认模型
    // 窗口换算 `compaction.reserved`。
    #[test]
    fn opencode_runtime_settings_writes_compaction_buffer_and_cleans_reserved() {
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::from([("glm-5.4".to_string(), 1_048_576)]),
            ..Default::default()
        };

        // ① 合法百分比优先于 `auto_compact_trigger_tokens`；旧 `reserved` 清理。
        let mut root = json!({"compaction": {"auto": true, "reserved": 448_576}});
        let settings = ProfileRuntimeSettings {
            auto_compact_trigger_expr: Some(" 15% ".into()),
            auto_compact_trigger_tokens: Some(600_000),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_value(&mut root, &settings, &ctx));
        assert_eq!(root["compaction"]["buffer"], "15%");
        assert!(root["compaction"].get("reserved").is_none());
        assert_eq!(root["compaction"]["auto"], true);

        // ② 纯非负整数字符串 → JSON 整数。
        let mut root = json!({"compaction": {"reserved": 1}});
        let settings = ProfileRuntimeSettings {
            auto_compact_trigger_expr: Some("16000".into()),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_value(&mut root, &settings, &ctx));
        assert_eq!(root["compaction"]["buffer"], 16_000);
        assert!(root["compaction"]["buffer"].is_number());

        // ③ 非法百分比表达式回落 `auto_compact_trigger_tokens`。
        let mut root = json!({});
        let settings = ProfileRuntimeSettings {
            auto_compact_trigger_expr: Some("abc%".into()),
            auto_compact_trigger_tokens: Some(80_000),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_value(&mut root, &settings, &ctx));
        assert_eq!(root["compaction"]["buffer"], 80_000);

        // ④ 越界百分比（100% / 0%）不是合法 buffer；无回落时清理旧值，
        // `compaction` 空后整键移除。
        for expr in ["100%", "0%", "-5%", "12.5.1%"] {
            let mut root = json!({"compaction": {"buffer": "20%"}});
            let settings = ProfileRuntimeSettings {
                auto_compact_trigger_expr: Some(expr.into()),
                ..Default::default()
            };
            assert!(apply_runtime_settings_to_value(&mut root, &settings, &ctx));
            assert!(root.get("compaction").is_none(), "expr={expr}");
        }

        // ⑤ 带小数的合法百分比原样写入。
        let mut root = json!({});
        let settings = ProfileRuntimeSettings {
            auto_compact_trigger_expr: Some("12.5%".into()),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_value(&mut root, &settings, &ctx));
        assert_eq!(root["compaction"]["buffer"], "12.5%");
    }

    #[test]
    fn opencode_runtime_settings_enabled_models_syncs_provider_models_in_place() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(
            &home,
            r#"{
            "theme": "dark",
            "provider": {
                "open-bigmodel-cn": {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "Zhipu",
                    "options": { "apiKey": "sk-oc-keep", "baseURL": "https://keep.test" },
                    "models": {
                        "glm-5.4": { "name": "GLM 5.4", "reasoning": true, "modalities": { "input": ["text", "image"], "output": ["text"] }, "variants": { "high": { "reasoning_effort": "high" } } },
                        "glm-old": { "name": "Old", "limit": { "context": 128000 } }
                    }
                },
                "other-provider": { "options": { "apiKey": "sk-other" } }
            },
        }"#,
        );
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let settings = ProfileRuntimeSettings {
            enabled_models: Some(vec![
                RuntimeModelOption {
                    id: "glm-5.4".into(),
                    ..Default::default()
                },
                RuntimeModelOption {
                    id: "glm-new".into(),
                    name: Some("GLM New".into()),
                    context_window: Some(250_000),
                    reasoning_levels: None,
                },
                RuntimeModelOption {
                    id: "glm-zero".into(),
                    name: Some("GLM Zero".into()),
                    context_window: Some(0),
                    reasoning_levels: None,
                },
            ]),
            ..Default::default()
        };
        let touched = OpencodeProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        let jsonc_path = home.join(".config/opencode/opencode.jsonc");
        assert_eq!(touched, vec![jsonc_path.clone()]);

        let val: Value = serde_json::from_str(&strip_json_comments(
            &fs::read_to_string(&jsonc_path).unwrap(),
        ))
        .unwrap();
        let provider = &val["provider"]["open-bigmodel-cn"];
        // Auth siblings stay untouched.
        assert_eq!(provider["options"]["apiKey"], "sk-oc-keep");
        assert_eq!(provider["options"]["baseURL"], "https://keep.test");
        assert_eq!(provider["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(
            val["provider"]["other-provider"]["options"]["apiKey"],
            "sk-other"
        );
        assert_eq!(val["theme"], "dark");
        let models = provider["models"].as_object().unwrap();
        assert_eq!(models.len(), 3);
        // Existing key keeps its FULL original object (variants / modalities).
        assert_eq!(models["glm-5.4"]["name"], "GLM 5.4");
        assert_eq!(
            models["glm-5.4"]["variants"]["high"]["reasoning_effort"],
            "high"
        );
        assert_eq!(
            models["glm-5.4"]["modalities"]["input"],
            serde_json::json!(["text", "image"])
        );
        // New keys get the canonical minimal entry; a 0 window writes no limit.
        assert_eq!(models["glm-new"]["name"], "GLM New");
        assert_eq!(models["glm-new"]["limit"]["context"], 250_000);
        assert_eq!(models["glm-zero"]["name"], "GLM Zero");
        assert!(models["glm-zero"].get("limit").is_none());
        // glm-old is removed from the snapshot.
        assert!(models.get("glm-old").is_none());

        // Idempotent re-apply: identical snapshot → identical content (the
        // existing-file path always rewrites, stage-027 behavior).
        let touched = OpencodeProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![jsonc_path.clone()]);
        let val: Value = serde_json::from_str(&strip_json_comments(
            &fs::read_to_string(&jsonc_path).unwrap(),
        ))
        .unwrap();
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["models"]
                .as_object()
                .unwrap()
                .len(),
            3
        );

        // Strict gate: provider node missing in the config → models untouched
        // (re-seed the original file first: the existing-file path rewrites).
        fs::write(
            &jsonc_path,
            r#"{"provider":{"other-provider":{"options":{"apiKey":"sk-other"},"models":{"keep":{"name":"Keep"}}}},"theme":"dark"}"#,
        )
        .unwrap();
        let missing_ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("absent-provider".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let touched = OpencodeProvider
            .apply_runtime_settings_only(&home, &settings, &missing_ctx)
            .unwrap();
        assert_eq!(touched, vec![jsonc_path.clone()]);
        let val: Value = serde_json::from_str(&strip_json_comments(
            &fs::read_to_string(&jsonc_path).unwrap(),
        ))
        .unwrap();
        assert_eq!(
            val["provider"]["other-provider"]["models"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            val["provider"]["other-provider"]["models"]["keep"]["name"],
            "Keep"
        );
        assert!(val["provider"].get("absent-provider").is_none());

        // Strict gate: official OAuth profile → models untouched.
        fs::write(
            &jsonc_path,
            r#"{"provider":{"open-bigmodel-cn":{"options":{"apiKey":"sk-oc-keep"},"models":{"keep":{"name":"Keep"}}}},"theme":"dark"}"#,
        )
        .unwrap();
        let official_ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let touched = OpencodeProvider
            .apply_runtime_settings_only(&home, &settings, &official_ctx)
            .unwrap();
        assert_eq!(touched, vec![jsonc_path.clone()]);
        let val: Value = serde_json::from_str(&strip_json_comments(
            &fs::read_to_string(&jsonc_path).unwrap(),
        ))
        .unwrap();
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["models"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["models"]["keep"]["name"],
            "Keep"
        );
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["options"]["apiKey"],
            "sk-oc-keep"
        );

        // Strict gate: no config file at all → nothing is created.
        let fresh = tempdir().unwrap();
        let touched = OpencodeProvider
            .apply_runtime_settings_only(fresh.path(), &settings, &ctx)
            .unwrap();
        assert!(touched.is_empty());
        assert!(!fresh
            .path()
            .join(".config")
            .join("opencode")
            .join("opencode.json")
            .exists());
    }

    #[test]
    fn opencode_isolated_dir_syncs_enabled_models_object() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("inst-oc-enabled");
        let config_path = inst_dir
            .join("config")
            .join("opencode")
            .join("opencode.json");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(
            &config_path,
            r#"{"provider":{"open-bigmodel-cn":{"options":{"apiKey":"sk-iso-keep"},"models":{"glm-old":{"name":"Old"}}}}}"#,
        )
        .unwrap();
        let settings = ProfileRuntimeSettings {
            enabled_models: Some(vec![RuntimeModelOption {
                id: "glm-5.4".into(),
                name: Some("GLM 5.4".into()),
                context_window: Some(1_048_576),
                reasoning_levels: None,
            }]),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        OpencodeProvider
            .apply_runtime_settings_to_isolated_dir(&inst_dir, &settings, &ctx)
            .unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        let provider = &val["provider"]["open-bigmodel-cn"];
        assert_eq!(provider["options"]["apiKey"], "sk-iso-keep");
        let models = provider["models"].as_object().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models["glm-5.4"]["name"], "GLM 5.4");
        assert_eq!(models["glm-5.4"]["limit"]["context"], 1_048_576);
        assert!(models.get("glm-old").is_none());
    }

    #[test]
    fn opencode_env_resolution_and_sqlite_2x_detection_and_capture() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        // 1. Env resolution priority: OPENCODE_CONFIG_DIR > XDG_CONFIG_HOME/opencode > <home>/.config/opencode
        assert_eq!(
            resolve_config_dir_with_env(&home, Some("/custom/oc"), Some("/xdg/cfg")),
            PathBuf::from("/custom/oc")
        );
        assert_eq!(
            resolve_config_dir_with_env(&home, Some("  "), Some("/xdg/cfg")),
            PathBuf::from("/xdg/cfg/opencode")
        );
        assert_eq!(
            resolve_config_dir_with_env(&home, None, None),
            home.join(".config/opencode")
        );

        // 2. OpenCode 2.x SQLite database without opencode.json(c)
        let db_path = resolve_opencode_db_path_with_env(&home, None);
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE account (
                id TEXT PRIMARY KEY,
                email TEXT NOT NULL,
                url TEXT NOT NULL,
                access_token TEXT NOT NULL,
                refresh_token TEXT NOT NULL,
                token_expiry INTEGER,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL
            );
            CREATE TABLE account_state (
                id INTEGER PRIMARY KEY,
                active_account_id TEXT
            );
            CREATE TABLE credential (
                id TEXT PRIMARY KEY,
                integration_id TEXT,
                label TEXT NOT NULL,
                value TEXT NOT NULL,
                connector_id TEXT,
                method_id TEXT,
                active INTEGER,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO account VALUES ('acc-1', 'dev@example.com', 'https://opencode.ai/zen/go/v1', 'oc-access-1234', 'oc-refresh', NULL, 1, 2)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO account_state VALUES (1, 'acc-1')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO credential VALUES ('cred-1', 'zen-go', 'Zen Go Key', '{\"apiKey\":\"sk-oc2-cred-9876\"}', NULL, NULL, 1, 1, 2)",
            [],
        )
        .unwrap();
        drop(conn);

        let (detected, summary) = OpencodeProvider.detect_live_summary(&home);
        assert!(detected, "expected DB detection: {summary}");
        assert!(summary.contains("OpenCode 2.x DB"));
        assert!(summary.contains("dev@example.com"));
        assert!(summary.contains("1 credentials"));

        let (captured, hint) = OpencodeProvider.capture_live(&home).unwrap();
        assert_eq!(captured.api_key.as_deref(), Some("sk-oc2-cred-9876"));
        assert_eq!(
            captured.base_url.as_deref(),
            Some("https://opencode.ai/zen/go/v1")
        );
        assert_eq!(
            captured.provider_options.get("opencodeDbSource").map(String::as_str),
            Some("opencode.db")
        );
        assert_eq!(
            captured
                .provider_options
                .get("opencodeAccountEmail")
                .map(String::as_str),
            Some("dev@example.com")
        );
        assert!(
            captured
                .provider_options
                .values()
                .all(|v| !v.contains("oc-access-1234") && !v.contains("sk-oc2-cred-9876")),
            "secrets must never leak into provider_options"
        );
        let acct_snap = captured
            .files
            .get(DB_ACCOUNT_SNAPSHOT_KEY)
            .expect("opencode-db-account.json snapshot must be captured");
        let acct_val: Value = serde_json::from_str(acct_snap).unwrap();
        assert_eq!(acct_val["accessToken"], "oc-access-1234");
        assert!(hint.contains("dev@example.com"));
        let chk = OpencodeProvider.check_payload(&captured);
        assert!(chk.ok, "check should pass for imported 2.x DB payload: {chk:?}");

        // 3. Metadata-only provider_options (opencodeDbSource / opencodeAccountEmail) must NOT
        // create a synthetic `provider` entry in opencode.json.
        let mut meta_only_opts = HashMap::new();
        meta_only_opts.insert("opencodeDbSource".to_string(), "opencode.db".to_string());
        meta_only_opts.insert(
            "opencodeAccountEmail".to_string(),
            "dev@example.com".to_string(),
        );
        let meta_only_payload = SecretPayload {
            files: HashMap::from([(DB_ACCOUNT_SNAPSHOT_KEY.to_string(), acct_snap.clone())]),
            provider_options: meta_only_opts,
            ..Default::default()
        };
        let meta_chk = OpencodeProvider.check_payload(&meta_only_payload);
        assert!(meta_chk.ok, "DB-only payload without apiKey should pass check_payload: {meta_chk:?}");
        assert_eq!(meta_chk.details.get("authType").map(String::as_str), Some("OpenCode 2.x DB"));
        let merged = merge_config_value(None, &meta_only_payload).unwrap();
        assert!(
            merged.get("provider").is_none(),
            "metadata-only DB payload must not create synthetic provider entry: {merged}"
        );
        let apply_home = tmp.path().join("apply-meta-only");
        fs::create_dir_all(&apply_home).unwrap();
        let touched = OpencodeProvider
            .apply_to_default(&apply_home, &meta_only_payload)
            .unwrap();
        assert!(touched.is_empty(), "metadata-only apply_to_default must not write opencode.json");
        assert!(!apply_home.join(".config/opencode/opencode.json").exists());

        // 4. Support plural `"providers"` on read alongside singular `"provider"`.
        let plural_home = tmp.path().join("plural-home");
        write_jsonc(
            &plural_home,
            r#"{
                "providers": {
                    "custom": {
                        "options": {
                            "baseURL": "https://plural.example.test/v1",
                            "apiKey": "sk-plural-5678"
                        }
                    }
                }
            }"#,
        );
        let (p_det, p_sum) = OpencodeProvider.detect_live_summary(&plural_home);
        assert!(p_det && p_sum.contains("1 providers"), "plural summary: {p_sum}");
        let (p_cap, _) = OpencodeProvider.capture_live(&plural_home).unwrap();
        assert_eq!(p_cap.api_key.as_deref(), Some("sk-plural-5678"));
        assert_eq!(
            p_cap.base_url.as_deref(),
            Some("https://plural.example.test/v1")
        );
    }
}
