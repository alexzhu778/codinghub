//! `m1c`: 1:1 port of `scripts/mail/channels/opencode-http.mjs`.
//!
//! JS exports mirrored:
//! - `meta` (`OpencodeHttpChannel::meta` / `channel_meta`)
//! - `validateParams` (`validate_params`)
//! - `resolveServicePath` (`resolve_service_path`)
//! - `readServiceJson` (`read_service_json`)
//! - `probe` (`OpencodeHttpChannel::probe`)
//! - `deliver` (`OpencodeHttpChannel::deliver`)
//! - `idle` (`OpencodeHttpChannel::idle` / `idle_detailed`)
//! - `inject` (`OpencodeHttpChannel::inject` / `inject_for_launch`)
//!
//! Security constraint (`D-048`): `service.json` password MUST NEVER appear in
//! any returned error message, reason string, or log output.

use crate::channel::{ChannelContext, ChannelMeta, ChannelOutcome, ChannelProbe, MailChannel};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Validated parameters for `opencode-http` (mirrors JS `meta.params` + control keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpencodeHttpParams {
    pub enabled: bool,
    pub ack_timeout_ms: u64,
    pub followup_ack_timeout_ms: u64,
    pub visible_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub service_json_path: String,
    pub username: String,
    pub model: String,
    // Control keys
    pub support: Option<String>,
    pub seat_key: Option<String>,
    pub project_root: Option<String>,
}

impl Default for OpencodeHttpParams {
    fn default() -> Self {
        Self {
            enabled: true,
            ack_timeout_ms: 8_000,
            followup_ack_timeout_ms: 1_000,
            visible_timeout_ms: 5_000,
            idle_timeout_ms: 30_000,
            service_json_path: String::new(),
            username: "opencode".to_string(),
            model: String::new(),
            support: None,
            seat_key: None,
            project_root: None,
        }
    }
}

/// Parsed `service.json` metadata (password kept strictly internal to calls; manual `Debug` redacts it).
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceJsonInfo {
    pub path: PathBuf,
    pub url: String,
    pub password: String,
    pub version: Option<String>,
    pub pid: Option<i64>,
    pub id: Option<String>,
}

impl std::fmt::Debug for ServiceJsonInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceJsonInfo")
            .field("path", &self.path)
            .field("url", &self.url)
            .field("password", &"[REDACTED]")
            .field("version", &self.version)
            .field("pid", &self.pid)
            .field("id", &self.id)
            .finish()
    }
}

/// Structured error from `read_service_json` (D-048: enum reason only, never password/file contents).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceJsonError {
    pub reason: String,
    pub path: PathBuf,
}

/// Detailed idle result mirroring JS `idle()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpencodeIdleResult {
    pub idle: bool,
    pub source: String,
    pub reason: Option<String>,
}

/// Static metadata for `opencode-http`.
pub fn channel_meta() -> ChannelMeta {
    ChannelMeta {
        name: "opencode-http",
        needs: &[],
    }
}

fn parse_finite_number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite())
}

