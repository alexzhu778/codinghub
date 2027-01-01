//! OpenCode service lifecycle discovery, HTTP/SSE client, and permission/form routes
//! (1:1 port of Ovis `server/opencode-service.ts`).

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use indexmap::IndexMap;
use js_blank::is_js_whitespace;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::OpenCodeRuntimeError;

/// Default HTTP request timeout in milliseconds (`OPENCODE_HTTP_TIMEOUT_MS`).
pub const OPENCODE_HTTP_TIMEOUT_MS: u64 = 1_500;

/// Timeout for command POSTs (`OPENCODE_COMMAND_TIMEOUT_MS`).
pub const OPENCODE_COMMAND_TIMEOUT_MS: u64 = 5_000;

/// How long a verified service record is cached in milliseconds (`VERIFIED_MS`).
pub const VERIFIED_MS: i64 = 5_000;

/// Maximum byte size accepted for `service.json`.
pub const SERVICE_FILE_MAX_BYTES: u64 = 65_536;

/// Default maximum HTTP response body size (1 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Extended maximum HTTP response body size for skills/messages (8 MiB).
pub const LARGE_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Maximum SSE in-memory buffer size before dropping and reconnecting (4 MiB).
pub const SSE_MAX_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of cached `service.json` stat entries.
pub const SERVICE_FILE_CACHE_LIMIT: usize = 16;

/// Maximum number of fields allowed in a question form.
pub const MAX_FORM_FIELDS: usize = 64;

/// Maximum serialized length allowed for a single question form item.
pub const MAX_FORM_ITEM_CHARS: usize = 65_536;

/// Maximum number of strings in permission `resources` or `save` arrays.
pub const MAX_PERMISSION_STRINGS: usize = 64;

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Target platform used for Windows opt-in gating in [`OpenCodeServiceManager::open_code_service`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServicePlatform {
    /// POSIX platforms (Linux, macOS, etc.).
    Unix,
    /// Windows (`win32`).
    Windows,
}

impl ServicePlatform {
    /// Returns the host platform at compile time.
    #[must_use]
    pub const fn current() -> Self {
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(not(windows))]
        {
            Self::Unix
        }
    }
}

/// Result of probing whether a process ID is alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessProbeStatus {
    /// Process exists and is accessible.
    Alive,
    /// Process exists but belongs to another user (`EPERM`).
    PermissionDenied,
    /// Process does not exist.
    Dead,
}

/// Injectable probe for checking whether a PID from `service.json` is still alive.
pub trait ProcessProbe: Send + Sync {
    /// Checks whether `pid` is currently alive.
    fn probe_pid(&self, pid: u64) -> ProcessProbeStatus;
}

/// Default process probe that checks `/proc/<pid>` on Linux without spawning external processes
/// or using `unsafe` syscalls.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessProbe;

impl ProcessProbe for SystemProcessProbe {
    fn probe_pid(&self, pid: u64) -> ProcessProbeStatus {
        if pid == 0 {
            return ProcessProbeStatus::Dead;
        }
        if pid == u64::from(std::process::id()) {
            return ProcessProbeStatus::Alive;
        }
        #[cfg(target_os = "linux")]
        {
            let proc_path = PathBuf::from(format!("/proc/{pid}"));
            if proc_path.exists() {
                ProcessProbeStatus::Alive
            } else {
                ProcessProbeStatus::Dead
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            ProcessProbeStatus::Dead
        }
    }
}

/// Injectable clock returning Unix epoch milliseconds.
pub trait Clock: Send + Sync {
    /// Current time in milliseconds since Unix epoch.
    fn now_ms(&self) -> i64;
}

/// System wall clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }
}

/// HTTP request method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
}

/// Outbound HTTP request passed to [`HttpTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// Full request URL (e.g. `http://127.0.0.1:49374/api/info`).
    pub url: String,
    /// Request path + query component (e.g. `/api/info`).
    pub path: String,
    /// HTTP method (`GET` or `POST`).
    pub method: HttpMethod,
    /// HTTP headers (e.g. `Authorization`, `Content-Type`, `Accept`).
    pub headers: BTreeMap<String, String>,
    /// Optional request body (JSON string for POST).
    pub body: Option<String>,
    /// Timeout in milliseconds.
    pub timeout_ms: u64,
    /// Maximum response body bytes to buffer (ignored for POST or non-2xx).
    pub max_bytes: usize,
    /// Whether the caller has cancelled/aborted the request.
    pub aborted: bool,
    /// Whether redirects must be rejected rather than followed (always `false` here).
    pub follow_redirects: bool,
    /// Whether proxy env vars must be bypassed (always `true` here).
    pub bypass_proxy: bool,
}

/// HTTP response returned by [`HttpTransport::request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP status code (e.g. 200, 204, 307, 404, 409, 500).
    pub status: u16,
    /// UTF-8 response body (empty for POST or non-2xx responses).
    pub body: String,
}

/// Chunk yielded by an [`SseStream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseChunk {
    /// UTF-8 data chunk from the SSE stream.
    Data(String),
    /// Stream ended cleanly.
    End,
    /// Stream failed or was aborted.
    Error(String),
}

/// Injectable SSE stream handle returned by [`HttpTransport::open_event_stream`].
pub trait SseStream: Send {
    /// HTTP status code returned by the `/api/event` endpoint.
    fn status_code(&self) -> u16;

    /// Reads the next chunk from the stream.
    fn next_chunk(&mut self) -> SseChunk;

    /// Destroys/closes the underlying connection.
    fn close(&mut self) {}
}

/// Injectable HTTP & SSE transport abstraction (zero network access in library tests).
pub trait HttpTransport: Send + Sync {
    /// Executes a single HTTP request without following redirects or using proxies.
    fn request(&self, req: &HttpRequest) -> Result<HttpResponse, OpenCodeRuntimeError>;

