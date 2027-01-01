use crate::guards::{decode_uri_component, is_native_ovis_app_request};
use crate::static_dist::RespBody;
use base64::Engine;
use bytes::Bytes;
use chrono::{SecondsFormat, Utc};
use codinghub_scaffold::allowlist::{allowed_roots, homedir};
use hmac::{Hmac, Mac};
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use scrypt::{Params, scrypt};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::net::TcpStream;
use tokio::sync::broadcast;

pub const DEFAULT_USERNAME: &str = "admin";
pub const DEFAULT_INITIAL_PASSWORD: &str = "111111";
const PAIRING_TOKEN_TTL_MS: i64 = 10 * 60_000;
const PW_STEP_TTL_SEC: u64 = 600;
const DEVICE_COOKIE_MAX_AGE: u64 = 365 * 86_400;
const LAST_SEEN_THROTTLE_MS: u128 = 60_000;
const LOGIN_FAIL_WIN: Duration = Duration::from_secs(300);
const ACTION_FAIL_WIN: Duration = Duration::from_secs(600);
const TOKEN_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const PORTAL_DEVICE_COOKIES: &[&str] = &["ch_device", "ch_ovis_device", "mc_device", "mc_ovis_device", "ovis_device", "ch_herdr_web_device", "mc_herdr_web_device", "herdr_web_device"];
const OVIS_TOKEN_COOKIES: &[&str] = &["ch_ovis_token", "mc_ovis_token", "ovis_token", "ch_herdr_web_token", "mc_herdr_web_token", "herdr_web_token"];

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub auth_file: PathBuf,
    pub devices_file: PathBuf,
    pub ovis_devices_file: PathBuf,
    pub ovis_env_file: PathBuf,
    pub ovis_token_env: Option<String>,
    pub ovis_url: String,
    pub panel_origin: String,
    pub auth_scope: String,
    pub auth_env: Option<String>,
    pub independent_store: bool,
    pub explicit_ovis_devices: bool,
    pub max_body_bytes: usize,
    pub listen_port: u16,
    pub pkg_version: String,
    pub web_only: bool,
    pub web_dist_active: bool,
    #[cfg(feature = "test-no-auth")] pub test_no_auth: bool,
}

fn env_get<'a>(env: &'a HashMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| env.get(*k).map(|s| s.trim()).filter(|s| !s.is_empty()))
}

impl AuthConfig {
    pub fn from_env(env: &HashMap<String, String>, listen_port: u16, panel_origin: String, web_dist_active: bool) -> Self {
        let home = env_get(env, &["HOME"]).map(PathBuf::from).unwrap_or_else(homedir);
        let cfg = home.join(".config/codinghub");
        // 187-D1: retain MULTI_CLI_* env fallbacks verbatim.
        Self {
            auth_file: env_get(env, &["CODINGHUB_AUTH_FILE", "MULTI_CLI_AUTH_FILE"]).map(PathBuf::from).unwrap_or_else(|| cfg.join("auth.json")),
            devices_file: env_get(env, &["CODINGHUB_DEVICES_FILE", "MULTI_CLI_DEVICES_FILE"]).map(PathBuf::from).unwrap_or_else(|| cfg.join("devices.json")),
            ovis_devices_file: env_get(env, &["OVIS_DEVICES_FILE"]).map(PathBuf::from).unwrap_or_else(|| home.join(".config/ovis/devices.json")),
            ovis_env_file: env_get(env, &["OVIS_ENV_FILE", "CODINGHUB_OVIS_ENV_FILE"]).map(PathBuf::from).unwrap_or_else(|| home.join(".config/ovis/env")),
            ovis_token_env: env_get(env, &["OVIS_TOKEN", "CODINGHUB_TOKEN", "MULTI_CLI_TOKEN"]).map(String::from),
            ovis_url: env_get(env, &["OVIS_URL"]).unwrap_or("http://127.0.0.1:7317").to_string(),
            panel_origin,
            auth_scope: env_get(env, &["CODINGHUB_PORTAL_AUTH_SCOPE", "CODINGHUB_AUTH_SCOPE"]).map(str::to_ascii_lowercase).unwrap_or_default(),
            auth_env: env_get(env, &["CODINGHUB_AUTH", "MULTI_CLI_AUTH"]).map(String::from),
            independent_store: env_get(env, &["CODINGHUB_AUTH_FILE", "CODINGHUB_DEVICES_FILE"]).is_some(),
            explicit_ovis_devices: env_get(env, &["OVIS_DEVICES_FILE"]).is_some(),
            max_body_bytes: env_get(env, &["CODINGHUB_MAX_BODY_BYTES"]).and_then(|s| s.parse().ok()).unwrap_or(1024 * 1024),
            listen_port,
            pkg_version: env!("CARGO_PKG_VERSION").to_string(),
            web_only: env.get("CODINGHUB_WEB_ONLY").is_some_and(|s| s == "1"),
            web_dist_active,
            #[cfg(feature = "test-no-auth")] test_no_auth: false,
        }
    }
    pub fn is_web_scope(&self) -> bool { self.auth_scope == "web" }
    pub fn pw_cookie_name(&self) -> &'static str { if self.is_web_scope() { "chw_pw_ok" } else { "ch_pw_ok" } }
}

#[derive(Debug, Clone)]
pub struct AuthResult {
    pub required: bool,
    pub authenticated: bool,
    pub via: Option<String>,
    pub role: String,
    pub device_id: Option<String>,
}

#[derive(Default)]
struct RateState {
    login_fails: HashMap<String, (u32, Instant)>,
    change_pw_fails: HashMap<String, (u32, Instant)>,
    token_fails: HashMap<String, (u32, Instant)>,
    last_seen: HashMap<String, Instant>,
}

pub struct AuthEngine {
    pub cfg: AuthConfig,
    store_lock: Mutex<()>,
    rate: Mutex<RateState>,
    device_revoked_tx: broadcast::Sender<String>,
}

fn rand_bytes(n: usize) -> Vec<u8> { let mut b = vec![0u8; n]; getrandom::fill(&mut b).expect("csprng"); b }
fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes { use std::fmt::Write; let _ = write!(&mut s, "{b:02x}"); }
    s
}
fn hex_decode(s: &str) -> Option<Vec<u8>> {
    s.len().is_multiple_of(2).then(|| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect())?
}
pub fn sha256_hex(s: &str) -> String { hex_encode(&Sha256::digest(s.as_bytes())) }
fn hmac_sha256_hex(secret: &str, msg: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac");
    mac.update(msg.as_bytes());
    hex_encode(&mac.finalize().into_bytes())
}
fn safe_eq(a: &str, b: &str) -> bool { !a.is_empty() && a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes())) }
fn scrypt_derive(password: &str, salt_ascii: &str) -> [u8; 64] {
    let mut out = [0u8; 64];
    scrypt(password.as_bytes(), salt_ascii.as_bytes(), &Params::new(14, 8, 1, 64).unwrap(), &mut out).unwrap();
    out
}
pub fn hash_password(password: &str) -> String {
    let salt = hex_encode(&rand_bytes(16));
    format!("scrypt${salt}${}", hex_encode(&scrypt_derive(password, &salt)))
}
pub fn verify_password_hash(password: &str, stored: &str) -> bool {
    let Some((salt, hex)) = stored.strip_prefix("scrypt$").and_then(|r| r.split_once('$')) else { return false };
    if hex.contains('$') { return false; }
    let Some(expected) = hex_decode(hex) else { return false };
    let derived = scrypt_derive(password, salt);
    derived.len() == expected.len() && bool::from(derived.ct_eq(&expected))
}
fn now_iso() -> String { Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true) }
fn now_ms() -> i64 { Utc::now().timestamp_millis() }