/// Strict parameter validation (mirrors JS `validateParams`).
pub fn validate_params(params: &Map<String, Value>) -> Result<OpencodeHttpParams, Vec<String>> {
    let mut errors = Vec::new();
    let mut out = OpencodeHttpParams::default();

    for (key, value) in params {
        match key.as_str() {
            "enabled" => match value.as_bool() {
                Some(v) => out.enabled = v,
                None => errors.push("enabled: expected boolean".to_string()),
            },
            "ackTimeoutMs" => match parse_finite_number(value) {
                Some(n) if n < 200.0 => errors.push("ackTimeoutMs: below minimum 200".to_string()),
                Some(n) if n > 30_000.0 => {
                    errors.push("ackTimeoutMs: above maximum 30000".to_string())
                }
                Some(n) => out.ack_timeout_ms = n.round() as u64,
                None => errors.push("ackTimeoutMs: expected number".to_string()),
            },
            "followupAckTimeoutMs" => match parse_finite_number(value) {
                Some(n) if n < 100.0 => {
                    errors.push("followupAckTimeoutMs: below minimum 100".to_string())
                }
                Some(n) if n > 30_000.0 => {
                    errors.push("followupAckTimeoutMs: above maximum 30000".to_string())
                }
                Some(n) => out.followup_ack_timeout_ms = n.round() as u64,
                None => errors.push("followupAckTimeoutMs: expected number".to_string()),
            },
            "visibleTimeoutMs" => match parse_finite_number(value) {
                Some(n) if n < 500.0 => {
                    errors.push("visibleTimeoutMs: below minimum 500".to_string())
                }
                Some(n) if n > 60_000.0 => {
                    errors.push("visibleTimeoutMs: above maximum 60000".to_string())
                }
                Some(n) => out.visible_timeout_ms = n.round() as u64,
                None => errors.push("visibleTimeoutMs: expected number".to_string()),
            },
            "idleTimeoutMs" => match parse_finite_number(value) {
                Some(n) if n < 500.0 => {
                    errors.push("idleTimeoutMs: below minimum 500".to_string())
                }
                Some(n) if n > 300_000.0 => {
                    errors.push("idleTimeoutMs: above maximum 300000".to_string())
                }
                Some(n) => out.idle_timeout_ms = n.round() as u64,
                None => errors.push("idleTimeoutMs: expected number".to_string()),
            },
            "serviceJsonPath" => match value.as_str() {
                Some(s) => out.service_json_path = s.to_string(),
                None => errors.push("serviceJsonPath: expected string".to_string()),
            },
            "username" => match value.as_str() {
                Some(s) => out.username = s.to_string(),
                None => errors.push("username: expected string".to_string()),
            },
            "model" => match value.as_str() {
                Some(s) => out.model = s.to_string(),
                None => errors.push("model: expected string".to_string()),
            },
            "support" => match value.as_str() {
                Some("yes") | Some("no") => out.support = value.as_str().map(str::to_string),
                _ => errors.push("support: expected \"yes\" or \"no\"".to_string()),
            },
            "seatKey" => match value.as_str() {
                Some(s) => out.seat_key = Some(s.to_string()),
                None => errors.push("seatKey: expected string".to_string()),
            },
            "projectRoot" => match value.as_str() {
                Some(s) => out.project_root = Some(s.to_string()),
                None => errors.push("projectRoot: expected string".to_string()),
            },
            other => errors.push(format!("{other}: unknown parameter")),
        }
    }

    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

/// Mirrors JS `resolveServicePath(params)`.
/// Mirrors JS `resolveServicePath(params, env)` (C1431 #16: errors when `HOME` is unset, never falls back to `/root`).
pub fn resolve_service_path(
    params: &OpencodeHttpParams,
    env: &std::collections::BTreeMap<String, String>,
) -> Result<PathBuf, ServiceJsonError> {
    resolve_service_path_with_home(params, env, None)
}

/// Same as [`resolve_service_path`] with optional `ctx.home_dir` fallback.
pub fn resolve_service_path_with_home(
    params: &OpencodeHttpParams,
    env: &std::collections::BTreeMap<String, String>,
    home_dir: Option<&Path>,
) -> Result<PathBuf, ServiceJsonError> {
    let explicit = params.service_json_path.trim();
    if !explicit.is_empty() {
        return Ok(PathBuf::from(explicit));
    }
    let xdg_opt = if env.contains_key("XDG_STATE_HOME") {
        env.get("XDG_STATE_HOME").cloned()
    } else {
        std::env::var("XDG_STATE_HOME").ok()
    };
    if let Some(xdg) = xdg_opt {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join("opencode").join("service.json"));
        }
    }
    let home = home_dir
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| {
            if env.contains_key("HOME") {
                env.get("HOME")
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            } else {
                std::env::var("HOME")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            }
        })
        .ok_or_else(|| ServiceJsonError {
            reason: "home_dir_missing".to_string(),
            path: PathBuf::new(),
        })?;
    Ok(home
        .join(".local")
        .join("state")
        .join("opencode")
        .join("service.json"))
}

/// Mirrors JS `readServiceJson(servicePath)`.
/// D-048: error returns ONLY enum `reason` and `path`, never file text or password.
pub fn read_service_json(service_path: &Path) -> Result<ServiceJsonInfo, ServiceJsonError> {
    let text = fs::read_to_string(service_path).map_err(|_| ServiceJsonError {
        reason: "service_json_missing".to_string(),
        path: service_path.to_path_buf(),
    })?;
    let val: Value = serde_json::from_str(&text).map_err(|_| ServiceJsonError {
        reason: "service_json_invalid".to_string(),
        path: service_path.to_path_buf(),
    })?;
    let Some(obj) = val.as_object() else {
        return Err(ServiceJsonError {
            reason: "service_json_invalid".to_string(),
            path: service_path.to_path_buf(),
        });
    };
    let url = obj
        .get("url")
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .unwrap_or_default();
    let password = obj
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if url.is_empty() || password.is_empty() {
        return Err(ServiceJsonError {
            reason: "service_json_incomplete".to_string(),
            path: service_path.to_path_buf(),
        });
    }
    Ok(ServiceJsonInfo {
        path: service_path.to_path_buf(),
        url,
        password,
        version: obj.get("version").and_then(Value::as_str).map(str::to_string),
        pid: obj.get("pid").and_then(Value::as_i64),
        id: obj.get("id").and_then(Value::as_str).map(str::to_string),
    })
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn basic_auth_header(username: &str, password: &str) -> String {
    format!("Basic {}", base64_encode(format!("{username}:{password}").as_bytes()))
}

fn percent_encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_http_url(base_url: &str) -> Result<(String, String), &'static str> {
    let rest = base_url
        .strip_prefix("http://")
        .ok_or("connect_failed")?;
    let (host_port, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/')),
        None => (rest, ""),
    };
    if host_port.is_empty() {
        return Err("connect_failed");
    }
    Ok((host_port.to_string(), base_path.to_string()))
}