    /// Executes a POST command where `may_write` is consulted once connected, right before bytes
    /// are transmitted.
    fn post_command(
        &self,
        req: &HttpRequest,
        may_write: &mut dyn FnMut() -> bool,
    ) -> OpenCodeCommandAnswer {
        if req.aborted || !may_write() {
            return OpenCodeCommandAnswer::Unsent;
        }
        match self.request(req) {
            Ok(resp) => OpenCodeCommandAnswer::Status(resp.status),
            Err(_) => OpenCodeCommandAnswer::Unknown,
        }
    }

    /// Opens an SSE event stream for `GET /api/event`.
    fn open_event_stream(
        &self,
        req: &HttpRequest,
    ) -> Result<Box<dyn SseStream>, OpenCodeRuntimeError>;
}

/// Parsed OpenCode service configuration from `service.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeServiceConfig {
    /// Normalized origin URL (e.g. `http://127.0.0.1:49374` or `http://[::1]:49374`).
    #[serde(rename = "baseUrl")]
    pub base_url: String,
    /// TCP port number (`1..=65535`).
    pub port: u16,
    /// Service process ID.
    pub pid: u64,
    /// Basic-auth password.
    pub password: String,
    /// Optional OpenCode version recorded in `service.json` (checked against `/api/info`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Verified OpenCode service handle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeService {
    /// Configuration read from `service.json`.
    pub config: OpenCodeServiceConfig,
    /// Version confirmed by `/api/info`.
    pub version: String,
}

/// Select/multiselect option inside an [`OpenCodeFormField`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeFormFieldOption {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Single field in an [`OpenCodeFormInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeFormField {
    pub key: String,
    #[serde(rename = "type")]
    pub field_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<OpenCodeFormFieldOption>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom: Option<bool>,
}

/// Pending question form returned by `GET /api/session/{id}/form`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenCodeFormInfo {
    pub id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
    pub fields: Vec<OpenCodeFormField>,
}

/// Command entry returned by `GET /api/command`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeCommandInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Skill entry returned by `GET /api/skill`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeSkillInfo {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub path: String,
}

/// Combined command and skill catalog for one directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeCatalog {
    pub commands: Vec<OpenCodeCommandInfo>,
    pub skills: Vec<OpenCodeSkillInfo>,
}

/// Parsed SSE event block from `GET /api/event`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenCodeEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    pub data: Map<String, Value>,
}

/// Outcome of posting a command (`run_opencode_command` / `compact_opencode_session`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OpenCodeCommandAnswer {
    /// HTTP response status received.
    Status(u16),
    /// Connection never opened or `may_write()` returned false; nothing reached OpenCode.
    #[serde(rename = "unsent")]
    Unsent,
    /// Connection opened and bytes were written, but no response came back.
    #[serde(rename = "unknown")]
    Unknown,
}

/// Result of replying to a form or permission request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeReplyResult {
    pub ok: bool,
    pub status: u16,
}

/// Tool call source reference on an [`OpenCodePermissionRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodePermissionSource {
    #[serde(rename = "messageID")]
    pub message_id: String,
    #[serde(rename = "callID")]
    pub call_id: String,
}

/// Pending permission request returned by `GET /api/session/{id}/permission`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenCodePermissionRequest {
    pub id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub action: String,
    pub resources: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<OpenCodePermissionSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Map<String, Value>>,
}

/// User decision for a pending permission request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenCodePermissionDecision {
    Once,
    Always,
    Reject,
}

/// Form answer value: either a single string or a list of strings (multiselect).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OpenCodeFormAnswerValue {
    Single(String),
    Multiple(Vec<String>),
}

/// Resolves the OpenCode state directory from `XDG_STATE_HOME` or `home/.local/state`.
#[must_use]
pub fn opencode_state_dir(env: &BTreeMap<String, String>, home: &Path) -> PathBuf {
    match env.get("XDG_STATE_HOME") {
        Some(xdg) if !xdg.is_empty() => PathBuf::from(xdg).join("opencode"),
        _ => home.join(".local").join("state").join("opencode"),
    }
}

/// Formats the HTTP `Authorization: Basic ...` header for OpenCode (`opencode:<password>`).
#[must_use]
pub fn opencode_auth_header(password: &str) -> String {
    let raw = format!("opencode:{password}");
    format!("Basic {}", BASE64_STANDARD.encode(raw.as_bytes()))
}

/// ECMAScript-compatible `encodeURIComponent`.
#[must_use]
pub fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unescaped = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unescaped {
            out.push(char::from(byte));
        } else {
            out.push('%');
            let hi = (byte >> 4) & 0x0f;
            let lo = byte & 0x0f;
            out.push(hex_upper(hi));
            out.push(hex_upper(lo));
        }
    }
    out
}

const fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

/// Parses and validates a trusted loopback OpenCode service URL (`http://127.0.0.1[:port]` or
/// `http://[::1][:port]` with no userinfo).
///
/// Returns `(origin, port)` matching WHATWG `new URL(url)` normalization.
pub fn parse_service_url(raw: &str) -> Result<(String, u16), OpenCodeRuntimeError> {
    let trimmed = raw.trim_matches(|c: char| c <= '\u{0020}');
    let rest = if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"http://"))
    {
        &trimmed[7..]
    } else {
        return Err(OpenCodeRuntimeError::UntrustedServiceUrl(raw.to_string()));
    };

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(OpenCodeRuntimeError::UntrustedServiceUrl(raw.to_string()));
    }

    let (host, port_str) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(close_idx) = after_bracket.find(']') else {
            return Err(OpenCodeRuntimeError::UntrustedServiceUrl(raw.to_string()));
        };
        let ipv6 = &after_bracket[..close_idx];
        let after = &after_bracket[close_idx + 1..];
        let canonical_host = if ipv6 == "::1" {
            "[::1]"
        } else {
            return Err(OpenCodeRuntimeError::UntrustedServiceUrl(raw.to_string()));
        };
        let port_part = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(p)
        } else {
            return Err(OpenCodeRuntimeError::UntrustedServiceUrl(raw.to_string()));
        };
        (canonical_host, port_part)
    } else {
        let (host_part, port_part) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if host_part != "127.0.0.1" {
            return Err(OpenCodeRuntimeError::UntrustedServiceUrl(raw.to_string()));
        }
        ("127.0.0.1", port_part)
    };

    let port: u16 = match port_str {
        None | Some("") => 80,
        Some(p) => {
            if !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(OpenCodeRuntimeError::UntrustedServiceUrl(raw.to_string()));
            }
            let parsed = p
                .parse::<u16>()
                .map_err(|_| OpenCodeRuntimeError::UntrustedServiceUrl(raw.to_string()))?;
            if parsed == 0 {
                return Err(OpenCodeRuntimeError::UntrustedServiceUrl(raw.to_string()));
            }
            parsed
        }
    };

    let origin = if port == 80 {
        format!("http://{host}")
    } else {
        format!("http://{host}:{port}")
    };
    Ok((origin, port))
}