pub fn write_json_atomic_0600(path: &Path, obj: &Value) -> std::io::Result<()> {
    if let Some(p) = path.parent() && !p.exists() {
        fs::create_dir_all(p)?;
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_file_name(format!("{}.tmp-{}-{}-{}", path.file_name().and_then(|n| n.to_str()).unwrap_or("store"), std::process::id(), now_ms(), hex_encode(&rand_bytes(3))));
    let payload = format!("{}\n", serde_json::to_string_pretty(obj).map_err(std::io::Error::other)?);
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp)?;
        f.write_all(payload.as_bytes())?;
        f.sync_all()?;
        drop(f);
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, path)
    })();
    if res.is_err() { let _ = fs::remove_file(&tmp); }
    res
}

pub fn parse_cookies(headers: &HeaderMap) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for hv in headers.get_all(header::COOKIE) {
        if let Ok(raw) = hv.to_str() {
            for part in raw.split(';') {
                if let Some((k, v)) = part.split_once('=') && !k.trim().is_empty() {
                    let v = v.trim();
                    map.insert(k.trim().to_string(), decode_uri_component(v).unwrap_or_else(|| v.to_string()));
                }
            }
        }
    }
    map
}

fn origin_host(origin: &str) -> Option<String> {
    let (_, rest) = origin.split_once("://")?;
    let hp = rest.split('/').next().unwrap_or("");
    (!hp.is_empty() && !hp.contains(char::is_whitespace)).then(|| hp.to_ascii_lowercase())
}

pub fn check_same_origin(method: &Method, headers: &HeaderMap) -> Result<(), String> {
    let sfs = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !sfs.is_empty() && sfs != "same-origin" && sfs != "none" { return Err(format!("拒绝跨站请求 (Sec-Fetch-Site: {sfs})")); }
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !origin.is_empty() {
        let Some(oh) = origin_host(origin) else { return Err(format!("非法 Origin 头: {origin}")); };
        let rh = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("").trim();
        if !rh.is_empty() && oh != rh.to_ascii_lowercase() { return Err(format!("拒绝跨源请求 (Origin {oh} !== Host {rh})")); }
    }
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        let has_cookie = headers.get_all(header::COOKIE).iter().any(|v| v.to_str().is_ok_and(|s| !s.trim().is_empty()));
        let has_auth = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).is_some_and(|s| !s.trim().is_empty());
        if has_cookie && !has_auth && origin.is_empty() && sfs != "same-origin" {
            return Err("拒绝无来源的 Cookie 写请求（缺少 Origin 与 Sec-Fetch-Site: same-origin）".into());
        }
    }
    Ok(())
}

pub fn json_resp(status: StatusCode, body: Value, cookies: &[String]) -> Response<RespBody> {
    let mut b = Response::builder().status(status).header(header::CONTENT_TYPE, "application/json; charset=utf-8").header(header::CACHE_CONTROL, "no-store");
    for c in cookies { if let Ok(hv) = HeaderValue::from_str(c) { b = b.header(header::SET_COOKIE, hv); } }
    b.body(Full::new(Bytes::from(body.to_string())).map_err(|e| match e {}).boxed()).expect("json resp")
}
fn err_c(status: StatusCode, msg: impl Into<String>, code: &str) -> Response<RespBody> {
    json_resp(status, json!({ "error": msg.into(), "code": code }), &[])
}
fn err_m(status: StatusCode, msg: impl Into<String>) -> Response<RespBody> {
    json_resp(status, json!({ "error": msg.into() }), &[])
}
fn cookie_line(name: &str, val: &str, max_age: u64) -> String {
    format!("{name}={val}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}")
}
fn default_label(headers: &HeaderMap) -> &'static str {
    let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
    for (pat, lbl) in [("iPhone", "iOS Browser"), ("iPad", "iOS Browser"), ("Android", "Android Browser"), ("Edg/", "Edge Browser"), ("Chrome/", "Chrome Browser"), ("Firefox/", "Firefox Browser"), ("Safari/", "Safari Browser")] {
        if ua.contains(pat) { return lbl; }
    }
    "Web Browser"
}
fn check_rl(map: &HashMap<String, (u32, Instant)>, key: &str, win: Duration, limit: u32) -> Option<u64> {
    let (cnt, first) = map.get(key)?;
    (first.elapsed() < win && *cnt >= limit).then(|| (win - first.elapsed()).as_secs().max(1))
}
fn bump_rl(map: &mut HashMap<String, (u32, Instant)>, key: &str, win: Duration) {
    match map.get_mut(key) {
        Some((cnt, first)) if first.elapsed() < win => *cnt += 1,
        _ => { map.insert(key.to_string(), (1, Instant::now())); }
    }
}

impl AuthEngine {
    pub fn new(cfg: AuthConfig) -> Self {
        let (device_revoked_tx, _) = broadcast::channel(64);
        Self { cfg, store_lock: Mutex::new(()), rate: Mutex::new(RateState::default()), device_revoked_tx }
    }
    pub fn subscribe_revoked(&self) -> broadcast::Receiver<String> { self.device_revoked_tx.subscribe() }
    pub fn notify_revoked(&self, device_id: &str) { let _ = self.device_revoked_tx.send(device_id.to_string()); }
    pub fn is_strict_web_browser(&self, headers: &HeaderMap) -> bool { self.cfg.is_web_scope() && !is_native_ovis_app_request(headers) }

