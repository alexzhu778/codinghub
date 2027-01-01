//! `codinghub-auth` implementation: RustCrypto `scrypt` 0.11 password hashing
//! (Node-compatible `N=16384, r=8, p=1, dkLen=64`), pairing tokens, systemd
//! unit path resolution with `writeBlocked` protection, and 0600 atomic stores.
//! Mirrors `scripts/auth-cli.mjs` + `initializer/src/auth.mjs`.

use crate::util;
use scrypt::{Params, scrypt};
use serde_json::{Map, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use subtle::ConstantTimeEq;

/// Default username created on first use.
pub const DEFAULT_USERNAME: &str = "admin";
/// Initial default password (matches the JS engine).
pub const DEFAULT_INITIAL_PASSWORD: &str = "111111";
/// Pairing token lifetime (10 minutes).
pub const PAIRING_TOKEN_TTL_MS: i64 = 10 * 60_000;
/// Pairing token alphabet (no 0/O/1/I).
pub const TOKEN_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

// ---------------------------------------------------------------------------
// scrypt (RustCrypto `scrypt` 0.11) with Node parameters N=16384, r=8, p=1
// ---------------------------------------------------------------------------

/// scrypt key derivation with the Node/engine parameters
/// `N=16384 (log_n=14), r=8, p=1, dkLen=64`. Note the salt is fed as-is: the
/// JS engine passes the 32-char hex *string* (ASCII bytes) as the salt.
pub fn scrypt_derive(password: &[u8], salt: &[u8]) -> Vec<u8> {
    let params = Params::new(14, 8, 1, 64).expect("valid scrypt params");
    let mut out = vec![0u8; 64];
    scrypt(password, salt, &params, &mut out).expect("scrypt derive succeeds");
    out
}

/// Hashes a password into the stored `scrypt$<32-hex-salt>$<128-hex>` form.
pub fn hash_password(password: &str) -> String {
    let mut salt_bytes = [0u8; 16];
    util::random_bytes(&mut salt_bytes);
    let salt = util::hex_encode(&salt_bytes);
    let derived = scrypt_derive(password.as_bytes(), salt.as_bytes());
    format!("scrypt${salt}${}", util::hex_encode(&derived))
}

/// Constant-time verification of a password against a stored hash.
pub fn verify_password(password: &str, stored: &str) -> bool {
    let Some(rest) = stored.strip_prefix("scrypt$") else { return false };
    let parts: Vec<&str> = rest.split('$').collect();
    if parts.len() != 2 {
        return false;
    }
    let (salt, expected_hex) = (parts[0], parts[1]);
    let Some(expected) = util::hex_decode(expected_hex) else { return false };
    let derived = scrypt_derive(password.as_bytes(), salt.as_bytes());
    derived.len() == expected.len() && derived.ct_eq(&expected).into()
}

/// SHA-256 of a UTF-8 string, lowercase hex.
pub fn sha256_hex(text: &str) -> String {
    use sha2::Digest;
    let digest = Sha256::digest(text.as_bytes());
    util::hex_encode(&digest)
}

/// Normalizes a pairing token: trim, uppercase, strip non `[A-Z0-9]`.
pub fn normalize_pairing_token(raw: &str) -> String {
    raw.trim().to_uppercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

// ---------------------------------------------------------------------------
// Store paths: --store > env > systemd user unit > defaults (+ writeBlocked)
// ---------------------------------------------------------------------------

/// Resolved auth/devices store paths with provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthStore {
    pub auth_path: PathBuf,
    pub devices_path: PathBuf,
    pub auth_source: String,
    pub devices_source: String,
    pub incomplete: bool,
    pub unit_mentions: bool,
    pub parse_error: bool,
    pub write_blocked: bool,
}

fn expand_systemd_home(value: &str, home: &Path) -> String {
    let home_str = home.to_string_lossy();
    let mut out = String::with_capacity(value.len());
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%' && i + 1 < chars.len() && chars[i + 1] == '%' {
            out.push('%');
            i += 2;
        } else if chars[i] == '%' && i + 1 < chars.len() && chars[i + 1] == 'h' {
            out.push_str(&home_str);
            i += 2;
        } else if chars[i..].starts_with(&['$', '{', 'H', 'O', 'M', 'E', '}']) {
            out.push_str(&home_str);
            i += 7;
        } else if chars[i] == '$'
            && chars.get(i + 1..i + 5) == Some(&['H', 'O', 'M', 'E'][..])
            && chars.get(i + 5).is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == '_'))
        {
            out.push_str(&home_str);
            i += 5;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Tokenizes a systemd `Environment=` right-hand side; reports unclosed quotes.
fn tokenize_environment(rhs: &str) -> (Vec<String>, bool) {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut has_current = false;
    let mut quote: Option<char> = None;
    let mut chars = rhs.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
                has_current = true;
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                    has_current = true;
                } else if ch == '\\' {
                    match chars.next() {
                        Some('n') => current.push('\n'),
                        Some('t') => current.push('\t'),
                        Some('r') => current.push('\r'),
                        Some(other) => current.push(other),
                        None => current.push('\\'),
                    }
                    has_current = true;
                } else {
                    current.push(ch);
                    has_current = true;
                }
            }
            _ => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    has_current = true;
                } else if ch == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                    has_current = true;
                } else if ch.is_whitespace() {
                    if has_current {
                        tokens.push(std::mem::take(&mut current));
                        has_current = false;
                    }
                } else {
                    current.push(ch);
                    has_current = true;
                }
            }
        }
    }
    if quote.is_some() {
        return (Vec::new(), true);
    }
    if has_current {
        tokens.push(current);
    }
    (tokens, false)
}