fn json_safe_positive_int(value: &Value) -> Option<u64> {
    if let Some(u) = value.as_u64() {
        return (u > 0 && u <= MAX_SAFE_INTEGER).then_some(u);
    }
    if let Some(f) = value.as_f64()
        && f.is_finite()
        && f > 0.0
        && f <= (MAX_SAFE_INTEGER as f64)
        && f.fract() == 0.0
    {
        return Some(f as u64);
    }
    None
}

fn json_valid_port(value: &Value) -> Option<u16> {
    let n = json_safe_positive_int(value)?;
    if n <= u64::from(u16::MAX) {
        u16::try_from(n).ok()
    } else {
        None
    }
}

/// Reads and validates `<state_dir>/service.json`, returning a typed error on failure.
pub fn read_opencode_service_result(
    state_dir: &Path,
    probe: &dyn ProcessProbe,
) -> Result<OpenCodeServiceConfig, OpenCodeRuntimeError> {
    let path = state_dir.join("service.json");
    let meta = std::fs::metadata(&path)?;
    if !meta.file_type().is_file() {
        return Err(OpenCodeRuntimeError::NotRegularFile { path });
    }
    if meta.len() > SERVICE_FILE_MAX_BYTES {
        return Err(OpenCodeRuntimeError::ServiceFileTooLarge {
            size: meta.len(),
            max_bytes: SERVICE_FILE_MAX_BYTES,
        });
    }

    let file = File::open(&path)?;
    let fmeta = file.metadata()?;
    if !fmeta.file_type().is_file() {
        return Err(OpenCodeRuntimeError::NotRegularFile { path });
    }
    if fmeta.len() > SERVICE_FILE_MAX_BYTES {
        return Err(OpenCodeRuntimeError::ServiceFileTooLarge {
            size: fmeta.len(),
            max_bytes: SERVICE_FILE_MAX_BYTES,
        });
    }

    let mut bytes = Vec::new();
    file.take(SERVICE_FILE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if (bytes.len() as u64) > SERVICE_FILE_MAX_BYTES {
        return Err(OpenCodeRuntimeError::ServiceFileTooLarge {
            size: bytes.len() as u64,
            max_bytes: SERVICE_FILE_MAX_BYTES,
        });
    }

    let raw = String::from_utf8(bytes)
        .map_err(|e| OpenCodeRuntimeError::InvalidServiceConfig(e.to_string()))?;
    parse_service_config_json(&raw, probe)
}

/// Parses `service.json` content and verifies the PID via `probe`.
pub fn parse_service_config_json(
    raw: &str,
    probe: &dyn ProcessProbe,
) -> Result<OpenCodeServiceConfig, OpenCodeRuntimeError> {
    let parsed: Value = serde_json::from_str(raw)?;
    let Some(obj) = parsed.as_object() else {
        return Err(OpenCodeRuntimeError::InvalidServiceConfig(
            "service.json root must be an object".to_string(),
        ));
    };

    let pid = obj
        .get("pid")
        .and_then(json_safe_positive_int)
        .ok_or_else(|| {
            OpenCodeRuntimeError::InvalidServiceConfig("missing or invalid pid".to_string())
        })?;
    let password = obj
        .get("password")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            OpenCodeRuntimeError::InvalidServiceConfig("missing or invalid password".to_string())
        })?
        .to_string();

    let version = match obj.get("version") {
        None => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(_) => {
            return Err(OpenCodeRuntimeError::InvalidServiceConfig(
                "version must be a non-empty string when present".to_string(),
            ));
        }
    };

    match probe.probe_pid(pid) {
        ProcessProbeStatus::Alive | ProcessProbeStatus::PermissionDenied => {}
        ProcessProbeStatus::Dead => {
            return Err(OpenCodeRuntimeError::ProcessNotRunning { pid });
        }
    }

    let (base_url, resolved_port) = if let Some(url_val) = obj.get("url") {
        let Some(url_str) = url_val.as_str() else {
            return Err(OpenCodeRuntimeError::UntrustedServiceUrl(
                url_val.to_string(),
            ));
        };
        parse_service_url(url_str)?
    } else if let Some(port_val) = obj.get("port") {
        let port = json_valid_port(port_val).ok_or_else(|| {
            OpenCodeRuntimeError::InvalidServiceConfig("invalid port".to_string())
        })?;
        (format!("http://127.0.0.1:{port}"), port)
    } else {
        return Err(OpenCodeRuntimeError::InvalidServiceConfig(
            "missing url and port".to_string(),
        ));
    };

    Ok(OpenCodeServiceConfig {
        base_url,
        port: resolved_port,
        pid,
        password,
        version,
    })
}

/// Convenience wrapper matching TS `readOpenCodeService(...) -> OpenCodeServiceConfig | null`.
#[must_use]
pub fn read_opencode_service(
    state_dir: &Path,
    probe: &dyn ProcessProbe,
) -> Option<OpenCodeServiceConfig> {
    read_opencode_service_result(state_dir, probe).ok()
}