#[derive(Debug)]
enum HttpError {
    ConnectFailed,
    TimeoutAfterWrite,
    ConnectionDroppedAfterWrite,
}

struct HttpResponse {
    status: u16,
    body: String,
}

fn chunked_complete(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let crlf = data[pos..].windows(2).position(|w| w == b"\r\n")?;
        let size_line = String::from_utf8_lossy(&data[pos..pos + crlf]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).ok()?;
        pos += crlf + 2;
        if size == 0 {
            // Need trailing CRLF after 0-chunk (or optional trailers ending with CRLF).
            if data[pos..].len() >= 2 && &data[pos..pos + 2] == b"\r\n" {
                return Some(out);
            }
            if data[pos..].windows(4).any(|w| w == b"\r\n\r\n") {
                return Some(out);
            }
            return None;
        }
        if data.len() < pos + size + 2 {
            return None;
        }
        out.extend_from_slice(&data[pos..pos + size]);
        pos += size + 2;
    }
}

/// Tries all resolved socket addresses in sequence within `timeout` (`C1444` #14: handles
/// `localhost` resolving to both `::1` and `127.0.0.1`).
fn connect_tcp_multi(host_port: &str, timeout: Duration) -> Result<TcpStream, HttpError> {
    let started = Instant::now();
    let addrs: Vec<std::net::SocketAddr> = host_port
        .to_socket_addrs()
        .map_err(|_| HttpError::ConnectFailed)?
        .collect();
    if addrs.is_empty() {
        return Err(HttpError::ConnectFailed);
    }
    for addr in addrs {
        let rem = timeout.saturating_sub(started.elapsed());
        if rem.is_zero() {
            return Err(HttpError::ConnectFailed);
        }
        if let Ok(stream) = TcpStream::connect_timeout(&addr, rem) {
            return Ok(stream);
        }
    }
    Err(HttpError::ConnectFailed)
}

fn http_request(
    base_url: &str,
    method: &str,
    path: &str,
    auth: &str,
    body: Option<&str>,
    timeout_ms: u64,
    stop_after_2xx_headers: bool,
) -> Result<HttpResponse, HttpError> {
    let (host_port, base_path) = parse_http_url(base_url).map_err(|_| HttpError::ConnectFailed)?;
    let timeout = Duration::from_millis(timeout_ms.max(1));
    let started = Instant::now();
    let mut stream = connect_tcp_multi(&host_port, timeout)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let full_path = format!("{base_path}{path}");
    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req = format!(
        "{method} {full_path} HTTP/1.1\r\n\
         Host: {host_port}\r\n\
         Accept: application/json\r\n\
         Authorization: {auth}\r\n\
         Connection: close\r\n"
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .and_then(|_| {
            if !body_bytes.is_empty() {
                stream.write_all(body_bytes)?;
            }
            stream.flush()
        })
        .map_err(|e| {
            if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                HttpError::TimeoutAfterWrite
            } else {
                HttpError::ConnectionDroppedAfterWrite
            }
        })?;

    let mut raw = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut parsed_header: Option<(usize, u16, Option<usize>, bool)> = None;

    loop {
        if let Some((header_end, status, content_length, is_chunked)) = parsed_header {
            let body_raw = &raw[header_end + 4..];
            // C1444 #13: decide non-2xx immediately on response headers without waiting for body;
            // and when `stop_after_2xx_headers` is set (probe / prompt), decide 2xx on headers too.
            if !(200..300).contains(&status)
                || (stop_after_2xx_headers && (200..300).contains(&status))
            {
                let body_text = if is_chunked {
                    chunked_complete(body_raw)
                        .map(|b| String::from_utf8_lossy(&b).to_string())
                        .unwrap_or_default()
                } else if let Some(cl) = content_length {
                    String::from_utf8_lossy(&body_raw[..body_raw.len().min(cl)]).to_string()
                } else {
                    String::from_utf8_lossy(body_raw).to_string()
                };
                return Ok(HttpResponse {
                    status,
                    body: body_text,
                });
            }
            if is_chunked {
                if let Some(decoded) = chunked_complete(body_raw) {
                    return Ok(HttpResponse {
                        status,
                        body: String::from_utf8_lossy(&decoded).to_string(),
                    });
                }
            } else if let Some(cl) = content_length
                && body_raw.len() >= cl
            {
                return Ok(HttpResponse {
                    status,
                    body: String::from_utf8_lossy(&body_raw[..cl]).to_string(),
                });
            }
        }

        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(HttpError::TimeoutAfterWrite);
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&tmp[..n]);
                if parsed_header.is_none()
                    && let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let head = String::from_utf8_lossy(&raw[..header_end]);
                    let status = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|code| code.parse::<u16>().ok())
                        .ok_or(HttpError::ConnectionDroppedAfterWrite)?;
                    let mut content_length = None;
                    let mut is_chunked = false;
                    for line in head.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_length = v.trim().parse::<usize>().ok();
                            } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
                                && v.to_ascii_lowercase().contains("chunked")
                            {
                                is_chunked = true;
                            }
                        }
                    }
                    parsed_header = Some((header_end, status, content_length, is_chunked));
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(HttpError::TimeoutAfterWrite);
            }
            Err(_) => return Err(HttpError::ConnectionDroppedAfterWrite),
        }
    }

    let Some((header_end, status, content_length, is_chunked)) = parsed_header else {
        return Err(HttpError::ConnectionDroppedAfterWrite);
    };
    let body_raw = &raw[header_end + 4..];
    let body_text = if is_chunked {
        decode_chunked(body_raw)
    } else if let Some(cl) = content_length {
        String::from_utf8_lossy(&body_raw[..body_raw.len().min(cl)]).to_string()
    } else {
        String::from_utf8_lossy(body_raw).to_string()
    };

    Ok(HttpResponse {
        status,
        body: body_text,
    })
}