fn is_assignment_token(token: &str) -> bool {
    match token.find('=') {
        Some(eq) => eq > 0 && token[..eq].chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && token[..eq].chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_'),
        None => false,
    }
}

/// Parses one unit text into the two auth env keys, accumulating into `acc`.
fn parse_unit_text(text: &str, home: &Path, acc: &mut HashMap<String, String>) -> bool {
    let mut parse_error = false;
    // Join continuation lines (odd trailing backslashes), skipping comments.
    let mut logical: Vec<String> = Vec::new();
    let mut buffer: Option<String> = None;
    for phys in text.lines() {
        if let Some(buf) = &mut buffer {
            if phys.trim_start().starts_with('#') || phys.trim_start().starts_with(';') {
                continue;
            }
            buf.push_str(phys);
        } else {
            buffer = Some(phys.to_string());
        }
        let current = buffer.clone().unwrap_or_default();
        let trailing = current.chars().rev().take_while(|c| *c == '\\').count();
        if trailing % 2 == 1 {
            let mut next = current[..current.len() - 1].to_string();
            next.push(' ');
            buffer = Some(next);
            continue;
        }
        logical.push(current);
        buffer = None;
    }
    if let Some(buf) = buffer {
        logical.push(buf);
    }

    for line in &logical {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let Some(eqpos) = trimmed.find('=') else { continue };
        if trimmed[..eqpos].trim() != "Environment" {
            continue;
        }
        let rhs = &trimmed[eqpos + 1..];
        if rhs.trim().is_empty() {
            acc.remove("CODINGHUB_AUTH_FILE");
            acc.remove("CODINGHUB_DEVICES_FILE");
            continue;
        }
        let (raw_tokens, unclosed) = tokenize_environment(rhs);
        if unclosed {
            parse_error = true;
            continue;
        }
        if raw_tokens.is_empty() || (raw_tokens.len() == 1 && raw_tokens[0].is_empty()) {
            acc.remove("CODINGHUB_AUTH_FILE");
            acc.remove("CODINGHUB_DEVICES_FILE");
            continue;
        }
        // Re-split tokens glued with whitespace before known keys, then
        // re-join spaced `KEY = VAL` triples.
        let mut split_tokens: Vec<String> = Vec::new();
        for token in &raw_tokens {
            let mut cur = token.clone();
            loop {
                let mut cut: Option<usize> = None;
                for key in ["CODINGHUB_AUTH_FILE=", "CODINGHUB_DEVICES_FILE="] {
                    if let Some(pos) = cur.find(&format!(" {key}")) {
                        cut = Some(pos);
                        break;
                    }
                }
                match cut {
                    Some(pos) => {
                        split_tokens.push(cur[..pos].to_string());
                        cur = cur[pos + 1..].to_string();
                    }
                    None => break,
                }
            }
            split_tokens.push(cur);
        }
        let mut merged: Vec<String> = Vec::new();
        let mut idx = 0;
        while idx < split_tokens.len() {
            let token = &split_tokens[idx];
            if (token == "CODINGHUB_AUTH_FILE" || token == "CODINGHUB_DEVICES_FILE")
                && idx + 1 < split_tokens.len()
                && split_tokens[idx + 1].starts_with('=')
            {
                let next = &split_tokens[idx + 1];
                if next.len() > 1 {
                    merged.push(format!("{token}{next}"));
                    idx += 2;
                    continue;
                }
                if idx + 2 < split_tokens.len() && !is_assignment_token(&split_tokens[idx + 2]) {
                    merged.push(format!("{token}={}", split_tokens[idx + 2]));
                    idx += 3;
                    continue;
                }
            }
            if (token == "CODINGHUB_AUTH_FILE=" || token == "CODINGHUB_DEVICES_FILE=")
                && idx + 1 < split_tokens.len()
                && !is_assignment_token(&split_tokens[idx + 1])
            {
                merged.push(format!("{token}{}", split_tokens[idx + 1]));
                idx += 2;
                continue;
            }
            merged.push(token.clone());
            idx += 1;
        }
        for token in merged {
            let Some(eq) = token.find('=') else { continue };
            if eq == 0 {
                continue;
            }
            let key = token[..eq].trim();
            if key != "CODINGHUB_AUTH_FILE" && key != "CODINGHUB_DEVICES_FILE" {
                continue;
            }
            let value = expand_systemd_home(&token[eq + 1..], home);
            if value.is_empty() {
                acc.remove(key);
            } else {
                acc.insert(key.to_string(), value);
            }
        }
    }
    parse_error
}

struct UnitInfo {
    envs: HashMap<String, String>,
    mentions: bool,
    parse_error: bool,
}