fn build_request(
    config: &OpenCodeServiceConfig,
    path: &str,
    body: Option<String>,
    max_bytes: usize,
    timeout_ms: u64,
    aborted: bool,
) -> HttpRequest {
    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".to_string(),
        opencode_auth_header(&config.password),
    );
    if body.is_some() {
        headers.insert("Content-Type".to_string(), "application/json".to_string());
    }
    let url = format!("{}{}", config.base_url.trim_end_matches('/'), path);
    HttpRequest {
        url,
        path: path.to_string(),
        method: if body.is_some() {
            HttpMethod::Post
        } else {
            HttpMethod::Get
        },
        headers,
        body,
        timeout_ms,
        max_bytes,
        aborted,
        follow_redirects: false,
        bypass_proxy: true,
    }
}

fn get_json(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    path: &str,
    aborted: bool,
    max_bytes: usize,
) -> Result<Value, OpenCodeRuntimeError> {
    if aborted {
        return Err(OpenCodeRuntimeError::RequestAborted);
    }
    let req = build_request(
        config,
        path,
        None,
        max_bytes,
        OPENCODE_HTTP_TIMEOUT_MS,
        aborted,
    );
    let resp = transport.request(&req)?;
    if !(200..300).contains(&resp.status) {
        return Err(OpenCodeRuntimeError::HttpStatus {
            status: resp.status,
            path: path.to_string(),
        });
    }
    if resp.body.len() > max_bytes {
        return Err(OpenCodeRuntimeError::ResponseTooLarge {
            bytes: resp.body.len(),
            max_bytes,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

/// Validates and filters pending question forms from `GET /api/session/{id}/form`.
pub fn list_pending_question_forms(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    session_id: &str,
    aborted: bool,
) -> Option<Vec<OpenCodeFormInfo>> {
    let path = format!("/api/session/{}/form", encode_uri_component(session_id));
    let body = get_json(
        transport,
        config,
        &path,
        aborted,
        DEFAULT_MAX_RESPONSE_BYTES,
    )
    .ok()?;
    Some(filter_question_forms(&body, session_id))
}

/// Pure validator/filter for `listPendingQuestionForms` JSON response payloads.
#[must_use]
pub fn filter_question_forms(body: &Value, session_id: &str) -> Vec<OpenCodeFormInfo> {
    let items: &[Value] = if let Some(arr) = body.as_array() {
        arr
    } else if let Some(arr) = body
        .as_object()
        .and_then(|o| o.get("data"))
        .and_then(Value::as_array)
    {
        arr
    } else {
        return Vec::new();
    };

    let mut result = Vec::new();
    for item in items {
        if let Some(form) = validate_question_form(item, session_id) {
            result.push(form);
        }
    }
    result
}

fn validate_question_form(item: &Value, session_id: &str) -> Option<OpenCodeFormInfo> {
    let obj = item.as_object()?;
    let id = obj.get("id")?.as_str()?;
    let form_session = obj.get("sessionID")?.as_str()?;
    if form_session != session_id {
        return None;
    }
    let title = obj.get("title")?.as_str()?;
    let fields_val = obj.get("fields")?.as_array()?;
    if fields_val.len() > MAX_FORM_FIELDS {
        return None;
    }
    let serialized = serde_json::to_string(item).ok()?;
    if serialized.encode_utf16().count() > MAX_FORM_ITEM_CHARS {
        return None;
    }

    let mut keys = HashSet::with_capacity(fields_val.len());
    let mut fields = Vec::with_capacity(fields_val.len());
    for field_val in fields_val {
        let fobj = field_val.as_object()?;
        let key = fobj.get("key")?.as_str()?;
        if key.is_empty() || !keys.insert(key.to_string()) {
            return None;
        }
        let field_type = fobj.get("type")?.as_str()?;
        if !matches!(field_type, "string" | "select" | "multiselect") {
            return None;
        }
        let ftitle = match fobj.get("title") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return None,
        };
        let fdesc = match fobj.get("description") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return None,
        };
        let fcustom = match fobj.get("custom") {
            None => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => return None,
        };
        let frequired = fobj.get("required").and_then(Value::as_bool);
        let foptions = match fobj.get("options") {
            None => None,
            Some(Value::Array(arr)) => {
                let mut opts = Vec::with_capacity(arr.len());
                for opt_val in arr {
                    let oobj = opt_val.as_object()?;
                    let value = oobj.get("value")?.as_str()?.to_string();
                    let label = oobj.get("label")?.as_str()?.to_string();
                    let description = match oobj.get("description") {
                        None => None,
                        Some(Value::String(s)) => Some(s.clone()),
                        Some(_) => return None,
                    };
                    opts.push(OpenCodeFormFieldOption {
                        value,
                        label,
                        description,
                    });
                }
                Some(opts)
            }
            Some(_) => return None,
        };
        fields.push(OpenCodeFormField {
            key: key.to_string(),
            field_type: field_type.to_string(),
            title: ftitle,
            description: fdesc,
            required: frequired,
            options: foptions,
            custom: fcustom,
        });
    }

    let meta = obj.get("metadata").and_then(Value::as_object)?;
    if meta.get("kind").and_then(Value::as_str) != Some("question") {
        return None;
    }

    Some(OpenCodeFormInfo {
        id: id.to_string(),
        session_id: form_session.to_string(),
        title: title.to_string(),
        metadata: Some(meta.clone()),
        fields,
    })
}

/// Verifies `/api/info` matches the PID (and optional version) recorded in `config`.
pub fn verify_opencode_service(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    aborted: bool,
) -> Option<String> {
    let val = get_json(
        transport,
        config,
        "/api/info",
        aborted,
        DEFAULT_MAX_RESPONSE_BYTES,
    )
    .ok()?;
    let info = val.as_object()?;
    let info_pid = info.get("pid").and_then(json_safe_positive_int)?;
    if info_pid != config.pid {
        return None;
    }
    let version = info
        .get("version")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    if let Some(expected) = config.version.as_deref()
        && version != expected
    {
        return None;
    }
    Some(version.to_string())
}

#[derive(Debug, Clone)]
struct VerifiedCacheEntry {
    config: OpenCodeServiceConfig,
    until_ms: i64,
    service: OpenCodeService,
}

#[derive(Debug, Clone)]
struct FileCacheEntry {
    stamp: String,
    config: Option<OpenCodeServiceConfig>,
}

/// Stateful OpenCode service discovery manager holding the 5s verification cache and 16-entry
/// `service.json` stat cache (matching module-level state in `opencode-service.ts`).
pub struct OpenCodeServiceManager {
    /// Optional default `stateDir` override (`openCodeServiceOptions.stateDir`).
    pub state_dir_override: Option<PathBuf>,
    /// Platform used for Windows gating.
    pub platform: ServicePlatform,
    verified: Option<VerifiedCacheEntry>,
    files: IndexMap<PathBuf, FileCacheEntry>,
}

impl Default for OpenCodeServiceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenCodeServiceManager {
    /// Creates a new manager with the current platform and empty caches.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state_dir_override: None,
            platform: ServicePlatform::current(),
            verified: None,
            files: IndexMap::new(),
        }
    }

    /// Creates a new manager targeting a specific platform (e.g. for testing Windows gating).
    #[must_use]
    pub fn with_platform(platform: ServicePlatform) -> Self {
        Self {
            state_dir_override: None,
            platform,
            verified: None,
            files: IndexMap::new(),
        }
    }

    /// Clears the verified-service cache (`forgetOpenCodeService`).
    pub fn forget_opencode_service(&mut self) {
        self.verified = None;
    }

    /// Clears both verification and stat caches.
    pub fn clear_all_caches(&mut self) {
        self.verified = None;
        self.files.clear();
    }

    /// Returns the unverified version recorded in `service.json` (`openCodeInstalledVersion`).
    #[must_use]
    pub fn opencode_installed_version(
        &self,
        state_dir: Option<&Path>,
        default_dir: &Path,
        probe: &dyn ProcessProbe,
    ) -> Option<String> {
        let dir = state_dir
            .or(self.state_dir_override.as_deref())
            .unwrap_or(default_dir);
        read_opencode_service(dir, probe).and_then(|c| c.version)
    }

    /// Discovers and verifies the running OpenCode service (`openCodeService`).
    #[allow(clippy::too_many_arguments)]
    pub fn open_code_service(
        &mut self,
        state_dir: Option<&Path>,
        default_dir: &Path,
        transport: &dyn HttpTransport,
        probe: &dyn ProcessProbe,
        clock: &dyn Clock,
        on_windows: bool,
        aborted: bool,
    ) -> Option<OpenCodeService> {
        if self.platform == ServicePlatform::Windows && !on_windows {
            return None;
        }
        let dir = state_dir
            .map(Path::to_path_buf)
            .or_else(|| self.state_dir_override.clone())
            .unwrap_or_else(|| default_dir.to_path_buf());
        let config = self.service_file(&dir, probe)?;
        let now = clock.now_ms();
        if let Some(entry) = &self.verified
            && entry.config == config
            && entry.until_ms > now
        {
            return Some(entry.service.clone());
        }
        let version = verify_opencode_service(transport, &config, aborted)?;
        let service = OpenCodeService {
            config: config.clone(),
            version,
        };
        self.verified = Some(VerifiedCacheEntry {
            config,
            until_ms: clock.now_ms().saturating_add(VERIFIED_MS),
            service: service.clone(),
        });
        Some(service)
    }

    fn service_file(
        &mut self,
        state_dir: &Path,
        probe: &dyn ProcessProbe,
    ) -> Option<OpenCodeServiceConfig> {
        let path = state_dir.join("service.json");
        let stamp = match file_stat_stamp(&path) {
            Some(s) => s,
            None => {
                self.files.shift_remove(&path);
                return None;
            }
        };
        if let Some(known) = self.files.get(&path)
            && known.stamp == stamp
        {
            return known.config.clone();
        }
        let config = read_opencode_service(state_dir, probe);
        self.files.shift_remove(&path);
        self.files.insert(
            path,
            FileCacheEntry {
                stamp,
                config: config.clone(),
            },
        );
        if self.files.len() > SERVICE_FILE_CACHE_LIMIT {
            self.files.shift_remove_index(0);
        }
        config
    }
}