fn decode_chunked(data: &[u8]) -> String {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(crlf) = data[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = String::from_utf8_lossy(&data[pos..pos + crlf]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        pos += crlf + 2;
        if size == 0 {
            break;
        }
        let end = (pos + size).min(data.len());
        out.extend_from_slice(&data[pos..end]);
        pos = (end + 2).min(data.len());
    }
    String::from_utf8_lossy(&out).to_string()
}

fn build_prompt_body(p: &OpencodeHttpParams, text: &str) -> Value {
    let mut body = Map::new();
    body.insert("text".to_string(), Value::String(text.to_string()));
    let model = p.model.trim();
    if !model.is_empty() {
        if let Some(slash) = model.find('/') {
            if slash > 0 && slash < model.len() - 1 {
                body.insert(
                    "model".to_string(),
                    json!({
                        "providerID": &model[..slash],
                        "modelID": &model[slash + 1..],
                    }),
                );
            } else {
                body.insert("model".to_string(), json!({ "modelID": model }));
            }
        } else {
            body.insert("model".to_string(), json!({ "modelID": model }));
        }
    }
    Value::Object(body)
}

fn valid_fresh_id(raw: Option<&str>) -> Option<String> {
    let id = raw?.trim();
    if !id.is_empty() && id != "?" && id != "—" {
        Some(id.to_string())
    } else {
        None
    }
}

fn session_id_of(ctx: &ChannelContext) -> Option<String> {
    // C1444 explicit fields: session ID comes ONLY from `ctx.native_id`, never `ctx.extra`.
    ctx.native_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn event_session_ids(data: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    let mut push_val = |v: Option<&Value>| {
        if let Some(val) = v {
            match val {
                Value::String(s) if !s.trim().is_empty() => ids.push(s.trim().to_string()),
                Value::Number(n) => ids.push(n.to_string()),
                _ => {}
            }
        }
    };
    push_val(data.get("properties").and_then(|p| p.get("sessionID")));
    push_val(data.get("properties").and_then(|p| p.get("sessionId")));
    push_val(data.get("sessionID"));
    push_val(data.get("sessionId"));
    push_val(data.get("payload").and_then(|p| p.get("id")));
    push_val(data.get("payload").and_then(|p| p.get("sessionID")));
    push_val(data.get("payload").and_then(|p| p.get("sessionId")));
    ids
}

fn sse_block_matches(block: &str, target_session_id: &str) -> bool {
    if block.trim().is_empty() {
        return false;
    }
    let mut event_name = String::new();
    let mut data_lines = Vec::new();
    for raw_line in block.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event_name = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            data_lines.push(payload);
        }
    }
    let raw_data = data_lines.join("\n");
    let data: Value = if raw_data.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&raw_data).unwrap_or(Value::Null)
    };
    let from_data = data
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| data.get("event").and_then(Value::as_str))
        .unwrap_or("");
    let is_idle = [event_name.as_str(), from_data]
        .into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .any(|s| s == "session.idle" || s.ends_with(".session.idle"));
    if !is_idle {
        return false;
    }
    event_session_ids(&data)
        .iter()
        .any(|id| id == target_session_id)
}