fn read_unit_info(home: &Path) -> UnitInfo {
    let base = home.join(".config/systemd/user");
    let mut files: Vec<PathBuf> = Vec::new();
    let main = base.join("codinghub.service");
    if main.exists() {
        files.push(main);
    }
    let drop_in = base.join("codinghub.service.d");
    if let Ok(entries) = std::fs::read_dir(&drop_in) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".conf"))
            .collect();
        names.sort();
        for name in names {
            files.push(drop_in.join(name));
        }
    }
    let mut acc: HashMap<String, String> = HashMap::new();
    let mut mentions = false;
    let mut parse_error = false;
    for file in files {
        let Ok(content) = std::fs::read_to_string(&file) else { continue };
        if !mentions {
            for raw in content.lines() {
                let t = raw.trim();
                if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
                    continue;
                }
                if t.contains("CODINGHUB_AUTH_FILE") || t.contains("CODINGHUB_DEVICES_FILE") {
                    mentions = true;
                    break;
                }
            }
        }
        if parse_unit_text(&content, home, &mut acc) {
            parse_error = true;
        }
    }
    UnitInfo { envs: acc, mentions, parse_error }
}

/// Resolves the final store paths. `store_name` is the validated `--store`
/// value (`web`/`default`) when present.
pub fn resolve_store(env: &HashMap<String, String>, home: &Path, store_name: Option<&str>) -> AuthStore {
    let default_auth = home.join(".config/codinghub/auth.json");
    let default_devices = home.join(".config/codinghub/devices.json");
    if store_name == Some("web") {
        return AuthStore {
            auth_path: home.join(".config/codinghub/web/auth.json"),
            devices_path: home.join(".config/codinghub/web/devices.json"),
            auth_source: "store".to_string(),
            devices_source: "store".to_string(),
            incomplete: false,
            unit_mentions: false,
            parse_error: false,
            write_blocked: false,
        };
    }
    if store_name == Some("default") {
        return AuthStore {
            auth_path: default_auth,
            devices_path: default_devices,
            auth_source: "store".to_string(),
            devices_source: "store".to_string(),
            incomplete: false,
            unit_mentions: false,
            parse_error: false,
            write_blocked: false,
        };
    }
    let unit = read_unit_info(home);
    let pick = |key: &str, fallback: &PathBuf| -> (PathBuf, String) {
        if let Some(v) = util::env_nonempty(env, key) {
            return (PathBuf::from(v), "env".to_string());
        }
        if let Some(v) = unit.envs.get(key)
            && !v.is_empty() {
                return (PathBuf::from(v), "unit".to_string());
            }
        (fallback.clone(), "default".to_string())
    };
    let (auth_path, auth_source) = pick("CODINGHUB_AUTH_FILE", &default_auth);
    let (devices_path, devices_source) = pick("CODINGHUB_DEVICES_FILE", &default_devices);
    let configured = usize::from(auth_source != "default") + usize::from(devices_source != "default");
    let paired_env = auth_source == "env" && devices_source == "env";
    let unit_partial = !paired_env
        && ((unit.mentions && (auth_source == "default" || devices_source == "default")) || unit.parse_error);
    AuthStore {
        auth_path,
        devices_path,
        auth_source,
        devices_source,
        incomplete: configured == 1,
        unit_mentions: unit.mentions,
        parse_error: unit.parse_error,
        write_blocked: unit_partial,
    }
}

/// Ovis devices path (read-only reporting in `status`).
pub fn ovis_devices_path(env: &HashMap<String, String>, home: &Path) -> PathBuf {
    match util::env_nonempty(env, "OVIS_DEVICES_FILE") {
        Some(v) => PathBuf::from(v),
        None => home.join(".config/ovis/devices.json"),
    }
}

// ---------------------------------------------------------------------------
// auth.json / devices.json state handling
// ---------------------------------------------------------------------------

fn obj_get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key)
}

fn write_json_0600(path: &Path, value: &Value) -> Result<(), String> {
    let body = format!("{}\n", serde_json::to_string_pretty(value).map_err(|e| e.to_string())?);
    util::write_atomic_0600(path, &body, true).map_err(|e| e.to_string())
}

fn read_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn js_number_f64(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() { 0.0 } else { t.parse::<f64>().unwrap_or(f64::NAN) }
        }
        Value::Bool(b) => if *b { 1.0 } else { 0.0 },
        _ => 0.0,
    }
}

/// Ensures a valid auth state exists (creating/repairing with exact JS
/// `initializer/src/auth.mjs:152-168` preservation rules so odd field types
/// never wipe the password hash or rotate the session secret — `C1414` #2).
pub fn ensure_auth_state(auth_path: &Path) -> Result<Value, String> {
    if auth_path.exists()
        && let Some(parsed) = read_json(auth_path) {
            let valid = parsed.get("passwordHash").is_some_and(Value::is_string)
                && parsed.get("username").is_some_and(js_truthy);
            if valid {
                let mut state = parsed;
                let mut dirty = false;
                if !state.get("sessionSecret").is_some_and(js_truthy) {
                    if let Some(map) = state.as_object_mut() {
                        map.insert("sessionSecret".to_string(), Value::String(util::random_hex(32)));
                    }
                    dirty = true;
                }
                let expired = match state.get("pendingToken") {
                    Some(Value::Object(_)) | Some(Value::Array(_)) => {
                        let exp = state
                            .pointer("/pendingToken/expiresAtMs")
                            .map(js_number_f64)
                            .unwrap_or(0.0);
                        (util::now_ms() as f64) >= exp
                    }
                    _ => false,
                };
                if expired {
                    if let Some(map) = state.as_object_mut() {
                        map.insert("pendingToken".to_string(), Value::Null);
                    }
                    dirty = true;
                }
                if dirty {
                    save_auth_state(auth_path, &mut state)?;
                }
                return Ok(state);
            }
        }
    let mut initial = Map::new();
    initial.insert("version".to_string(), Value::from(1));
    initial.insert("username".to_string(), Value::String(DEFAULT_USERNAME.to_string()));
    initial.insert("passwordHash".to_string(), Value::String(hash_password(DEFAULT_INITIAL_PASSWORD)));
    initial.insert("isDefaultPassword".to_string(), Value::Bool(true));
    initial.insert("firstDeviceClaimed".to_string(), Value::Bool(false));
    initial.insert("sessionSecret".to_string(), Value::String(util::random_hex(32)));
    initial.insert("pendingToken".to_string(), Value::Null);
    let now = util::now_iso();
    initial.insert("createdAt".to_string(), Value::String(now.clone()));
    initial.insert("updatedAt".to_string(), Value::String(now));
    let state = Value::Object(initial);
    write_json_0600(auth_path, &state)?;
    Ok(state)
}