fn file_stat_stamp(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some(format!(
            "{}:{}:{}:{mtime_ms}",
            meta.dev(),
            meta.ino(),
            meta.len()
        ))
    }
    #[cfg(not(unix))]
    {
        Some(format!("0:0:{}:{mtime_ms}", meta.len()))
    }
}

/// Returns `Some("2")` when `argv` contains an OpenCode 2-only flag (`--standalone`, `--server`,
/// or `--server=...`) before `--` (`openCodeFlagVersion`).
#[must_use]
pub fn opencode_flag_version(argv: &[String]) -> Option<&'static str> {
    let end = argv.iter().position(|w| w == "--").unwrap_or(argv.len());
    if end <= 1 {
        return None;
    }
    let flags = &argv[1..end];
    if flags
        .iter()
        .any(|word| word == "--standalone" || word == "--server" || word.starts_with("--server="))
    {
        Some("2")
    } else {
        None
    }
}

/// Returns whether the OpenCode service holds `session_id` (`openCodeHasSession`).
#[must_use]
pub fn opencode_has_session(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    session_id: &str,
    aborted: bool,
) -> bool {
    let path = format!("/api/session/{}", encode_uri_component(session_id));
    let Ok(val) = get_json(
        transport,
        config,
        &path,
        aborted,
        DEFAULT_MAX_RESPONSE_BYTES,
    ) else {
        return false;
    };
    val.as_object()
        .and_then(|o| o.get("data"))
        .and_then(Value::as_object)
        .and_then(|d| d.get("id"))
        .and_then(Value::as_str)
        == Some(session_id)
}

fn location_query(directory: &str) -> String {
    format!(
        "location%5Bdirectory%5D={}",
        encode_uri_component(directory)
    )
}

fn listed_for_directory<'a>(body: &'a Value, directory: &str) -> Option<&'a Vec<Value>> {
    let envelope = body.as_object()?;
    let data = envelope.get("data")?.as_array()?;
    let loc_dir = envelope
        .get("location")
        .and_then(Value::as_object)
        .and_then(|l| l.get("directory"))
        .and_then(Value::as_str)?;
    (loc_dir == directory).then_some(data)
}