/// Mirrors JS `idle(ctx, member, params)` subscribing to `GET /api/event` SSE.
pub fn idle_detailed(ctx: &ChannelContext) -> OpencodeIdleResult {
    let p = match validate_params(&ctx.params) {
        Ok(p) => p,
        Err(errs) => {
            return OpencodeIdleResult {
                idle: false,
                source: "opencode-http:invalid_params".to_string(),
                reason: Some(errs.join("; ")),
            };
        }
    };
    if !p.enabled {
        return OpencodeIdleResult {
            idle: false,
            source: "opencode-http:disabled".to_string(),
            reason: None,
        };
    }
    let Some(session_id) = session_id_of(ctx) else {
        return OpencodeIdleResult {
            idle: false,
            source: "opencode-http:missing_session_id".to_string(),
            reason: None,
        };
    };
    let service_path = match resolve_service_path_with_home(&p, &ctx.env, ctx.home_dir.as_deref()) {
        Ok(path) => path,
        Err(err) => {
            return OpencodeIdleResult {
                idle: false,
                source: "opencode-http:service_unavailable".to_string(),
                reason: Some(err.reason),
            };
        }
    };
    let service = match read_service_json(&service_path) {
        Ok(s) => s,
        Err(err) => {
            return OpencodeIdleResult {
                idle: false,
                source: "opencode-http:service_unavailable".to_string(),
                reason: Some(err.reason),
            };
        }
    };
    let Ok((host_port, base_path)) = parse_http_url(&service.url) else {
        return OpencodeIdleResult {
            idle: false,
            source: "opencode-http:connect_failed".to_string(),
            reason: None,
        };
    };

    let timeout = Duration::from_millis(p.idle_timeout_ms.max(1));
    let deadline = Instant::now() + timeout;
    // C1444 #14: try all resolved addresses for localhost in sequence.
    let Ok(mut stream) = connect_tcp_multi(&host_port, timeout) else {
        return OpencodeIdleResult {
            idle: false,
            source: "opencode-http:connect_failed".to_string(),
            reason: None,
        };
    };
    let auth = basic_auth_header(&p.username, &service.password);
    let req = format!(
        "GET {base_path}/api/event HTTP/1.1\r\n\
         Host: {host_port}\r\n\
         Accept: text/event-stream\r\n\
         Authorization: {auth}\r\n\
         Connection: close\r\n\r\n"
    );
    let _ = stream.set_write_timeout(Some(timeout));
    if stream.write_all(req.as_bytes()).and_then(|_| stream.flush()).is_err() {
        return OpencodeIdleResult {
            idle: false,
            source: "opencode-http:connect_failed".to_string(),
            reason: None,
        };
    }

    let drain_sse_blocks = |sse_bytes: &mut Vec<u8>, flush_tail: bool| -> bool {
        loop {
            let pos_lf = sse_bytes.windows(2).position(|w| w == b"\n\n");
            let pos_crlf = sse_bytes.windows(4).position(|w| w == b"\r\n\r\n");
            let next_sep = match (pos_lf, pos_crlf) {
                (Some(a), Some(b)) => {
                    if a <= b {
                        Some((a, 2usize))
                    } else {
                        Some((b, 4usize))
                    }
                }
                (Some(a), None) => Some((a, 2usize)),
                (None, Some(b)) => Some((b, 4usize)),
                (None, None) => None,
            };
            let Some((idx, sep_len)) = next_sep else {
                break;
            };
            let block_bytes: Vec<u8> = sse_bytes.drain(..idx + sep_len).collect();
            let block_str = String::from_utf8_lossy(&block_bytes[..idx]).replace("\r\n", "\n");
            if sse_block_matches(&block_str, &session_id) {
                return true;
            }
        }
        if flush_tail && !sse_bytes.is_empty() {
            let tail_bytes: Vec<u8> = std::mem::take(sse_bytes);
            let block_str = String::from_utf8_lossy(&tail_bytes).replace("\r\n", "\n");
            if sse_block_matches(&block_str, &session_id) {
                return true;
            }
        }
        false
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ChunkState {
        ReadSize,
        ReadData(usize),
        ReadTrailingCrlf,
        Done,
    }

    let mut raw_buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut headers_parsed = false;
    let mut is_chunked = false;
    let mut chunk_state = ChunkState::ReadSize;
    let mut sse_bytes: Vec<u8> = Vec::new();

    loop {
        let now = Instant::now();
        if now >= deadline {
            if drain_sse_blocks(&mut sse_bytes, false) {
                return OpencodeIdleResult {
                    idle: true,
                    source: "opencode-http:sse".to_string(),
                    reason: None,
                };
            }
            return OpencodeIdleResult {
                idle: false,
                source: "opencode-http:sse_timeout".to_string(),
                reason: None,
            };
        }
        let _ = stream.set_read_timeout(Some(deadline.saturating_duration_since(now)));
        match stream.read(&mut tmp) {
            Ok(0) => {
                // Process any buffered events BEFORE declaring EOF (`C1431` #15 + `C1444` #13).
                if drain_sse_blocks(&mut sse_bytes, true) {
                    return OpencodeIdleResult {
                        idle: true,
                        source: "opencode-http:sse".to_string(),
                        reason: None,
                    };
                }
                return OpencodeIdleResult {
                    idle: false,
                    source: "opencode-http:sse_closed".to_string(),
                    reason: None,
                };
            }
            Ok(n) => {
                raw_buf.extend_from_slice(&tmp[..n]);
                if !headers_parsed {
                    let Some(header_end) = raw_buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&raw_buf[..header_end]).to_string();
                    let status = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|c| c.parse::<u16>().ok())
                        .unwrap_or(0);
                    if !(200..300).contains(&status) {
                        return OpencodeIdleResult {
                            idle: false,
                            source: format!("opencode-http:http_{status}"),
                            reason: None,
                        };
                    }
                    is_chunked = head.lines().any(|l| {
                        l.split_once(':')
                            .map(|(k, v)| {
                                k.trim().eq_ignore_ascii_case("transfer-encoding")
                                    && v.to_ascii_lowercase().contains("chunked")
                            })
                            .unwrap_or(false)
                    });
                    raw_buf.drain(..header_end + 4);
                    headers_parsed = true;
                }

                let mut chunked_eof = false;
                if is_chunked {
                    // C1444 #13: incremental streaming chunk decoder — forward available payload
                    // bytes to `sse_bytes` immediately without waiting for chunk end or CRLF.
                    loop {
                        match chunk_state {
                            ChunkState::ReadSize => {
                                let Some(crlf) = raw_buf.windows(2).position(|w| w == b"\r\n")
                                else {
                                    break;
                                };
                                let size_line =
                                    String::from_utf8_lossy(&raw_buf[..crlf]).to_string();
                                let size_hex = size_line.split(';').next().unwrap_or("").trim();
                                let Ok(size) = usize::from_str_radix(size_hex, 16) else {
                                    break;
                                };
                                raw_buf.drain(..crlf + 2);
                                if size == 0 {
                                    chunk_state = ChunkState::Done;
                                    chunked_eof = true;
                                    break;
                                }
                                chunk_state = ChunkState::ReadData(size);
                            }
                            ChunkState::ReadData(rem) => {
                                if raw_buf.is_empty() {
                                    break;
                                }
                                let take = rem.min(raw_buf.len());
                                sse_bytes.extend_from_slice(&raw_buf[..take]);
                                raw_buf.drain(..take);
                                if take == rem {
                                    chunk_state = ChunkState::ReadTrailingCrlf;
                                } else {
                                    chunk_state = ChunkState::ReadData(rem - take);
                                }
                            }
                            ChunkState::ReadTrailingCrlf => {
                                if raw_buf.len() < 2 {
                                    break;
                                }
                                if &raw_buf[..2] == b"\r\n" {
                                    raw_buf.drain(..2);
                                }
                                chunk_state = ChunkState::ReadSize;
                            }
                            ChunkState::Done => {
                                chunked_eof = true;
                                break;
                            }
                        }
                    }
                } else {
                    sse_bytes.extend_from_slice(&raw_buf);
                    raw_buf.clear();
                }

                // Always process buffered SSE events immediately (`C1431` #15 + `C1444` #13).
                if drain_sse_blocks(&mut sse_bytes, chunked_eof) {
                    return OpencodeIdleResult {
                        idle: true,
                        source: "opencode-http:sse".to_string(),
                        reason: None,
                    };
                }
                if chunked_eof {
                    return OpencodeIdleResult {
                        idle: false,
                        source: "opencode-http:sse_closed".to_string(),
                        reason: None,
                    };
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return OpencodeIdleResult {
                    idle: false,
                    source: "opencode-http:sse_timeout".to_string(),
                    reason: None,
                };
            }
            Err(_) => {
                return OpencodeIdleResult {
                    idle: false,
                    source: "opencode-http:connect_failed".to_string(),
                    reason: None,
                };
            }
        }
    }
}