/// Persists `state` (refreshing `updatedAt`) to `auth_path`.
pub fn save_auth_state(auth_path: &Path, state: &mut Value) -> Result<(), String> {
    if let Some(map) = state.as_object_mut() {
        map.insert("updatedAt".to_string(), Value::String(util::now_iso()));
    }
    write_json_0600(auth_path, state)
}

/// Pairing-token status snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenStatus {
    pub open: bool,
    pub expires_at: Option<String>,
    pub remaining_seconds: i64,
    pub created_by: Option<String>,
}

/// Generates a fresh 10-minute pairing token; only its SHA-256 hash is kept.
pub fn generate_pairing_token(auth_path: &Path) -> Result<(String, String), String> {
    let mut state = ensure_auth_state(auth_path)?;
    let mut raw_bytes = [0u8; 16];
    util::random_bytes(&mut raw_bytes);
    let mut raw = String::with_capacity(16);
    for b in raw_bytes {
        raw.push(TOKEN_ALPHABET[(b % 32) as usize] as char);
    }
    let formatted = format!("{}-{}-{}-{}", &raw[0..4], &raw[4..8], &raw[8..12], &raw[12..16]);
    let now = util::now_ms();
    let expires_ms = now + PAIRING_TOKEN_TTL_MS;
    let mut pending = Map::new();
    pending.insert("tokenHash".to_string(), Value::String(sha256_hex(&raw)));
    pending.insert("createdAt".to_string(), Value::String(util::now_iso()));
    pending.insert("expiresAt".to_string(), Value::String(rfc3339_from_ms(expires_ms)));
    pending.insert("expiresAtMs".to_string(), Value::from(expires_ms));
    pending.insert("createdBy".to_string(), Value::String("ssh".to_string()));
    if let Some(map) = state.as_object_mut() {
        map.insert("pendingToken".to_string(), Value::Object(pending));
    }
    let expires_at = rfc3339_from_ms(expires_ms);
    save_auth_state(auth_path, &mut state)?;
    Ok((formatted, expires_at))
}

fn rfc3339_from_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(util::now_iso)
}

/// Closes the pairing window; returns whether one was open.
pub fn close_pairing_token(auth_path: &Path) -> Result<bool, String> {
    let mut state = ensure_auth_state(auth_path)?;
    let was_open = !matches!(state.get("pendingToken"), None | Some(Value::Null));
    if let Some(map) = state.as_object_mut() {
        map.insert("pendingToken".to_string(), Value::Null);
    }
    save_auth_state(auth_path, &mut state)?;
    Ok(was_open)
}

/// Current pairing-token status (expired windows are cleaned up).
pub fn pairing_token_status(auth_path: &Path) -> Result<TokenStatus, String> {
    let mut state = ensure_auth_state(auth_path)?;
    let pending = state.get("pendingToken").cloned().unwrap_or(Value::Null);
    if pending.is_null() || !pending.is_object() {
        return Ok(TokenStatus { open: false, expires_at: None, remaining_seconds: 0, created_by: None });
    }
    let expires_ms = pending.get("expiresAtMs").and_then(Value::as_i64).unwrap_or(0);
    let remaining_ms = expires_ms - util::now_ms();
    if remaining_ms <= 0 {
        if let Some(map) = state.as_object_mut() {
            map.insert("pendingToken".to_string(), Value::Null);
        }
        save_auth_state(auth_path, &mut state)?;
        return Ok(TokenStatus { open: false, expires_at: None, remaining_seconds: 0, created_by: None });
    }
    Ok(TokenStatus {
        open: true,
        expires_at: pending.get("expiresAt").and_then(Value::as_str).map(str::to_string),
        remaining_seconds: (remaining_ms + 999) / 1000,
        created_by: pending.get("createdBy").and_then(Value::as_str).map(str::to_string).or_else(|| Some("ssh".to_string())),
    })
}

/// Reads the devices store, filtering invalid rows like the JS engine.
pub fn read_devices(devices_path: &Path) -> Value {
    let empty = || {
        let mut map = Map::new();
        map.insert("version".to_string(), Value::from(1));
        map.insert("devices".to_string(), Value::Array(Vec::new()));
        map.insert("revoked".to_string(), Value::Array(Vec::new()));
        Value::Object(map)
    };
    let Some(parsed) = read_json(devices_path) else { return empty() };
    let devices = parsed.get("devices").and_then(Value::as_array).map(|arr| {
        arr.iter().filter(|d| obj_get(d, "token_hash").is_some_and(js_truthy)).cloned().collect::<Vec<_>>()
    }).unwrap_or_default();
    let revoked = parsed.get("revoked").and_then(Value::as_array).map(|arr| {
        arr.iter().filter(|r| obj_get(r, "token_hash").is_some_and(js_truthy) || obj_get(r, "id").is_some_and(js_truthy)).cloned().collect::<Vec<_>>()
    }).unwrap_or_default();
    let mut map = Map::new();
    map.insert("version".to_string(), Value::from(1));
    map.insert("devices".to_string(), Value::Array(devices));
    map.insert("revoked".to_string(), Value::Array(revoked));
    Value::Object(map)
}