/// Fetches `GET /api/command` and `GET /api/skill` for `directory` (`listOpenCodeCatalog`).
#[must_use]
pub fn list_opencode_catalog(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    directory: &str,
    aborted: bool,
) -> Option<OpenCodeCatalog> {
    let query = location_query(directory);
    let command_body = get_json(
        transport,
        config,
        &format!("/api/command?{query}"),
        aborted,
        DEFAULT_MAX_RESPONSE_BYTES,
    )
    .ok()?;
    let skill_body = get_json(
        transport,
        config,
        &format!("/api/skill?{query}"),
        aborted,
        LARGE_MAX_RESPONSE_BYTES,
    )
    .ok()?;
    parse_opencode_catalog(&command_body, &skill_body, directory)
}

/// Pure parser for `listOpenCodeCatalog` responses.
#[must_use]
pub fn parse_opencode_catalog(
    command_body: &Value,
    skill_body: &Value,
    directory: &str,
) -> Option<OpenCodeCatalog> {
    let command_items = listed_for_directory(command_body, directory)?;
    let skill_items = listed_for_directory(skill_body, directory)?;
    if skill_items.is_empty() {
        return None;
    }

    let mut commands = Vec::new();
    for item in command_items {
        let Some(row) = item.as_object() else {
            continue;
        };
        let Some(name) = row.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let description = match row.get("description") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => continue,
        };
        commands.push(OpenCodeCommandInfo {
            name: name.to_string(),
            description,
        });
    }

    let mut skills = Vec::new();
    for item in skill_items {
        let Some(row) = item.as_object() else {
            continue;
        };
        let Some(id) = row.get("id").and_then(Value::as_str) else {
            continue;
        };
        if id.is_empty() || id.chars().any(is_js_whitespace) {
            continue;
        }
        let Some(name) = row.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(path) = row.get("path").and_then(Value::as_str) else {
            continue;
        };
        let description = match row.get("description") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => continue,
        };
        skills.push(OpenCodeSkillInfo {
            id: id.to_string(),
            name: name.to_string(),
            description,
            path: path.to_string(),
        });
    }

    Some(OpenCodeCatalog { commands, skills })
}

/// Parses one SSE block from `GET /api/event` (`parseOpenCodeEvent`).
#[must_use]
pub fn parse_opencode_event(block: &str) -> Option<OpenCodeEvent> {
    let mut lines = Vec::new();
    for raw_line in block.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(after) = line.strip_prefix("data:") {
            let stripped = after.strip_prefix(' ').unwrap_or(after);
            lines.push(stripped);
        }
    }
    if lines.is_empty() {
        return None;
    }
    let data_str = lines.join("\n");
    if data_str.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(&data_str).ok()?;
    let event = parsed.as_object()?;
    let event_type = event.get("type")?.as_str()?.to_string();
    let created = event
        .get("created")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite());
    let directory = event
        .get("location")
        .and_then(Value::as_object)
        .and_then(|l| l.get("directory"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let data = event
        .get("data")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    Some(OpenCodeEvent {
        event_type,
        created,
        directory,
        data,
    })
}

/// Callbacks invoked by [`OpenCodeEventSubscription`].
pub trait OpenCodeEventHandler {
    /// Called when an SSE connection opens with HTTP 200.
    fn on_open(&mut self);
    /// Called for each parsed [`OpenCodeEvent`].
    fn on_event(&mut self, event: OpenCodeEvent);
    /// Called when an open SSE connection closes or overflows its buffer.
    fn on_close(&mut self);
}

/// Computes the reconnect backoff delay in ms for `attempt` (`min(30_000, 500 * 2^min(attempt, 6))`).
#[must_use]
pub const fn sse_reconnect_delay_ms(attempt: u32) -> u64 {
    let exp = if attempt > 6 { 6 } else { attempt };
    let delay = 500_u64 << exp;
    if delay > 30_000 { 30_000 } else { delay }
}

/// Deterministic, transport-injected SSE event subscription state machine matching
/// `subscribeOpenCodeEvents`.
pub struct OpenCodeEventSubscription<'a> {
    transport: &'a dyn HttpTransport,
    config: OpenCodeServiceConfig,
    closed: bool,
    attempt: u32,
    pending_backoff_ms: Option<u64>,
    current: Option<Box<dyn SseStream>>,
    open: bool,
    buffer: String,
}

impl<'a> OpenCodeEventSubscription<'a> {
    /// Creates a new subscription and initiates the first connection attempt.
    pub fn connect(
        transport: &'a dyn HttpTransport,
        config: OpenCodeServiceConfig,
        handler: &mut dyn OpenCodeEventHandler,
    ) -> Self {
        let mut sub = Self {
            transport,
            config,
            closed: false,
            attempt: 0,
            pending_backoff_ms: None,
            current: None,
            open: false,
            buffer: String::new(),
        };
        sub.try_connect(handler);
        sub
    }

    /// Returns the scheduled reconnect delay in ms if waiting to reconnect.
    #[must_use]
    pub const fn pending_backoff_ms(&self) -> Option<u64> {
        self.pending_backoff_ms
    }

    /// Returns whether the subscription has been closed.
    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Advances the subscription by one step: either reconnects if waiting on backoff, or reads
    /// the next chunk from the active SSE stream.
    ///
    /// Returns `true` if work was performed, or `false` if closed.
    pub fn step(&mut self, handler: &mut dyn OpenCodeEventHandler) -> bool {
        if self.closed {
            return false;
        }
        if self.current.is_none() {
            self.pending_backoff_ms = None;
            self.try_connect(handler);
            return true;
        }
        let chunk = match self.current.as_mut() {
            Some(stream) => stream.next_chunk(),
            None => return false,
        };
        match chunk {
            SseChunk::Data(text) => {
                self.buffer.push_str(&text);
                if self.buffer.len() > SSE_MAX_BUFFER_BYTES {
                    self.drop_stream(handler);
                    return true;
                }
                while let Some((end, sep_len)) = find_sse_block_separator(&self.buffer) {
                    let block = self.buffer[..end].to_string();
                    self.buffer.drain(..end + sep_len);
                    if let Some(event) = parse_opencode_event(&block) {
                        handler.on_event(event);
                    }
                }
                true
            }
            SseChunk::End | SseChunk::Error(_) => {
                self.drop_stream(handler);
                true
            }
        }
    }