    fn load_auth_unlocked(&self) -> Map<String, Value> {
        if let Ok(txt) = fs::read_to_string(&self.cfg.auth_file)
            && let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&txt)
            && obj.get("passwordHash").and_then(Value::as_str).is_some()
            && obj.get("username").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        {
            let mut dirty = false;
            if obj.get("sessionSecret").and_then(Value::as_str).is_none_or(str::is_empty) {
                obj.insert("sessionSecret".into(), json!(hex_encode(&rand_bytes(32))));
                dirty = true;
            }
            if let Some(pt) = obj.get("pendingToken").and_then(Value::as_object) && now_ms() >= pt.get("expiresAtMs").and_then(Value::as_i64).unwrap_or(0) {
                obj.insert("pendingToken".into(), Value::Null);
                dirty = true;
            }
            if dirty { let _ = self.save_auth_unlocked(&mut obj); }
            return obj;
        }
        let now = now_iso();
        let Value::Object(obj) = json!({
            "version": 1, "username": DEFAULT_USERNAME, "passwordHash": hash_password(DEFAULT_INITIAL_PASSWORD),
            "isDefaultPassword": true, "firstDeviceClaimed": false, "sessionSecret": hex_encode(&rand_bytes(32)),
            "pendingToken": null, "createdAt": now, "updatedAt": now,
        }) else { unreachable!() };
        let _ = write_json_atomic_0600(&self.cfg.auth_file, &Value::Object(obj.clone()));
        obj
    }

    fn save_auth_unlocked(&self, obj: &mut Map<String, Value>) -> std::io::Result<()> {
        obj.insert("updatedAt".into(), json!(now_iso()));
        write_json_atomic_0600(&self.cfg.auth_file, &Value::Object(obj.clone()))
    }

    fn load_devices_unlocked(&self) -> Map<String, Value> {
        if let Ok(txt) = fs::read_to_string(&self.cfg.devices_file) && let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&txt) {
            if !obj.get("devices").is_some_and(Value::is_array) { obj.insert("devices".into(), json!([])); }
            if !obj.get("revoked").is_some_and(Value::is_array) { obj.insert("revoked".into(), json!([])); }
            obj.entry("version".to_string()).or_insert_with(|| json!(1));
            return obj;
        }
        let Value::Object(obj) = json!({ "version": 1, "devices": [], "revoked": [] }) else { unreachable!() };
        obj
    }

    fn save_devices_unlocked(&self, obj: &mut Map<String, Value>) -> std::io::Result<()> {
        if let Some(arr) = obj.get_mut("revoked").and_then(Value::as_array_mut) && arr.len() > 200 {
            let n = arr.len() - 200;
            arr.drain(0..n);
        }
        write_json_atomic_0600(&self.cfg.devices_file, &Value::Object(obj.clone()))
    }

    fn is_bootstrap_available_unlocked(&self, auth: &mut Map<String, Value>) -> bool {
        if auth.get("firstDeviceClaimed").and_then(Value::as_bool) == Some(true) { return false; }
        let devs = self.load_devices_unlocked();
        if devs["devices"].as_array().is_some_and(|a| !a.is_empty()) || devs["revoked"].as_array().is_some_and(|a| !a.is_empty()) {
            auth.insert("firstDeviceClaimed".into(), json!(true));
            let _ = self.save_auth_unlocked(auth);
            return false;
        }
        if self.cfg.independent_store && !self.cfg.explicit_ovis_devices { return true; }
        if let Ok(txt) = fs::read_to_string(&self.cfg.ovis_devices_file)
            && let Ok(v) = serde_json::from_str::<Value>(&txt)
            && let Some(arr) = v.get("devices").and_then(Value::as_array)
        {
            let rev_h: HashSet<&str> = devs["revoked"].as_array().into_iter().flatten().filter_map(|r| r.get("token_hash").and_then(Value::as_str)).collect();
            let rev_i: HashSet<&str> = devs["revoked"].as_array().into_iter().flatten().filter_map(|r| r.get("id").and_then(Value::as_str)).collect();
            if arr.iter().any(|d| d.get("token_hash").and_then(Value::as_str).is_some_and(|th| !rev_h.contains(th) && d.get("id").and_then(Value::as_str).is_none_or(|id| !rev_i.contains(id)))) {
                auth.insert("firstDeviceClaimed".into(), json!(true));
                let _ = self.save_auth_unlocked(auth);
                return false;
            }
        }
        true
    }

    fn sign_pw_step(&self, auth: &Map<String, Value>) -> String {
        let user = auth.get("username").and_then(Value::as_str).unwrap_or(DEFAULT_USERNAME);
        let secret = auth.get("sessionSecret").and_then(Value::as_str).unwrap_or("");
        let payload = format!("{user}.{}.{}", now_ms() + (PW_STEP_TTL_SEC as i64) * 1000, hex_encode(&rand_bytes(8)));
        format!("{payload}.{}", hmac_sha256_hex(secret, &payload))
    }

    fn verify_pw_step(&self, auth: &Map<String, Value>, val: Option<&str>) -> bool {
        let Some(p) = val.filter(|s| !s.is_empty()).map(|s| s.split('.').collect::<Vec<_>>()).filter(|p| p.len() == 4) else { return false };
        let Ok(exp) = p[1].parse::<i64>() else { return false };
        if now_ms() >= exp || !safe_eq(p[0], auth.get("username").and_then(Value::as_str).unwrap_or("")) { return false; }
        let expected = hmac_sha256_hex(auth.get("sessionSecret").and_then(Value::as_str).unwrap_or(""), &format!("{}.{}.{}", p[0], p[1], p[2]));
        safe_eq(p[3], &expected)
    }

    fn set_device_cookies(&self, raw: &str) -> Vec<String> {
        let mut out = vec![cookie_line(self.cfg.pw_cookie_name(), "", 0)];
        if self.cfg.is_web_scope() {
            out.push(cookie_line("chw_device", raw, DEVICE_COOKIE_MAX_AGE));
        } else {
            out.push(cookie_line("ch_device", raw, DEVICE_COOKIE_MAX_AGE));
            out.push(cookie_line("ch_ovis_device", raw, DEVICE_COOKIE_MAX_AGE));
        }
        out
    }

    fn add_device_unlocked(&self, auth: &mut Map<String, Value>, label: &str) -> (String, Value) {
        let raw_token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand_bytes(32));
        let token_hash = sha256_hex(&raw_token);
        let now = now_iso();
        let mut devs = self.load_devices_unlocked();
        if let Some(rev) = devs["revoked"].as_array_mut() { rev.retain(|r| r.get("token_hash").and_then(Value::as_str) != Some(token_hash.as_str())); }
        let entry = json!({
            "id": hex_encode(&rand_bytes(8)), "label": if label.is_empty() { "Browser".into() } else { label.chars().take(48).collect::<String>() },
            "role": "drive", "token_hash": token_hash, "created_at": now, "last_seen_at": now, "source": "codinghub",
        });
        devs["devices"].as_array_mut().unwrap().push(entry.clone());
        auth.insert("firstDeviceClaimed".into(), json!(true));
        let _ = self.save_auth_unlocked(auth);
        let _ = self.save_devices_unlocked(&mut devs);
        (raw_token, entry)
    }

    fn hv_latin1(hv: &http::HeaderValue) -> String {
        hv.as_bytes().iter().map(|&b| b as char).collect()
    }

    pub fn has_ambiguous_credentials(headers: &HeaderMap) -> bool {
        if headers.get_all(header::AUTHORIZATION).iter().count() > 1 {
            return true;
        }
        let mut counts: HashMap<String, usize> = HashMap::new();
        for hv in headers.get_all(header::COOKIE) {
            let raw = Self::hv_latin1(hv);
            for part in raw.split(';') {
                if let Some((k, _)) = part.split_once('=') {
                    let name = k.trim();
                    if PORTAL_DEVICE_COOKIES.contains(&name) || OVIS_TOKEN_COOKIES.contains(&name) {
                        let c = counts.entry(name.to_string()).or_insert(0);
                        *c += 1;
                        if *c > 1 {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    fn extract_candidates(&self, headers: &HeaderMap) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for hv in headers.get_all(header::COOKIE) {
            let raw = Self::hv_latin1(hv);
            for part in raw.split(';') {
                if let Some((k, v)) = part.split_once('=') {
                    let name = k.trim();
                    let vt = v.trim();
                    let val = decode_uri_component(vt).unwrap_or_else(|| vt.to_string());
                    if val.is_empty() { continue; }
                    let match_cookie = if self.is_strict_web_browser(headers) {
                        name == "chw_device"
                    } else {
                        PORTAL_DEVICE_COOKIES.contains(&name) || OVIS_TOKEN_COOKIES.contains(&name)
                    };
                    if match_cookie {
                        out.push(val);
                    }
                }
            }
        }
        if !self.is_strict_web_browser(headers) {
            for hv in headers.get_all(header::AUTHORIZATION) {
                let raw = Self::hv_latin1(hv);
                let a = raw.trim();
                if (a.to_ascii_lowercase().starts_with("device ") || a.to_ascii_lowercase().starts_with("bearer "))
                    && let Some((_, tok)) = a.split_once(char::is_whitespace)
                    && !tok.trim().is_empty()
                {
                    out.push(tok.trim().to_string());
                }
            }
        }
        out
    }

    fn read_ovis_token(&self) -> String {
        if let Some(t) = &self.cfg.ovis_token_env { return t.clone(); }
        fs::read_to_string(&self.cfg.ovis_env_file).ok().and_then(|txt| {
            txt.lines().find_map(|l| l.split_once('=').filter(|(k, _)| k.trim() == "OVIS_TOKEN").map(|(_, v)| v.trim().trim_matches(|c| c == '\'' || c == '"').to_string()))
        }).unwrap_or_default()
    }

    fn is_cand_revoked(
        cands: &[String],
        rev_hashes: &HashSet<String>,
        rev_ids: &HashSet<String>,
        ovis_devs: Option<&Vec<Value>>,
    ) -> bool {
        if rev_hashes.is_empty() && rev_ids.is_empty() {
            return false;
        }
        if cands.iter().any(|c| rev_hashes.contains(&sha256_hex(c))) {
            return true;
        }
        if !rev_ids.is_empty()
            && let Some(arr) = ovis_devs
        {
            return cands.iter().any(|c| {
                let h = sha256_hex(c);
                arr.iter().any(|d| {
                    d.get("token_hash").and_then(Value::as_str).is_some_and(|th| safe_eq(&h, th))
                        && d.get("id").and_then(Value::as_str).is_some_and(|id| rev_ids.contains(id))
                })
            });
        }
        false
    }

    pub fn is_request_revoked(&self, headers: &HeaderMap) -> bool {
        if Self::has_ambiguous_credentials(headers) {
            return true;
        }
        let cands = self.extract_candidates(headers);
        if cands.is_empty() {
            return false;
        }
        let (rev_hashes, rev_ids) = {
            let _g = self.store_lock.lock().unwrap();
            let devs = self.load_devices_unlocked();
            let mut rh = HashSet::new();
            let mut ri = HashSet::new();
            for r in devs["revoked"].as_array().into_iter().flatten() {
                if let Some(th) = r.get("token_hash").and_then(Value::as_str).filter(|s| !s.is_empty()) { rh.insert(th.to_string()); }
                if let Some(id) = r.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) { ri.insert(id.to_string()); }
            }
            (rh, ri)
        };
        if rev_hashes.is_empty() && rev_ids.is_empty() {
            return false;
        }
        let ovis_json = (!rev_ids.is_empty())
            .then(|| fs::read_to_string(&self.cfg.ovis_devices_file).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()))
            .flatten();
        let ovis_devs = ovis_json.as_ref().and_then(|v| v.get("devices")).and_then(Value::as_array);
        Self::is_cand_revoked(&cands, &rev_hashes, &rev_ids, ovis_devs)
    }

    pub async fn verify_portal_auth(&self, headers: &HeaderMap) -> AuthResult {
        if Self::has_ambiguous_credentials(headers) {
            return AuthResult { required: true, authenticated: false, via: None, role: "watch".into(), device_id: None };
        }
        let cands = self.extract_candidates(headers);
        let (mut rev_hashes, mut rev_ids) = (HashSet::new(), HashSet::new());
        if !cands.is_empty() {
            let _g = self.store_lock.lock().unwrap();
            let mut devs = self.load_devices_unlocked();
            for r in devs["revoked"].as_array().into_iter().flatten() {
                if let Some(th) = r.get("token_hash").and_then(Value::as_str).filter(|s| !s.is_empty()) { rev_hashes.insert(th.to_string()); }
                if let Some(id) = r.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) { rev_ids.insert(id.to_string()); }
            }
            let hit_idx = devs["devices"].as_array().and_then(|arr| {
                cands.iter().find_map(|c| {
                    let h = sha256_hex(c);
                    arr.iter().position(|d| d.get("token_hash").and_then(Value::as_str).is_some_and(|th| safe_eq(&h, th)))
                })
            });
            if let Some(idx) = hit_idx {
                let id = devs["devices"][idx].get("id").and_then(Value::as_str).map(String::from);
                let role = devs["devices"][idx].get("role").and_then(Value::as_str).unwrap_or("drive").to_string();
                if let Some(ref dev_id) = id {
                    let mut rs = self.rate.lock().unwrap();
                    if rs.last_seen.get(dev_id).is_none_or(|t| t.elapsed().as_millis() >= LAST_SEEN_THROTTLE_MS) {
                        rs.last_seen.insert(dev_id.clone(), Instant::now());
                        drop(rs);
                        if let Some(obj) = devs["devices"][idx].as_object_mut() {
                            obj.insert("last_seen_at".into(), json!(now_iso()));
                            let _ = self.save_devices_unlocked(&mut devs);
                        }
                    }
                }
                return AuthResult { required: true, authenticated: true, via: Some("device".into()), role, device_id: id };
            }
        }
        let ovis_json = fs::read_to_string(&self.cfg.ovis_devices_file).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok());
        let ovis_devs = ovis_json.as_ref().and_then(|v| v.get("devices")).and_then(Value::as_array);
        if !cands.is_empty() && Self::is_cand_revoked(&cands, &rev_hashes, &rev_ids, ovis_devs) {
            return AuthResult { required: true, authenticated: false, via: None, role: "watch".into(), device_id: None };
        }
        #[cfg(feature = "test-no-auth")]
        if self.cfg.test_no_auth && !is_native_ovis_app_request(headers) { return AuthResult { required: false, authenticated: true, via: Some("test_no_auth".into()), role: "drive".into(), device_id: None }; }
        if self.is_strict_web_browser(headers) { return AuthResult { required: true, authenticated: false, via: None, role: "watch".into(), device_id: None }; }
        let ovis_tok = self.read_ovis_token();
        let ovis_gated = ovis_json.as_ref().is_some_and(|v| v.get("gate_closed_at").is_some_and(|x| !x.is_null()) || ovis_devs.is_some_and(|a| !a.is_empty()));
        if !ovis_tok.is_empty() || ovis_gated || self.cfg.auth_env.as_deref() == Some("1") {
            let cookies = parse_cookies(headers);
            if !ovis_tok.is_empty() {
                let c_tok = OVIS_TOKEN_COOKIES.iter().find_map(|k| cookies.get(*k));
                let bearer = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|s| s.trim().to_ascii_lowercase().starts_with("bearer ").then(|| s.trim()[7..].trim()));
                if c_tok.is_some_and(|c| safe_eq(c, &ovis_tok)) || bearer.is_some_and(|b| safe_eq(b, &ovis_tok)) {
                    return AuthResult { required: true, authenticated: true, via: Some("token".into()), role: "drive".into(), device_id: None };
                }
            }
            if let Some(arr) = ovis_devs {
                for cand in &cands {
                    let h = sha256_hex(cand);
                    if let Some(d) = arr.iter().find(|d| d.get("token_hash").and_then(Value::as_str).is_some_and(|th| safe_eq(&h, th))) {
                        let dev_id = d.get("id").and_then(Value::as_str).map(String::from);
                        if rev_hashes.contains(&h) || dev_id.as_deref().is_some_and(|id| rev_ids.contains(id)) {
                            return AuthResult { required: true, authenticated: false, via: None, role: "watch".into(), device_id: None };
                        }
                        return AuthResult { required: true, authenticated: true, via: Some("device".into()), role: d.get("role").and_then(Value::as_str).unwrap_or("drive").into(), device_id: dev_id };
                    }
                }
            }
            if (headers.contains_key(header::COOKIE) || headers.contains_key(header::AUTHORIZATION))
                && let Some(up) = self.probe_ovis_health(headers).await
                && up.pointer("/auth/authenticated").and_then(Value::as_bool) == Some(true)
                && up.pointer("/auth/required").and_then(Value::as_bool) != Some(false)
                && up.pointer("/auth/via").and_then(Value::as_str) != Some("open")
                && !up.pointer("/auth/deviceId").and_then(Value::as_str).is_some_and(|id| rev_ids.contains(id))
            {
                let role = if up.pointer("/auth/role").and_then(Value::as_str) == Some("drive") { "drive" } else { "watch" };
                let dev_id = up.pointer("/auth/deviceId").and_then(Value::as_str).map(String::from);
                return AuthResult { required: true, authenticated: true, via: Some("ovis_upstream".into()), role: role.into(), device_id: dev_id };
            }
        }
        AuthResult { required: true, authenticated: false, via: None, role: "watch".into(), device_id: None }
    }

    async fn probe_ovis_health(&self, headers: &HeaderMap) -> Option<Value> {
        let hp = origin_host(&self.cfg.ovis_url)?;
        tokio::time::timeout(Duration::from_millis(1500), async {
            let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(TcpStream::connect(&hp).await.ok()?)).await.ok()?;
            tokio::spawn(async move { let _ = conn.await; });
            let mut b = Request::get("/api/health").header(header::HOST, &hp);
            if let Some(c) = headers.get(header::COOKIE) { b = b.header(header::COOKIE, c); }
            if let Some(a) = headers.get(header::AUTHORIZATION) { b = b.header(header::AUTHORIZATION, a); }
            let bytes = sender.send_request(b.body(Full::new(Bytes::new())).ok()?).await.ok()?.into_body().collect().await.ok()?.to_bytes();
            serde_json::from_slice(&bytes).ok()
        }).await.ok().flatten()
    }

    async fn revoke_in_ovis(&self, device_id: &str) {
        let Some(hp) = origin_host(&self.cfg.ovis_url) else { return };
        let tok = self.read_ovis_token();
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            let Ok(s) = TcpStream::connect(&hp).await else { return };
            let Ok((mut sender, conn)) = hyper::client::conn::http1::handshake(TokioIo::new(s)).await else { return };
            tokio::spawn(async move { let _ = conn.await; });
            let mut b = Request::delete(format!("/api/devices/{device_id}")).header(header::HOST, &hp).header(header::ORIGIN, &self.cfg.ovis_url).header(HeaderName::from_static("x-herdr-machine"), "1");
            if !tok.is_empty() { b = b.header(header::AUTHORIZATION, format!("Bearer {tok}")); }
            if let Ok(req) = b.body(Full::new(Bytes::new())) { let _ = sender.send_request(req).await; }
        }).await;
    }

    async fn read_json_body(&self, req: Request<Incoming>) -> Result<Value, Response<RespBody>> {
        if let Some(cl) = req.headers().get(header::CONTENT_LENGTH)
            && let Ok(s) = cl.to_str()
            && let Ok(len) = s.trim().parse::<usize>()
            && len > self.cfg.max_body_bytes
        {
            return Err(err_c(StatusCode::PAYLOAD_TOO_LARGE, "请求体超过大小限制", "payload_too_large"));
        }
        let max_bytes = self.cfg.max_body_bytes;
        let mut body = req.into_body();
        let read_res = tokio::time::timeout(crate::proxy::BODY_READ_TIMEOUT, async {
            let mut acc = Vec::new();
            while let Some(frame) = body.frame().await {
                let frame = frame.map_err(|_| err_m(StatusCode::BAD_REQUEST, "非法 JSON 请求体"))?;
                if let Some(d) = frame.data_ref() {
                    if acc.len() + d.len() > max_bytes {
                        return Err(err_c(StatusCode::PAYLOAD_TOO_LARGE, "请求体超过大小限制", "payload_too_large"));
                    }
                    acc.extend_from_slice(d);
                }
            }
            Ok(acc)
        })
        .await;
        let acc = match read_res {
            Ok(Ok(v)) => v,
            Ok(Err(resp)) => return Err(resp),
            Err(_) => return Err(err_c(StatusCode::REQUEST_TIMEOUT, "读取请求体超时", "body_read_timeout")),
        };
        if acc.is_empty() { return Ok(json!({})); }
        serde_json::from_slice(&acc).map_err(|_| err_m(StatusCode::BAD_REQUEST, "非法 JSON 请求体"))
    }

    fn safe_devices_unlocked(&self) -> Vec<Value> {
        self.load_devices_unlocked()["devices"].as_array().into_iter().flatten().map(|d| json!({
            "id": d.get("id").cloned().unwrap_or(Value::Null), "label": d.get("label").and_then(Value::as_str).unwrap_or("Device"),
            "role": d.get("role").and_then(Value::as_str).unwrap_or("drive"), "source": d.get("source").and_then(Value::as_str).unwrap_or("codinghub"),
            "created_at": d.get("created_at").cloned().unwrap_or(Value::Null), "last_seen_at": d.get("last_seen_at").cloned().unwrap_or(Value::Null),
        })).collect()
    }

    fn token_status_unlocked(&self, auth: &mut Map<String, Value>) -> (bool, Value, i64, Value) {
        if let Some(pt) = auth.get("pendingToken").and_then(Value::as_object).cloned() {
            let rem = pt.get("expiresAtMs").and_then(Value::as_i64).unwrap_or(0) - now_ms();
            if rem > 0 { return (true, pt.get("expiresAt").cloned().unwrap_or(Value::Null), (rem + 999) / 1000, pt.get("createdBy").cloned().unwrap_or_else(|| json!("ssh"))); }
            auth.insert("pendingToken".into(), Value::Null);
            let _ = self.save_auth_unlocked(auth);
        }
        (false, Value::Null, 0, Value::Null)
    }

    pub async fn handle_health(&self, headers: &HeaderMap) -> Response<RespBody> {
        let auth = self.verify_portal_auth(headers).await;
        let mut obj = json!({
            "ok": true, "brand": "CodingHub", "v": self.cfg.pkg_version, "port": self.cfg.listen_port,
            "auth": { "required": auth.required, "authenticated": auth.authenticated, "via": auth.via },
            "webOnly": self.cfg.web_only, "webDistActive": self.cfg.web_dist_active, "eventLoopStalls": 0,
        });
        if auth.authenticated && let Some(m) = obj.as_object_mut() {
            m.insert("ovis".into(), json!(self.cfg.ovis_url));
            m.insert("panel".into(), json!(self.cfg.panel_origin));
            m.insert("homeDir".into(), json!(homedir().to_string_lossy()));
            m.insert("allowedRoots".into(), json!(allowed_roots().into_iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>()));
        }
        json_resp(StatusCode::OK, obj, &[])
    }

    pub async fn handle_auth_api(&self, sub_path: &str, req: Request<Incoming>, client_ip: &str) -> Response<RespBody> {
        let (method, headers) = (req.method().clone(), req.headers().clone());
        if !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS) {
            if let Err(reason) = check_same_origin(&method, &headers) { return err_c(StatusCode::FORBIDDEN, reason, "invalid_origin"); }
            if !headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").trim().to_ascii_lowercase().starts_with("application/json") {
                return err_c(StatusCode::UNSUPPORTED_MEDIA_TYPE, "POST 请求必须携带 Content-Type: application/json", "unsupported_media_type");
            }
        }
        match (method.clone(), sub_path) {
            (Method::POST, "/logout") => {
                let p = if self.cfg.is_web_scope() { "chw" } else { "ch" };
                let cookies = [format!("{p}_pw_ok"), format!("{p}_device"), format!("{p}_ovis_device")].map(|n| cookie_line(&n, "", 0));
                json_resp(StatusCode::OK, json!({ "ok": true, "loggedOut": true }), &cookies)
            }
            (Method::GET, "/status") => {
                let auth_res = self.verify_portal_auth(&headers).await;
                let cookies = parse_cookies(&headers);
                let _g = self.store_lock.lock().unwrap();
                let mut st = self.load_auth_unlocked();
                let (open, exp, rem, by) = self.token_status_unlocked(&mut st);
                let pw_ok = self.verify_pw_step(&st, cookies.get(self.cfg.pw_cookie_name()).map(String::as_str));
                let first_bs = self.is_bootstrap_available_unlocked(&mut st);
                let is_def = st.get("isDefaultPassword").and_then(Value::as_bool).unwrap_or(false);
                if !auth_res.authenticated {
                    return json_resp(StatusCode::OK, json!({
                        "ok": true, "authenticated": false, "passwordStepPassed": pw_ok, "firstBootstrapAvailable": first_bs,
                        "bootstrapPasswordChangeRequired": pw_ok && first_bs && is_def,
                        "tokenWindowOpen": open, "tokenExpiresAt": exp, "tokenRemainingSeconds": rem,
                    }), &[]);
                }
                #[cfg_attr(not(feature = "test-no-auth"), allow(unused_mut))] let mut out = json!({ "ok": true, "authenticated": true, "via": auth_res.via, "role": auth_res.role, "deviceId": auth_res.device_id, "username": st.get("username"), "isDefaultPassword": is_def, "tokenWindowOpen": open, "tokenExpiresAt": exp, "tokenRemainingSeconds": rem, "tokenCreatedBy": by, "devices": self.safe_devices_unlocked() });
                #[cfg(feature = "test-no-auth")] if self.cfg.test_no_auth && !is_native_ovis_app_request(&headers) { out["testMode"] = json!(true); }
                json_resp(StatusCode::OK, out, &[])
            }
            (Method::POST, "/login-password") => {
                let body = match self.read_json_body(req).await { Ok(v) => v, Err(r) => return r };
                if let Some(sec) = check_rl(&self.rate.lock().unwrap().login_fails, client_ip, LOGIN_FAIL_WIN, 8) {
                    return err_m(StatusCode::TOO_MANY_REQUESTS, format!("密码错误次数过多，请 {sec} 秒后再试"));
                }
                let uname = body.get("username").and_then(Value::as_str).unwrap_or("").trim();
                let pass = body.get("password").and_then(Value::as_str).unwrap_or("");
                let _g = self.store_lock.lock().unwrap();
                let mut st = self.load_auth_unlocked();
                if !safe_eq(uname, st.get("username").and_then(Value::as_str).unwrap_or("")) || !verify_password_hash(pass, st.get("passwordHash").and_then(Value::as_str).unwrap_or("")) {
                    bump_rl(&mut self.rate.lock().unwrap().login_fails, client_ip, LOGIN_FAIL_WIN);
                    return err_m(StatusCode::UNAUTHORIZED, "账号或密码错误");
                }
                self.rate.lock().unwrap().login_fails.remove(client_ip);
                let is_def = st.get("isDefaultPassword").and_then(Value::as_bool).unwrap_or(false);
                let user = st.get("username").and_then(Value::as_str).unwrap_or(DEFAULT_USERNAME).to_string();
                if self.is_bootstrap_available_unlocked(&mut st) {
                    if is_def {
                        let c = cookie_line(self.cfg.pw_cookie_name(), &self.sign_pw_step(&st), PW_STEP_TTL_SEC);
                        return json_resp(StatusCode::OK, json!({ "ok": true, "step": "bootstrap_change_password_required", "bootstrap": true, "username": user, "isDefaultPassword": true }), &[c]);
                    }
                    let lbl = body.get("label").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or_else(|| default_label(&headers));
                    let (raw, dev) = self.add_device_unlocked(&mut st, lbl);
                    return json_resp(StatusCode::OK, json!({ "ok": true, "step": "done", "whitelisted": true, "bootstrap": true, "username": user, "isDefaultPassword": is_def, "device": { "id": dev["id"], "label": dev["label"], "role": dev["role"] } }), &self.set_device_cookies(&raw));
                }
                let c = cookie_line(self.cfg.pw_cookie_name(), &self.sign_pw_step(&st), PW_STEP_TTL_SEC);
                let (open, exp, rem, _) = self.token_status_unlocked(&mut st);
                json_resp(StatusCode::OK, json!({ "ok": true, "step": "token_required", "username": user, "isDefaultPassword": is_def, "tokenWindowOpen": open, "tokenExpiresAt": exp, "tokenRemainingSeconds": rem }), &[c])
            }
            (Method::POST, "/verify-token") => {
                let pw_c = parse_cookies(&headers).get(self.cfg.pw_cookie_name()).cloned();
                if !{ let _g = self.store_lock.lock().unwrap(); self.verify_pw_step(&self.load_auth_unlocked(), pw_c.as_deref()) } {
                    return err_c(StatusCode::UNAUTHORIZED, "请先完成第一步账号密码验证", "password_step_required");
                }
                let body = match self.read_json_body(req).await { Ok(v) => v, Err(r) => return r };
                if let Some(sec) = check_rl(&self.rate.lock().unwrap().token_fails, client_ip, ACTION_FAIL_WIN, 5) {
                    return err_c(StatusCode::TOO_MANY_REQUESTS, format!("令牌校验失败次数过多，请 {sec} 秒后再试"), "rate_limited");
                }
                let _g = self.store_lock.lock().unwrap();
                let mut st = self.load_auth_unlocked();
                let Some(pt) = st.get("pendingToken").and_then(Value::as_object).cloned() else {
                    bump_rl(&mut self.rate.lock().unwrap().token_fails, client_ip, ACTION_FAIL_WIN);
                    return err_c(StatusCode::FORBIDDEN, "当前白名单配对通道已关闭（无有效 Token）。", "token_closed");
                };
                if now_ms() >= pt.get("expiresAtMs").and_then(Value::as_i64).unwrap_or(0) {
                    st.insert("pendingToken".into(), Value::Null);
                    let _ = self.save_auth_unlocked(&mut st);
                    bump_rl(&mut self.rate.lock().unwrap().token_fails, client_ip, ACTION_FAIL_WIN);
                    return err_c(StatusCode::FORBIDDEN, "该一次性 Token 已超过 10 分钟有效期", "token_expired");
                }
                let norm: String = body.get("token").and_then(Value::as_str).unwrap_or("").trim().to_ascii_uppercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
                if norm.is_empty() {
                    bump_rl(&mut self.rate.lock().unwrap().token_fails, client_ip, ACTION_FAIL_WIN);
                    return err_c(StatusCode::FORBIDDEN, "请输入有效的一次性 Token", "token_invalid");
                }
                if !safe_eq(&sha256_hex(&norm), pt.get("tokenHash").and_then(Value::as_str).unwrap_or("")) {
                    bump_rl(&mut self.rate.lock().unwrap().token_fails, client_ip, ACTION_FAIL_WIN);
                    return err_c(StatusCode::FORBIDDEN, "Token 不正确，请核对后重试", "token_mismatch");
                }
                self.rate.lock().unwrap().token_fails.remove(client_ip);
                st.insert("pendingToken".into(), Value::Null);
                let lbl = body.get("label").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or_else(|| default_label(&headers));
                let (raw, dev) = self.add_device_unlocked(&mut st, lbl);
                json_resp(StatusCode::OK, json!({ "ok": true, "whitelisted": true, "device": { "id": dev["id"], "label": dev["label"], "role": dev["role"] } }), &self.set_device_cookies(&raw))
            }
            (Method::POST, "/bootstrap-complete") => {
                let pw_c = parse_cookies(&headers).get(self.cfg.pw_cookie_name()).cloned();
                if pw_c.as_deref().is_none_or(str::is_empty) { return err_c(StatusCode::UNAUTHORIZED, "请先完成第一步账号密码验证", "password_step_required"); }
                {
                    let _g = self.store_lock.lock().unwrap();
                    let mut st = self.load_auth_unlocked();
                    if !self.verify_pw_step(&st, pw_c.as_deref()) { return err_c(StatusCode::UNAUTHORIZED, "请先完成第一步账号密码验证", "password_step_required"); }
                    if !self.is_bootstrap_available_unlocked(&mut st) { return err_c(StatusCode::CONFLICT, "首机免配对码引导已关闭，请走标准两步配对登录", "bootstrap_already_claimed"); }
                }
                let body = match self.read_json_body(req).await { Ok(v) => v, Err(r) => return r };
                let _g = self.store_lock.lock().unwrap();
                let mut st = self.load_auth_unlocked();
                if !self.verify_pw_step(&st, pw_c.as_deref()) { return err_c(StatusCode::UNAUTHORIZED, "请先完成第一步账号密码验证", "password_step_required"); }
                if !self.is_bootstrap_available_unlocked(&mut st) { return err_c(StatusCode::CONFLICT, "首机免配对码引导已关闭，请走标准两步配对登录", "bootstrap_already_claimed"); }
                let Some(next) = body.get("newPassword").and_then(Value::as_str) else { return err_c(StatusCode::BAD_REQUEST, "密码必须为字符串", "invalid_password_type"); };
                if !(6..=128).contains(&next.encode_utf16().count()) { return err_c(StatusCode::BAD_REQUEST, "新密码长度需在 6 到 128 位之间", "invalid_password"); }
                if next == DEFAULT_INITIAL_PASSWORD { return err_c(StatusCode::BAD_REQUEST, "新密码不能仍为默认初始密码（111111），请设置新的管理密码", "default_password_forbidden"); }
                st.insert("passwordHash".into(), json!(hash_password(next)));
                st.insert("isDefaultPassword".into(), json!(false));
                st.insert("firstDeviceClaimed".into(), json!(true));
                st.insert("sessionSecret".into(), json!(hex_encode(&rand_bytes(32))));
                st.insert("pendingToken".into(), Value::Null);
                let user = st.get("username").and_then(Value::as_str).unwrap_or(DEFAULT_USERNAME).to_string();
                let lbl = body.get("label").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or_else(|| default_label(&headers));
                let (raw, dev) = self.add_device_unlocked(&mut st, lbl);
                json_resp(StatusCode::OK, json!({ "ok": true, "step": "done", "whitelisted": true, "bootstrap": true, "username": user, "isDefaultPassword": false, "device": { "id": dev["id"], "label": dev["label"], "role": dev["role"] } }), &self.set_device_cookies(&raw))
            }
            _ => self.handle_authed_admin_api(method, sub_path, req, &headers, client_ip).await,
        }
    }

    async fn handle_authed_admin_api(&self, method: Method, sub_path: &str, req: Request<Incoming>, headers: &HeaderMap, client_ip: &str) -> Response<RespBody> {
        let auth_res = self.verify_portal_auth(headers).await;
        if !auth_res.authenticated { return err_c(StatusCode::UNAUTHORIZED, "未鉴权：仅白名单设备可执行此操作", "unauthorized"); }
        if auth_res.role == "watch" { return err_m(StatusCode::FORBIDDEN, "只读观察设备无权执行管理操作"); }
        match (method, sub_path) {
            (Method::POST, "/change-password") => {
                let body = match self.read_json_body(req).await { Ok(v) => v, Err(r) => return r };
                let rl_key = format!("{client_ip}:{}", auth_res.device_id.as_deref().unwrap_or(""));
                if let Some(sec) = check_rl(&self.rate.lock().unwrap().change_pw_fails, &rl_key, ACTION_FAIL_WIN, 5) {
                    return err_c(StatusCode::TOO_MANY_REQUESTS, format!("修改密码失败次数过多，请 {sec} 秒后再试"), "rate_limited");
                }
                let (Some(cur), Some(next)) = (body.get("currentPassword").and_then(Value::as_str), body.get("newPassword").and_then(Value::as_str)) else {
                    return err_c(StatusCode::BAD_REQUEST, "密码必须为字符串", "invalid_password_type");
                };
                let (is_def, revoked_ids) = {
                    let _g = self.store_lock.lock().unwrap();
                    let mut st = self.load_auth_unlocked();
                    if !verify_password_hash(cur, st.get("passwordHash").and_then(Value::as_str).unwrap_or("")) {
                        bump_rl(&mut self.rate.lock().unwrap().change_pw_fails, &rl_key, ACTION_FAIL_WIN);
                        return err_m(StatusCode::UNAUTHORIZED, "当前密码不正确");
                    }
                    if !(6..=128).contains(&next.encode_utf16().count()) { return err_m(StatusCode::BAD_REQUEST, "新密码长度需在 6 到 128 位之间"); }
                    self.rate.lock().unwrap().change_pw_fails.remove(&rl_key);
                    let is_def = next == DEFAULT_INITIAL_PASSWORD;
                    st.insert("passwordHash".into(), json!(hash_password(next)));
                    st.insert("isDefaultPassword".into(), json!(is_def));
                    st.insert("sessionSecret".into(), json!(hex_encode(&rand_bytes(32))));
                    st.insert("pendingToken".into(), Value::Null);
                    let _ = self.save_auth_unlocked(&mut st);
                    let mut devs = self.load_devices_unlocked();
                    let (mut kept, mut revoked_ids, mut rev_entries, now) = (Vec::new(), Vec::new(), Vec::new(), now_iso());
                    for d in devs["devices"].as_array().cloned().unwrap_or_default() {
                        if auth_res.device_id.as_deref().is_some_and(|kid| d.get("id").and_then(Value::as_str) == Some(kid)) {
                            kept.push(d);
                        } else if let Some(id) = d.get("id").and_then(Value::as_str) {
                            revoked_ids.push(id.to_string());
                            rev_entries.push(json!({ "id": id, "token_hash": d.get("token_hash"), "revoked_at": now }));
                        }
                    }
                    if !revoked_ids.is_empty() {
                        devs.insert("devices".into(), Value::Array(kept));
                        devs["revoked"].as_array_mut().unwrap().extend(rev_entries);
                        let _ = self.save_devices_unlocked(&mut devs);
                    }
                    (is_def, revoked_ids)
                };
                for id in &revoked_ids { self.notify_revoked(id); }
                if !self.cfg.is_web_scope() { for id in &revoked_ids { self.revoke_in_ovis(id).await; } }
                json_resp(StatusCode::OK, json!({ "ok": true, "isDefaultPassword": is_def, "revokedCount": revoked_ids.len() }), &[])
            }
            (Method::POST, "/token/generate") => {
                let _g = self.store_lock.lock().unwrap();
                let mut st = self.load_auth_unlocked();
                let raw: String = rand_bytes(16).into_iter().map(|b| TOKEN_ALPHABET[(b as usize) % TOKEN_ALPHABET.len()] as char).collect();
                let formatted = format!("{}-{}-{}-{}", &raw[0..4], &raw[4..8], &raw[8..12], &raw[12..16]);
                let exp_ms = now_ms() + PAIRING_TOKEN_TTL_MS;
                let exp_iso = chrono::DateTime::from_timestamp_millis(exp_ms).unwrap_or_else(Utc::now).to_rfc3339_opts(SecondsFormat::Millis, true);
                st.insert("pendingToken".into(), json!({ "tokenHash": sha256_hex(&raw), "createdAt": now_iso(), "expiresAt": exp_iso, "expiresAtMs": exp_ms, "createdBy": "web" }));
                let _ = self.save_auth_unlocked(&mut st);
                json_resp(StatusCode::OK, json!({ "ok": true, "token": formatted, "expiresAt": exp_iso, "expiresAtMs": exp_ms, "ttlSeconds": PAIRING_TOKEN_TTL_MS / 1000, "createdBy": "web" }), &[])
            }
            (Method::POST, "/token/close") => {
                let _g = self.store_lock.lock().unwrap();
                let mut st = self.load_auth_unlocked();
                let was_open = st.get("pendingToken").is_some_and(|v| !v.is_null());
                st.insert("pendingToken".into(), Value::Null);
                let _ = self.save_auth_unlocked(&mut st);
                json_resp(StatusCode::OK, json!({ "ok": true, "closed": true, "wasOpen": was_open }), &[])
            }
            (Method::POST, "/devices/revoke") => {
                let body = match self.read_json_body(req).await { Ok(v) => v, Err(r) => return r };
                let Some(id) = body.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return err_m(StatusCode::BAD_REQUEST, "缺少设备 id"); };
                let (removed, safe_devs) = {
                    let _g = self.store_lock.lock().unwrap();
                    let mut devs = self.load_devices_unlocked();
                    let arr = devs["devices"].as_array_mut().unwrap();
                    let Some(pos) = arr.iter().position(|d| d.get("id").and_then(Value::as_str) == Some(id)) else { return err_m(StatusCode::NOT_FOUND, "未找到指定设备"); };
                    let rm = arr.remove(pos);
                    devs["revoked"].as_array_mut().unwrap().push(json!({ "id": rm.get("id"), "token_hash": rm.get("token_hash"), "revoked_at": now_iso() }));
                    let _ = self.save_devices_unlocked(&mut devs);
                    (json!({ "id": rm.get("id"), "label": rm.get("label") }), self.safe_devices_unlocked())
                };
                self.notify_revoked(id);
                if !self.cfg.is_web_scope() { self.revoke_in_ovis(id).await; }
                json_resp(StatusCode::OK, json!({ "ok": true, "removed": removed, "devices": safe_devs }), &[])
            }
            _ => err_m(StatusCode::NOT_FOUND, "not found"),
        }
    }
}