fn write_devices(devices_path: &Path, devices: &[Value], revoked: &[Value]) -> Result<(), String> {
    let mut map = Map::new();
    map.insert("version".to_string(), Value::from(1));
    map.insert("devices".to_string(), Value::Array(devices.to_vec()));
    let keep_from = revoked.len().saturating_sub(200);
    map.insert("revoked".to_string(), Value::Array(revoked[keep_from..].to_vec()));
    write_json_0600(devices_path, &Value::Object(map))
}

/// Safe (hash-free) device listing for `status`.
pub fn list_safe_devices(devices_path: &Path) -> Vec<Value> {
    let store = read_devices(devices_path);
    store.get("devices").and_then(Value::as_array).map(|arr| {
        arr.iter().map(|d| {
            let get = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let label = {
                let l = get("label");
                if l.is_empty() { "Device".to_string() } else { l }
            };
            let role = {
                let r = get("role");
                if r.is_empty() { "drive".to_string() } else { r }
            };
            let source = {
                let s = get("source");
                if s.is_empty() { "codinghub".to_string() } else { s }
            };
            serde_json::json!({
                "id": get("id"),
                "label": label,
                "role": role,
                "source": source,
                "created_at": d.get("created_at").cloned().unwrap_or(Value::Null),
                "last_seen_at": d.get("last_seen_at").cloned().unwrap_or(Value::Null),
            })
        }).collect()
    }).unwrap_or_default()
}

/// Revokes every whitelisted device (SSH password reset path).
pub fn revoke_all_devices(devices_path: &Path) -> Result<Vec<String>, String> {
    let store = read_devices(devices_path);
    let devices = store.get("devices").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut revoked = store.get("revoked").and_then(Value::as_array).cloned().unwrap_or_default();
    let now = util::now_iso();
    let mut ids = Vec::new();
    for device in &devices {
        ids.push(device.get("id").and_then(Value::as_str).unwrap_or_default().to_string());
        revoked.push(serde_json::json!({
            "id": device.get("id").cloned().unwrap_or(Value::Null),
            "token_hash": device.get("token_hash").cloned().unwrap_or(Value::Null),
            "revoked_at": now,
        }));
    }
    if !ids.is_empty() {
        write_devices(devices_path, &[], &revoked)?;
    }
    Ok(ids)
}

/// Direct password reset (length 6..128, rotates `sessionSecret`, clears
/// `pendingToken`, revokes all devices). Returns the username on success.
pub fn reset_password_direct(new_password: &str, auth_path: &Path, devices_path: &Path) -> Result<String, String> {
    // JS `next.length` counts UTF-16 code units (auth.mjs 6..128; C1414
    // #11) — a surrogate-pair character counts as 2, not 1.
    let len = new_password.encode_utf16().count();
    if !(6..=128).contains(&len) {
        return Err("新密码长度需在 6 到 128 位之间".to_string());
    }
    let mut state = ensure_auth_state(auth_path)?;
    let username = state.get("username").and_then(Value::as_str).unwrap_or(DEFAULT_USERNAME).to_string();
    if let Some(map) = state.as_object_mut() {
        map.insert("passwordHash".to_string(), Value::String(hash_password(new_password)));
        map.insert("isDefaultPassword".to_string(), Value::Bool(new_password == DEFAULT_INITIAL_PASSWORD));
        map.insert("sessionSecret".to_string(), Value::String(util::random_hex(32)));
        map.insert("pendingToken".to_string(), Value::Null);
    }
    save_auth_state(auth_path, &mut state)?;
    revoke_all_devices(devices_path)?;
    Ok(username)
}

// ---------------------------------------------------------------------------
// CLI front-end (`codinghub-auth` / `codinghub auth`)
// ---------------------------------------------------------------------------

const USAGE: &str = "用法：codinghub-auth [--store <name>] <命令>\n\n命令：\n  token                   生成一次性配对 Token（10 分钟有效，使用一次后自动销毁并关闭通道）\n  close-token             立即关闭当前一次性配对 Token 通道\n  status                  查看账号、默认密码提醒、配对窗口状态与白名单设备列表\n  passwd [--password <p>] 重置账号密码（非明文 scrypt 哈希存储）\n\n操作对象：\n  四个子命令（token / close-token / passwd / status）均会打印「操作对象：<auth.json 实际路径>」。\n\n路径解析优先级（由高到低，逐变量生效）：\n  1. 显式 --store：--store web 操作 ~/.config/codinghub/web/auth.json 与 devices.json；\n     --store default 操作默认库 ~/.config/codinghub/auth.json 与 devices.json\n  2. 环境变量 CODINGHUB_AUTH_FILE / CODINGHUB_DEVICES_FILE\n  3. systemd user unit：$HOME/.config/systemd/user/codinghub.service 及其\n     codinghub.service.d/*.conf（按字典序加载，后者覆盖前者；空 Environment= 重置）\n     中的 Environment= CODINGHUB_AUTH_FILE / CODINGHUB_DEVICES_FILE\n     （支持 %h 展开为当前 HOME、单/双引号包裹、同一行多个 KEY=VAL 以及转义/空白；\n     本工具仅读取 unit 文件，不调用 systemctl，也不写死 web/ 路径——完全以\n     unit 文件实际配置为准，未配置时退回默认路径）\n  4. 默认路径：~/.config/codinghub/auth.json 与 ~/.config/codinghub/devices.json\n\n  仅配置 CODINGHUB_AUTH_FILE / CODINGHUB_DEVICES_FILE 其中之一时，另一个回落\n  默认路径，并打印「配置不完整」提示。\n  --store 可写在子命令前或后（如 status --store web）；不带 --store 时按上述\n  环境变量、systemd unit 与默认路径的优先级执行。\n";