    /// Closes the subscription and destroys any active stream.
    pub fn close(&mut self) {
        self.closed = true;
        self.pending_backoff_ms = None;
        if let Some(mut stream) = self.current.take() {
            stream.close();
        }
        self.open = false;
        self.buffer.clear();
    }

    fn try_connect(&mut self, handler: &mut dyn OpenCodeEventHandler) {
        if self.closed {
            return;
        }
        self.open = false;
        self.buffer.clear();
        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_string(),
            opencode_auth_header(&self.config.password),
        );
        headers.insert("Accept".to_string(), "text/event-stream".to_string());
        let req = HttpRequest {
            url: format!("{}/api/event", self.config.base_url.trim_end_matches('/')),
            path: "/api/event".to_string(),
            method: HttpMethod::Get,
            headers,
            body: None,
            timeout_ms: 0,
            max_bytes: SSE_MAX_BUFFER_BYTES,
            aborted: false,
            follow_redirects: false,
            bypass_proxy: true,
        };
        match self.transport.open_event_stream(&req) {
            Ok(mut stream) => {
                if stream.status_code() != 200 {
                    stream.close();
                    self.schedule_reconnect();
                    return;
                }
                self.open = true;
                self.attempt = 0;
                self.current = Some(stream);
                handler.on_open();
            }
            Err(_) => {
                self.schedule_reconnect();
            }
        }
    }

    fn drop_stream(&mut self, handler: &mut dyn OpenCodeEventHandler) {
        if let Some(mut stream) = self.current.take() {
            stream.close();
        }
        let was_open = self.open;
        self.open = false;
        self.buffer.clear();
        if was_open {
            handler.on_close();
        }
        if !self.closed {
            self.schedule_reconnect();
        }
    }

    fn schedule_reconnect(&mut self) {
        let delay = sse_reconnect_delay_ms(self.attempt);
        self.attempt = self.attempt.saturating_add(1);
        self.pending_backoff_ms = Some(delay);
    }
}

fn find_sse_block_separator(buf: &str) -> Option<(usize, usize)> {
    let bytes = buf.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            if i + 3 < bytes.len()
                && bytes[i + 1] == b'\n'
                && bytes[i + 2] == b'\r'
                && bytes[i + 3] == b'\n'
            {
                return Some((i, 4));
            }
            if i + 2 < bytes.len() && bytes[i + 1] == b'\n' && bytes[i + 2] == b'\n' {
                return Some((i, 3));
            }
        } else if bytes[i] == b'\n' {
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                return Some((i, 3));
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                return Some((i, 2));
            }
        }
        i += 1;
    }
    None
}

fn post_reply(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    path: &str,
    payload: &Value,
    aborted: bool,
) -> OpenCodeReplyResult {
    if aborted {
        return OpenCodeReplyResult {
            ok: false,
            status: 0,
        };
    }
    let Ok(body) = serde_json::to_string(payload) else {
        return OpenCodeReplyResult {
            ok: false,
            status: 0,
        };
    };
    let req = build_request(
        config,
        path,
        Some(body),
        DEFAULT_MAX_RESPONSE_BYTES,
        OPENCODE_HTTP_TIMEOUT_MS,
        aborted,
    );
    match transport.request(&req) {
        Ok(resp) => OpenCodeReplyResult {
            ok: resp.status == 200 || resp.status == 204,
            status: resp.status,
        },
        Err(_) => OpenCodeReplyResult {
            ok: false,
            status: 0,
        },
    }
}

fn post_command(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    path: &str,
    payload: &Value,
    may_write: &mut dyn FnMut() -> bool,
) -> OpenCodeCommandAnswer {
    let Ok(body) = serde_json::to_string(payload) else {
        return OpenCodeCommandAnswer::Unsent;
    };
    let req = build_request(
        config,
        path,
        Some(body),
        DEFAULT_MAX_RESPONSE_BYTES,
        OPENCODE_COMMAND_TIMEOUT_MS,
        false,
    );
    transport.post_command(&req, may_write)
}

/// Runs a server command in an OpenCode session (`runOpenCodeCommand`).
pub fn run_opencode_command(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    session_id: &str,
    name: &str,
    text: &str,
    may_write: &mut dyn FnMut() -> bool,
) -> OpenCodeCommandAnswer {
    let path = format!("/api/session/{}/command", encode_uri_component(session_id));
    post_command(
        transport,
        config,
        &path,
        &json!({ "name": name, "text": text, "delivery": "steer" }),
        may_write,
    )
}

/// Requests compaction of an OpenCode session (`compactOpenCodeSession`).
pub fn compact_opencode_session(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    session_id: &str,
    may_write: &mut dyn FnMut() -> bool,
) -> OpenCodeCommandAnswer {
    let path = format!("/api/session/{}/compact", encode_uri_component(session_id));
    post_command(transport, config, &path, &json!({}), may_write)
}

/// Submits answers to a pending OpenCode question form (`replyOpenCodeForm`).
pub fn reply_opencode_form(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    session_id: &str,
    form_id: &str,
    answers: &BTreeMap<String, OpenCodeFormAnswerValue>,
    aborted: bool,
) -> OpenCodeReplyResult {
    let path = format!(
        "/api/session/{}/form/{}/reply",
        encode_uri_component(session_id),
        encode_uri_component(form_id)
    );
    post_reply(
        transport,
        config,
        &path,
        &json!({ "answer": answers }),
        aborted,
    )
}

/// Returns whether a verified OpenCode version supports the experimental 2.x.y permission routes
/// (`openCodePermissionsRead`).
#[must_use]
pub fn opencode_permissions_read(version: &str) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^2\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(version))
}

fn json_string_list_64(value: &Value) -> Option<Vec<String>> {
    let arr = value.as_array()?;
    if arr.len() > MAX_PERMISSION_STRINGS {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(item.as_str()?.to_string());
    }
    Some(out)
}