/// Mirrors JS `inject(engine, launchPath, params)` (C1444 #14: absolutize relative `serviceJsonPath`).
pub fn inject_for_launch(
    launch_path: &str,
    params: &Map<String, Value>,
) -> Result<Value, String> {
    if !matches!(launch_path, "panel" | "revive" | "rotate") {
        return Err(format!("invalid_launch_path:{launch_path}"));
    }
    let p = validate_params(params).map_err(|e| format!("invalid_params:{}", e.join("; ")))?;
    let explicit = p.service_json_path.trim();
    let env = if !explicit.is_empty() {
        let abs = codinghub_project::path_util::lexical_resolve(Path::new(explicit));
        json!({ "CODINGHUB_OPENCODE_SERVICE_JSON": abs.to_string_lossy() })
    } else {
        json!({})
    };
    Ok(json!({
        "argv": [],
        "env": env,
        "files": [],
    }))
}

/// Channel implementation for `opencode-http` (owned by `m1c`).
pub struct OpencodeHttpChannel;

impl MailChannel for OpencodeHttpChannel {
    fn meta(&self) -> ChannelMeta {
        channel_meta()
    }

    fn validate_params(&self, params: &Map<String, Value>) -> Result<(), String> {
        validate_params(params)
            .map(|_| ())
            .map_err(|e| e.join("; "))
    }