/// Runs the auth CLI with arguments after the program/`auth` token.
/// Returns the process exit code.
pub fn run_auth_cli(args: &[String], env: &HashMap<String, String>) -> i32 {
    let home = util::home_dir(env);
    let mut rest: Vec<String> = Vec::new();
    let mut store_name: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--store" {
            match args.get(i + 1) {
                Some(v) if !v.starts_with("--") => {
                    store_name = Some(v.clone());
                    i += 1;
                }
                _ => {
                    eprintln!("✗ --store 缺少参数（应为 web 或 default）");
                    return 2;
                }
            }
        } else if let Some(v) = arg.strip_prefix("--store=") {
            if v.is_empty() {
                eprintln!("✗ --store 缺少参数（应为 web 或 default）");
                return 2;
            }
            store_name = Some(v.to_string());
        } else {
            rest.push(arg.clone());
        }
        i += 1;
    }
    if let Some(store) = &store_name
        && store != "web" && store != "default" {
            eprintln!("✗ 未知 --store 值：{store}（仅支持 web 或 default）");
            return 2;
        }
    let resolved = resolve_store(env, &home, store_name.as_deref());
    let cmd = rest.first().cloned().unwrap_or_else(|| "status".to_string());
    let read_only = matches!(cmd.as_str(), "status" | "-h" | "--help" | "help");

    let announce = |resolved: &AuthStore| {
        println!("操作对象：{}", resolved.auth_path.display());
        if resolved.incomplete {
            let (present, missing, fallback) = if resolved.auth_source == "default" {
                ("CODINGHUB_DEVICES_FILE", "CODINGHUB_AUTH_FILE", &resolved.auth_path)
            } else {
                ("CODINGHUB_AUTH_FILE", "CODINGHUB_DEVICES_FILE", &resolved.devices_path)
            };
            eprintln!("⚠ 配置不完整：仅配置了 {present}，未配置 {missing}，{missing} 已回落默认路径：{}", fallback.display());
        } else if resolved.write_blocked {
            eprintln!("⚠ 配置不完整：systemd unit 中出现了 CODINGHUB_AUTH_FILE / CODINGHUB_DEVICES_FILE，但未能解析出完整一对，已回落默认路径（写操作将被拒绝，请使用 --store web 或 --store default）");
        }
    };

    if !read_only && resolved.write_blocked {
        eprintln!("✗ 拒绝执行写操作（{cmd}）：systemd unit 中出现了 CODINGHUB_AUTH_FILE / CODINGHUB_DEVICES_FILE 但未解析出完整一对，为避免误改默认库已中止。请显式指定 --store web 或 --store default，或修正 unit 配置。");
        return 2;
    }

    if read_only && cmd != "status" {
        print!("{USAGE}");
        return 0;
    }

    match cmd.as_str() {
        "token" => {
            announce(&resolved);
            match generate_pairing_token(&resolved.auth_path) {
                Ok((token, expires_at)) => {
                    println!("✓ 已开启 10 分钟一次性白名单配对通道（使用一次或过期后立即自动关闭）：");
                    println!();
                    println!("    {token}");
                    println!();
                    println!("  有效期至：{expires_at}");
                    println!("  步骤：在浏览器先输入账号（默认 admin）与密码，再粘贴上方 Token 完成认证即可永久入白名单。");
                    0
                }
                Err(e) => {
                    eprintln!("✗ {e}");
                    1
                }
            }
        }
        "close-token" => {
            announce(&resolved);
            match close_pairing_token(&resolved.auth_path) {
                Ok(was_open) => {
                    if was_open {
                        println!("✓ 已立即关闭白名单配对通道（原未用 Token 已销毁）");
                    } else {
                        println!("✓ 当前配对通道已处于关闭状态");
                    }
                    0
                }
                Err(e) => {
                    eprintln!("✗ {e}");
                    1
                }
            }
        }
        "status" if resolved.write_blocked => {
            announce(&resolved);
            if resolved.parse_error {
                eprintln!("⚠ 配置解析失败：systemd unit 存在未闭合引号等语法错误，未读取或修改默认库；请显式指定 --store web 或 --store default，或修正 unit 配置。");
            } else if !resolved.incomplete {
                eprintln!("⚠ 配置不完整：systemd unit 未解析出完整鉴权路径对，未读取或修改默认库；请显式指定 --store web 或 --store default。");
            } else {
                eprintln!("⚠ 提示：配置读不明白，已跳过读库以防修改默认库；请显式指定 --store web 或 --store default。");
            }
            println!("凭据文件    ：{}", resolved.auth_path.display());
            println!("独立白名单  ：{}", resolved.devices_path.display());
            0
        }
        "status" => {
            announce(&resolved);
            let state = match ensure_auth_state(&resolved.auth_path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("✗ {e}");
                    return 1;
                }
            };
            let tok = pairing_token_status(&resolved.auth_path).unwrap_or(TokenStatus { open: false, expires_at: None, remaining_seconds: 0, created_by: None });
            let devices = list_safe_devices(&resolved.devices_path);
            let username = state.get("username").and_then(Value::as_str).unwrap_or(DEFAULT_USERNAME);
            let is_default = state.get("isDefaultPassword").and_then(Value::as_bool).unwrap_or(false);
            if is_default {
                println!("账号        ：{username}（⚠ 仍为初始默认密码，建议尽快修改）");
            } else {
                println!("账号        ：{username}");
            }
            if tok.open {
                println!("配对通道    ：开启中（剩余 {}s，来源 {}，到期 {}）", tok.remaining_seconds, tok.created_by.as_deref().unwrap_or("ssh"), tok.expires_at.as_deref().unwrap_or(""));
            } else {
                println!("配对通道    ：已关闭（需运行 codinghub-auth token 开启 10 分钟窗口）");
            }
            println!("白名单设备  ：{} 台", devices.len());
            for d in &devices {
                let get = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let last_seen = d.get("last_seen_at").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("—");
                println!("  - [{}] {} (id={}, role={}, last_seen={})", get("source"), get("label"), get("id"), get("role"), last_seen);
            }
            println!("凭据文件    ：{}", resolved.auth_path.display());
            println!("独立白名单  ：{}", resolved.devices_path.display());
            println!("Ovis 白名单 ：{}", ovis_devices_path(env, &home).display());
            0
        }
        "passwd" => {
            announce(&resolved);
            let mut next_pw: Option<String> = None;
            if let Some(idx) = rest.iter().position(|a| a == "--password") {
                next_pw = rest.get(idx + 1).cloned();
            }
            let password = match next_pw {
                Some(pw) if !pw.is_empty() => pw,
                _ => {
                    if !std::io::stdin().is_terminal() {
                        eprintln!("✗ 非交互终端请使用 --password <新密码>");
                        return 2;
                    }
                    print!("请输入新密码（6-128 位）：");
                    let _ = std::io::stdout().flush();
                    let mut line = String::new();
                    let _ = std::io::stdin().lock().read_line(&mut line);
                    line.trim_end_matches(['\r', '\n']).to_string()
                }
            };
            match reset_password_direct(&password, &resolved.auth_path, &resolved.devices_path) {
                Ok(username) => {
                    println!("✓ 账号 {username} 密码已更新（scrypt 哈希存储）");
                    0
                }
                Err(e) => {
                    eprintln!("✗ {e}");
                    2
                }
            }
        }
        other => {
            eprintln!("✗ 未知命令：{other}");
            print!("{USAGE}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrypt_matches_node_vector() {
        let derived = scrypt_derive(b"test-password-123", b"00112233445566778899aabbccddeeff");
        assert_eq!(
            util::hex_encode(&derived),
            "6ddc6f13f75066ab1acb8955a0ca641598c41d651038ac21cb29e639fb04192357f652ca51e7f1fb1fcc86bb9d5594d4127cbf0b4cbf8b9f3be344232a6137cd"
        );
    }

    #[test]
    fn hash_and_verify_roundtrip() {
        let stored = hash_password("correct horse battery");
        assert!(stored.starts_with("scrypt$"));
        assert_eq!(stored.split('$').count(), 3);
        assert!(verify_password("correct horse battery", &stored));
        assert!(!verify_password("wrong", &stored));
        assert!(!verify_password("correct horse battery", "not-a-hash"));
    }

    #[test]
    fn token_hash_and_format() {
        let dir = tempfile::tempdir().expect("tempdir");
        let auth_path = dir.path().join("auth.json");
        let (token, _expires) = generate_pairing_token(&auth_path).expect("generate");
        let raw = token.replace('-', "");
        assert_eq!(raw.len(), 16);
        assert!(raw.bytes().all(|b| TOKEN_ALPHABET.contains(&b)));
        assert_eq!(token.matches('-').count(), 3);
        let state = read_json(&auth_path).expect("state");
        let stored_hash = state.pointer("/pendingToken/tokenHash").and_then(Value::as_str).expect("hash");
        assert_eq!(stored_hash, sha256_hex(&raw));
        assert_eq!(normalize_pairing_token(&token), raw);
        let status = pairing_token_status(&auth_path).expect("status");
        assert!(status.open);
        assert!(status.remaining_seconds > 0);
    }

    #[test]
    fn atomic_write_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("sub/dir/auth.json");
        let mut state = ensure_auth_state(&nested).expect("ensure");
        let _ = &mut state;
        let file_mode = std::fs::metadata(&nested).expect("meta").permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600);
        let parent_mode = std::fs::metadata(nested.parent().expect("parent")).expect("meta").permissions().mode();
        assert_eq!(parent_mode & 0o777, 0o700);
    }

    #[test]
    fn passwd_rotates_secret_revokes_devices() {
        let dir = tempfile::tempdir().expect("tempdir");
        let auth_path = dir.path().join("auth.json");
        let devices_path = dir.path().join("devices.json");
        let mut state = ensure_auth_state(&auth_path).expect("ensure");
        generate_pairing_token(&auth_path).expect("token");
        let old_secret = state.get("sessionSecret").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(map) = state.as_object_mut() {
            map.insert("pendingToken".to_string(), Value::Null);
        }
        // seed one device and re-save state without a pending token
        let devices = vec![serde_json::json!({"id":"dev1","label":"L","role":"drive","source":"codinghub","token_hash":"abc","created_at":"x","last_seen_at":"y"})];
        write_devices(&devices_path, &devices, &[]).expect("write devices");
        let username = reset_password_direct("new-secret-9", &auth_path, &devices_path).expect("reset");
        assert_eq!(username, "admin");
        let after = read_json(&auth_path).expect("after");
        let new_secret = after.get("sessionSecret").and_then(Value::as_str).unwrap_or("");
        assert!(!new_secret.is_empty() && new_secret != old_secret);
        assert!(after.get("pendingToken").is_none_or(Value::is_null));
        assert!(verify_password("new-secret-9", after.get("passwordHash").and_then(Value::as_str).unwrap_or("")));
        let devices_after = read_devices(&devices_path);
        assert_eq!(devices_after.get("devices").and_then(Value::as_array).map(Vec::len), Some(0));
        assert_eq!(devices_after.get("revoked").and_then(Value::as_array).map(Vec::len), Some(1));
        // too-short password rejected without touching the file
        assert!(reset_password_direct("12345", &auth_path, &devices_path).is_err());
    }

    #[test]
    fn passwd_length_uses_utf16_code_units() {
        // JS `.length` parity (C1414 #11): "🔑" is ONE char but TWO UTF-16
        // code units, so three keys meet the 6 minimum and 65 keys exceed
        // the 128 maximum even though both look short in chars.
        let dir = tempfile::tempdir().expect("tempdir");
        let auth_path = dir.path().join("auth.json");
        let devices_path = dir.path().join("devices.json");
        let two_keys = "\u{1f511}".repeat(2);
        let three_keys = "\u{1f511}".repeat(3);
        let sixty_five_keys = "\u{1f511}".repeat(65);
        assert_eq!(two_keys.chars().count(), 2);
        assert_eq!(three_keys.encode_utf16().count(), 6);
        assert!(reset_password_direct(&two_keys, &auth_path, &devices_path).is_err());
        assert!(reset_password_direct(&sixty_five_keys, &auth_path, &devices_path).is_err());
        reset_password_direct(&three_keys, &auth_path, &devices_path)
            .expect("3 keys = 6 UTF-16 units");
        let after = read_json(&auth_path).expect("after");
        let stored = after.get("passwordHash").and_then(Value::as_str).unwrap_or("");
        assert!(verify_password(&three_keys, stored));
    }

    #[test]
    fn systemd_expansion_and_parse() {
        let home = Path::new("/home/tester");
        assert_eq!(expand_systemd_home("%h/.config/x", home), "/home/tester/.config/x");
        assert_eq!(expand_systemd_home("%%h", home), "%h");
        let text = "Environment=CODINGHUB_AUTH_FILE=%h/.config/codinghub/web/auth.json CODINGHUB_DEVICES_FILE=\"%h/.config/codinghub/web/devices.json\"\n";
        let mut acc = HashMap::new();
        assert!(!parse_unit_text(text, home, &mut acc));
        assert_eq!(acc.get("CODINGHUB_AUTH_FILE").map(String::as_str), Some("/home/tester/.config/codinghub/web/auth.json"));
        assert_eq!(acc.get("CODINGHUB_DEVICES_FILE").map(String::as_str), Some("/home/tester/.config/codinghub/web/devices.json"));
    }

    #[test]
    fn c1414_preserves_state_on_odd_types_and_drops_falsy_token_hash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let auth_path = dir.path().join("auth.json");
        let future_ms = (util::now_ms() + 600_000) as f64 + 0.5;
        let orig = serde_json::json!({
            "version": 1,
            "username": 123,
            "passwordHash": "scrypt$00112233445566778899aabbccddeeff$deadbeef",
            "sessionSecret": 456,
            "firstDeviceClaimed": true,
            "pendingToken": {
                "tokenHash": "abc",
                "expiresAtMs": format!("{future_ms}")
            }
        });
        std::fs::write(&auth_path, serde_json::to_string(&orig).unwrap()).expect("write auth");
        let ensured = ensure_auth_state(&auth_path).expect("ensure");
        assert_eq!(ensured["passwordHash"], orig["passwordHash"]);
        assert_eq!(ensured["sessionSecret"], orig["sessionSecret"]);
        assert_eq!(ensured["firstDeviceClaimed"], Value::Bool(true));
        assert!(ensured["pendingToken"].is_object(), "future string/float expiresAtMs must survive: {ensured}");

        let devices_path = dir.path().join("devices.json");
        std::fs::write(
            &devices_path,
            serde_json::json!({
                "version": 1,
                "devices": [
                    {"id": "ok", "token_hash": "hash1"},
                    {"id": "empty", "token_hash": ""},
                    {"id": "zero", "token_hash": 0},
                    {"id": "boolf", "token_hash": false}
                ],
                "revoked": [
                    {"id": "", "token_hash": ""},
                    {"id": "r-ok", "token_hash": "h2"}
                ]
            }).to_string(),
        ).expect("write devices");
        let loaded = read_devices(&devices_path);
        assert_eq!(loaded["devices"].as_array().unwrap().len(), 1);
        assert_eq!(loaded["devices"][0]["id"], "ok");
        assert_eq!(loaded["revoked"].as_array().unwrap().len(), 1);
        assert_eq!(loaded["revoked"][0]["id"], "r-ok");
    }
}