/// Lists pending permission requests for `session_id` (`listPendingPermissions`).
#[must_use]
pub fn list_pending_permissions(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    session_id: &str,
    aborted: bool,
) -> Option<Vec<OpenCodePermissionRequest>> {
    let path = format!(
        "/api/session/{}/permission",
        encode_uri_component(session_id)
    );
    let body = get_json(
        transport,
        config,
        &path,
        aborted,
        DEFAULT_MAX_RESPONSE_BYTES,
    )
    .ok()?;
    parse_pending_permissions(&body, session_id)
}

/// Pure validator/parser for `listPendingPermissions` JSON payloads.
#[must_use]
pub fn parse_pending_permissions(
    body: &Value,
    session_id: &str,
) -> Option<Vec<OpenCodePermissionRequest>> {
    let obj = body.as_object()?;
    let data = obj.get("data")?.as_array()?;
    let mut requests = Vec::with_capacity(data.len());
    for item in data {
        let row = item.as_object()?;
        let id = row.get("id")?.as_str()?;
        if !id.starts_with("per") {
            return None;
        }
        if row.get("sessionID").and_then(Value::as_str) != Some(session_id) {
            return None;
        }
        let action = row.get("action")?.as_str()?;
        if action.is_empty() {
            return None;
        }
        let resources = json_string_list_64(row.get("resources")?)?;
        let save = match row.get("save") {
            None => None,
            Some(v) => Some(json_string_list_64(v)?),
        };
        let metadata = match row.get("metadata") {
            None => None,
            Some(Value::Object(m)) => Some(m.clone()),
            Some(_) => return None,
        };
        let source = row
            .get("source")
            .and_then(Value::as_object)
            .and_then(|src| {
                if src.get("type").and_then(Value::as_str) != Some("tool") {
                    return None;
                }
                let message_id = src
                    .get("messageID")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                let call_id = src
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                Some(OpenCodePermissionSource {
                    message_id: message_id.to_string(),
                    call_id: call_id.to_string(),
                })
            });
        requests.push(OpenCodePermissionRequest {
            id: id.to_string(),
            session_id: session_id.to_string(),
            action: action.to_string(),
            resources,
            save,
            metadata,
            source,
            input: None,
        });
    }
    Some(requests)
}

/// Reads the tool call input for a permission request's source message (`readOpenCodeToolInput`).
#[must_use]
pub fn read_opencode_tool_input(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    session_id: &str,
    source: &OpenCodePermissionSource,
    aborted: bool,
) -> Option<Map<String, Value>> {
    let path = format!(
        "/api/session/{}/message/{}",
        encode_uri_component(session_id),
        encode_uri_component(&source.message_id)
    );
    let body = get_json(transport, config, &path, aborted, LARGE_MAX_RESPONSE_BYTES).ok()?;
    parse_opencode_tool_input(&body, &source.message_id, &source.call_id)
}

/// Pure parser for `readOpenCodeToolInput`.
#[must_use]
pub fn parse_opencode_tool_input(
    body: &Value,
    message_id: &str,
    call_id: &str,
) -> Option<Map<String, Value>> {
    let message = body.as_object()?.get("data").and_then(Value::as_object)?;
    if message.get("type").and_then(Value::as_str) != Some("assistant")
        || message.get("id").and_then(Value::as_str) != Some(message_id)
    {
        return None;
    }
    let content = message.get("content")?.as_array()?;
    let call = content.iter().filter_map(Value::as_object).find(|part| {
        part.get("type").and_then(Value::as_str) == Some("tool")
            && part.get("id").and_then(Value::as_str) == Some(call_id)
    })?;
    let state = call.get("state").and_then(Value::as_object)?;
    if state.get("status").and_then(Value::as_str) == Some("streaming") {
        return None;
    }
    state.get("input").and_then(Value::as_object).cloned()
}

/// Populates `input` on the first pending shell permission request, reusing a cached input from
/// `known` when the request ID, session ID, and tool call source match (`withShellInput`).
#[must_use]
pub fn with_shell_input(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    requests: Option<Vec<OpenCodePermissionRequest>>,
    known: Option<&[OpenCodePermissionRequest]>,
    aborted: bool,
) -> Option<Vec<OpenCodePermissionRequest>> {
    let mut requests = requests?;
    let first = requests.first()?;
    if first.action != "shell" {
        return Some(requests);
    }
    let Some(source) = first.source.as_ref() else {
        return Some(requests);
    };
    let cached = known.and_then(|prev| {
        prev.iter()
            .find(|req| {
                req.id == first.id
                    && req.session_id == first.session_id
                    && req.source.as_ref() == Some(source)
            })
            .and_then(|req| req.input.clone())
    });
    let input = cached.or_else(|| {
        read_opencode_tool_input(transport, config, &first.session_id, source, aborted)
    });
    if let Some(input_map) = input
        && let Some(first_mut) = requests.first_mut()
    {
        first_mut.input = Some(input_map);
    }
    Some(requests)
}

/// Replies to a pending permission request (`replyOpenCodePermission`).
pub fn reply_opencode_permission(
    transport: &dyn HttpTransport,
    config: &OpenCodeServiceConfig,
    session_id: &str,
    request_id: &str,
    decision: OpenCodePermissionDecision,
    aborted: bool,
) -> OpenCodeReplyResult {
    let path = format!(
        "/api/session/{}/permission/{}/reply",
        encode_uri_component(session_id),
        encode_uri_component(request_id)
    );
    post_reply(
        transport,
        config,
        &path,
        &json!({ "decision": decision }),
        aborted,
    )
}

#[cfg(test)]
mod parse_url_tests {
    use super::*;

    #[test]
    fn parse_service_url_rejects_multibyte_utf8_without_panicking() {
        for raw in ["中文测试", "http://中文", "🚀://127.0.0.1:4096", "日a本b语c"] {
            assert!(matches!(
                parse_service_url(raw),
                Err(OpenCodeRuntimeError::UntrustedServiceUrl(_))
            ));
        }
    }
}