    fn probe(&self, ctx: &ChannelContext) -> ChannelProbe {
        let p = match validate_params(&ctx.params) {
            Ok(p) => p,
            Err(errs) => {
                return ChannelProbe {
                    available: false,
                    reason: Some("invalid_params".to_string()),
                    details: Some(json!({ "errors": errs })),
                };
            }
        };
        if !p.enabled {
            return ChannelProbe::unavailable("disabled");
        }
        let service_path =
            match resolve_service_path_with_home(&p, &ctx.env, ctx.home_dir.as_deref()) {
                Ok(path) => path,
                Err(err) => {
                    return ChannelProbe {
                        available: false,
                        reason: Some(err.reason),
                        details: Some(json!({ "serviceJsonPath": err.path.to_string_lossy() })),
                    };
                }
            };
        let service = match read_service_json(&service_path) {
            Ok(s) => s,
            Err(err) => {
                return ChannelProbe {
                    available: false,
                    reason: Some(err.reason),
                    details: Some(json!({ "serviceJsonPath": err.path.to_string_lossy() })),
                };
            }
        };
        let auth = basic_auth_header(&p.username, &service.password);
        // C1444 #13: probe decides immediately on response headers without waiting for body.
        match http_request(
            &service.url,
            "GET",
            "/api/config",
            &auth,
            None,
            p.ack_timeout_ms,
            true,
        ) {
            Ok(resp) if resp.status == 401 || resp.status == 403 => ChannelProbe {
                available: false,
                reason: Some("unauthorized".to_string()),
                details: Some(json!({ "url": service.url })),
            },
            Ok(resp) if !(200..300).contains(&resp.status) => ChannelProbe {
                available: false,
                reason: Some(format!("http_{}", resp.status)),
                details: Some(json!({ "url": service.url, "status": resp.status })),
            },
            Ok(resp) => ChannelProbe {
                available: true,
                reason: None,
                details: Some(json!({
                    "url": service.url,
                    "version": service.version,
                    "status": resp.status,
                })),
            },
            Err(HttpError::TimeoutAfterWrite) => ChannelProbe {
                available: false,
                reason: Some("probe_timeout".to_string()),
                details: Some(json!({ "url": service.url })),
            },
            Err(_) => ChannelProbe {
                available: false,
                reason: Some("connect_failed".to_string()),
                details: Some(json!({ "url": service.url })),
            },
        }
    }

    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
        if ctx.payload_kind == crate::channel::PayloadKind::RawCommand {
            return ChannelOutcome::failed("opencode-http", "raw_command_unsupported");
        }
        // C1444 #10 + explicit fields: rotate-first-sentence uses ONLY explicit ChannelContext fields.
        let rotate_first = ctx.is_rotate_first_sentence;
        let fresh_id = if rotate_first {
            valid_fresh_id(ctx.fresh_pre_captured_id.as_deref())
        } else {
            None
        };
        if rotate_first && fresh_id.is_none() {
            return ChannelOutcome::failed(
                "opencode-http",
                "rotate_first_sentence_missing_fresh_id",
            );
        }

        let p = match validate_params(&ctx.params) {
            Ok(p) => p,
            Err(errs) => {
                let mut out = ChannelOutcome::failed("opencode-http", "invalid_params");
                out.details = Some(json!({ "errors": errs }));
                return out;
            }
        };
        if !p.enabled {
            return ChannelOutcome::failed("opencode-http", "disabled");
        }
        if ctx.payload.is_empty() {
            return ChannelOutcome::failed("opencode-http", "empty_text");
        }

        let service_path =
            match resolve_service_path_with_home(&p, &ctx.env, ctx.home_dir.as_deref()) {
                Ok(path) => path,
                Err(err) => return ChannelOutcome::failed("opencode-http", err.reason),
            };
        let service = match read_service_json(&service_path) {
            Ok(s) => s,
            Err(err) => return ChannelOutcome::failed("opencode-http", err.reason),
        };
        let auth = basic_auth_header(&p.username, &service.password);

        let session_id = match fresh_id.or_else(|| session_id_of(ctx)) {
            Some(id) => id,
            None => {
                // Stage 165 D3 + I-380 + C1431 #16 + C1444 explicit fields:
                // cwd comes ONLY from `ctx.cwd` / `ctx.project_root`, never `ctx.extra`.
                let target_dir = ctx
                    .cwd
                    .as_ref()
                    .map(|p| p.to_string_lossy().trim().trim_end_matches('/').to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        ctx.project_root
                            .as_ref()
                            .map(|p| p.to_string_lossy().trim().trim_end_matches('/').to_string())
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or_default();
                if target_dir.is_empty() {
                    return ChannelOutcome::failed("opencode-http", "missing_session_id");
                }

                let mut live_ids = Vec::new();
                if let Ok(resp) = http_request(
                    &service.url,
                    "GET",
                    "/api/session",
                    &auth,
                    None,
                    p.ack_timeout_ms.min(3_000),
                    false,
                ) && (200..300).contains(&resp.status)
                    && let Ok(val) = serde_json::from_str::<Value>(&resp.body)
                {
                    let rows = val
                        .as_array()
                        .or_else(|| val.get("sessions").and_then(Value::as_array));
                    if let Some(rows) = rows {
                        for row in rows {
                            let Some(obj) = row.as_object() else {
                                continue;
                            };
                            let archived = obj
                                .get("time_archived")
                                .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
                                || obj.get("archived").and_then(Value::as_bool) == Some(true)
                                || obj.get("parent_id").is_some_and(|v| !v.is_null());
                            if archived {
                                continue;
                            }
                            if !target_dir.is_empty() {
                                let row_dir = obj
                                    .get("directory")
                                    .or_else(|| obj.get("cwd"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim()
                                    .trim_end_matches('/');
                                if row_dir != target_dir {
                                    continue;
                                }
                            }
                            if let Some(id) = obj
                                .get("id")
                                .or_else(|| obj.get("sessionId"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                live_ids.push(id.to_string());
                            }
                        }
                    }
                }
                let unique: Vec<String> = {
                    let mut seen = HashSet::new();
                    live_ids
                        .into_iter()
                        .filter(|id| seen.insert(id.clone()))
                        .collect()
                };
                if unique.len() > 1 {
                    let mut out =
                        ChannelOutcome::failed("opencode-http", "multiple_live_sessions_in_dir");
                    out.details = Some(json!({
                        "count": unique.len(),
                        "directory": if target_dir.is_empty() { Value::Null } else { Value::String(target_dir) },
                    }));
                    return out;
                }
                if unique.len() == 1 {
                    unique.into_iter().next().unwrap_or_default()
                } else {
                    return ChannelOutcome::failed("opencode-http", "missing_session_id");
                }
            }
        };

        let started = Instant::now();
        let req_path = format!("/api/session/{}/prompt", percent_encode_segment(&session_id));
        let body = build_prompt_body(&p, &ctx.payload).to_string();

        if ctx.is_cancelled() {
            return ChannelOutcome::failed("opencode-http", "cancelled");
        }
        match http_request(
            &service.url,
            "POST",
            &req_path,
            &auth,
            Some(&body),
            ctx.remaining_ms(p.ack_timeout_ms),
            true,
        ) {
            Ok(resp) => {
                let ack_ms = started.elapsed().as_millis() as u64;
                if !(200..300).contains(&resp.status) {
                    let mut out =
                        ChannelOutcome::failed("opencode-http", format!("http_{}", resp.status));
                    out.details = Some(json!({ "status": resp.status }));
                    return out;
                }
                let data: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
                ChannelOutcome::delivered(
                    "opencode-http",
                    Some(json!({
                        "sessionId": session_id,
                        "status": resp.status,
                        "ackMs": ack_ms,
                        "data": data,
                    })),
                )
            }
            Err(HttpError::ConnectFailed) => {
                ChannelOutcome::failed("opencode-http", "connect_failed")
            }
            Err(HttpError::TimeoutAfterWrite) => {
                // Irrevocable: request was already sent over TCP, no ack before timeout!
                let mut out = ChannelOutcome::uncertain("opencode-http", "ack_timeout");
                out.ack = Some(json!({ "sessionId": session_id }));
                out
            }
            Err(HttpError::ConnectionDroppedAfterWrite) => {
                // Irrevocable: request was sent and peer dropped connection before responding!
                let mut out = ChannelOutcome::uncertain("opencode-http", "ack_lost");
                out.ack = Some(json!({ "sessionId": session_id }));
                out
            }
        }
    }

    fn idle(&self, ctx: &ChannelContext) -> Option<bool> {
        Some(idle_detailed(ctx).idle)
    }

    fn inject(&self, ctx: &ChannelContext) -> Result<Option<Value>, String> {
        let launch_path = ctx.launch_path.as_deref().unwrap_or("panel");
        inject_for_launch(launch_path, &ctx.params).map(Some)
    }
}
