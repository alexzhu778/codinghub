//! Port of `work/ovis/server/http.ts` plus HTTP Range, ETag, Cache-Control, static header,
//! and MIME/content-type helpers.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::js_blank::js_trim;
use crate::types::{Fault, FileBusyError, HerdrError, MAX_SAFE_INTEGER};

pub type HerdrFailureView = Rc<dyn Fn(&HerdrError) -> Fault>;
pub type HerdrReasonFn = Rc<dyn Fn(&str) -> String>;

/// Per-request context mirroring `requestIdContext` in `server/http.ts`.
#[derive(Clone)]
pub struct RequestContext {
    pub id: String,
    pub route: String,
    pub herdr_failure: Option<HerdrFailureView>,
    pub herdr_reason: Option<HerdrReasonFn>,
}

impl RequestContext {
    #[must_use]
    pub fn new(id: impl Into<String>, route: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            route: route.into(),
            herdr_failure: None,
            herdr_reason: None,
        }
    }
}

thread_local! {
    static REQUEST_CONTEXT_STACK: RefCell<Vec<RequestContext>> = const { RefCell::new(Vec::new()) };
}

/// Runs `f` with `context` active as the current request context (like `AsyncLocalStorage.run`).
pub fn run_with_request_context<R>(context: RequestContext, f: impl FnOnce() -> R) -> R {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            REQUEST_CONTEXT_STACK.with(|stack| {
                let _ = stack.borrow_mut().pop();
            });
        }
    }
    REQUEST_CONTEXT_STACK.with(|stack| {
        stack.borrow_mut().push(context);
    });
    let _guard = Guard;
    f()
}

/// Returns a clone of the active request context, if any.
#[must_use]
pub fn current_request_context() -> Option<RequestContext> {
    REQUEST_CONTEXT_STACK.with(|stack| stack.borrow().last().cloned())
}

/// Mirrors `wordHerdrFailures(view, reason)` in `server/http.ts`.
pub fn word_herdr_failures(view: HerdrFailureView, reason: HerdrReasonFn) {
    REQUEST_CONTEXT_STACK.with(|stack| {
        if let Some(ctx) = stack.borrow_mut().last_mut() {
            ctx.herdr_failure = Some(view);
            ctx.herdr_reason = Some(reason);
        }
    });
}

/// Mirrors `setRequestRoute(route)` in `server/http.ts`.
pub fn set_request_route(route: impl Into<String>) {
    let route = route.into();
    REQUEST_CONTEXT_STACK.with(|stack| {
        if let Some(ctx) = stack.borrow_mut().last_mut() {
            ctx.route = route;
        }
    });
}

/// Mirrors `wordedHeaders()` in `server/http.ts`.
#[must_use]
pub fn worded_headers() -> IndexMap<String, String> {
    let has_view = REQUEST_CONTEXT_STACK.with(|stack| {
        stack
            .borrow()
            .last()
            .is_some_and(|ctx| ctx.herdr_failure.is_some())
    });
    let mut headers = IndexMap::new();
    if has_view {
        headers.insert("cache-control".to_string(), "no-store".to_string());
    }
    headers
}

/// Mirrors `herdrFault` in `server/herdr/client.ts`.
#[must_use]
pub fn herdr_fault(error: &HerdrError, view: Option<&HerdrFailureView>) -> Fault {
    if let Some(v) = view
        && error.failed_call
    {
        return v(error);
    }
    Fault {
        code: error.code.clone(),
        message: error.message.clone(),
    }
}

/// Mirrors `faultOf` in `server/herdr/client.ts`.
#[must_use]
pub fn fault_of(error: &HttpError, code: &str, view: Option<&HerdrFailureView>) -> Fault {
    if let HttpError::Herdr(herdr_err) = error {
        return herdr_fault(herdr_err, view);
    }
    let message = if let Some(v) = view {
        v(&HerdrError::new(code, "")).message
    } else {
        match error {
            HttpError::Herdr(_) => String::new(),
            HttpError::FileBusy(e) => e.message.clone(),
            HttpError::Other(msg) => msg.clone(),
        }
    };
    Fault {
        code: code.to_string(),
        message,
    }
}

/// Mirrors `requestFault(error, code)` in `server/http.ts`.
#[must_use]
pub fn request_fault(error: &HttpError, code: &str) -> Fault {
    let view = REQUEST_CONTEXT_STACK.with(|stack| {
        stack
            .borrow()
            .last()
            .and_then(|ctx| ctx.herdr_failure.clone())
    });
    fault_of(error, code, view.as_ref())
}

/// Mirrors `isJsonObject(value)` in `server/http.ts`.
#[must_use]
pub const fn is_json_object(value: &Value) -> bool {
    matches!(value, Value::Object(_))
}

/// Mirrors `isCount(value)` in `server/http.ts`:
/// `typeof value === "number" && Number.isSafeInteger(value) && value >= 0`.
#[must_use]
pub fn is_count(value: &Value) -> bool {
    let Value::Number(num) = value else {
        return false;
    };
    if let Some(u) = num.as_u64() {
        return u <= MAX_SAFE_INTEGER;
    }
    if let Some(i) = num.as_i64() {
        return i >= 0 && (i as u64) <= MAX_SAFE_INTEGER;
    }
    if let Some(f) = num.as_f64() {
        return f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (MAX_SAFE_INTEGER as f64);
    }
    false
}

/// Structured HTTP response representation (runtime-independent).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: IndexMap<String, String>,
    pub body: String,
}

/// Structured HTTP response with raw binary body bytes (used by `range_response` to avoid lossy UTF-8 conversion).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpBinaryResponse {
    pub status: u16,
    pub headers: IndexMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpBinaryResponse {
    /// Returns a header value matched case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    }
}

impl HttpResponse {
    /// Returns a header value matched case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    }

    /// Parses the response body as JSON.
    pub fn json_body(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_str(&self.body)
    }
}

/// Mirrors `jsonResponse(body, status = 200, headers = {})` in `server/http.ts`.
#[must_use]
pub fn json_response(
    body: &Value,
    status: u16,
    extra_headers: &IndexMap<String, String>,
) -> HttpResponse {
    let mut headers = IndexMap::new();
    headers.insert(
        "content-type".to_string(),
        "application/json; charset=utf-8".to_string(),
    );
    for (k, v) in extra_headers {
        headers.insert(k.clone(), v.clone());
    }
    let serialized = serde_json::to_string(body).unwrap_or_else(|_| "null".to_string());
    HttpResponse {
        status,
        headers,
        body: serialized,
    }
}

/// Mirrors `layoutResponse(body)` in `server/http.ts`.
/// `body` must be a JSON object with a `"reason"` key (`null` or string).
#[must_use]
pub fn layout_response(mut body: Map<String, Value>) -> HttpResponse {
    let word = REQUEST_CONTEXT_STACK.with(|stack| {
        stack
            .borrow()
            .last()
            .and_then(|ctx| ctx.herdr_reason.clone())
    });
    let Some(word_fn) = word else {
        return json_response(&Value::Object(body), 200, &IndexMap::new());
    };
    let next_reason = match body.get("reason") {
        Some(Value::String(reason)) => Value::String(word_fn(reason)),
        _ => Value::Null,
    };
    body.insert("reason".to_string(), next_reason);
    let headers = worded_headers();
    json_response(&Value::Object(body), 200, &headers)
}

/// Mirrors `herdrErrorStatus(code)` in `server/http.ts`.
#[must_use]
pub fn herdr_error_status(code: &str) -> u16 {
    match code {
        "invalid_params" | "invalid_request" => 400,
        "agent_blocked" | "cancelled" | "stale_content" => 409,
        "connect_failed" | "timeout" | "closed" | "socket_error" | "bad_frame" => 502,
        "server_unavailable" | "server_stopped" => 503,
        _ => 404,
    }
}

/// Error inputs accepted by `error_response`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    Herdr(HerdrError),
    FileBusy(FileBusyError),
    Other(String),
}

impl From<HerdrError> for HttpError {
    fn from(value: HerdrError) -> Self {
        Self::Herdr(value)
    }
}

impl From<FileBusyError> for HttpError {
    fn from(value: FileBusyError) -> Self {
        Self::FileBusy(value)
    }
}

static FALLBACK_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

fn default_error_id() -> String {
    let seq = FALLBACK_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = DefaultHasher::new();
    seq.hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    let h = hasher.finish();
    format!("{:012x}", h & 0x0000_ffff_ffff_ffff)
}

/// Mirrors `errorResponse(error)` in `server/http.ts`.
#[must_use]
pub fn error_response(error: &HttpError) -> HttpResponse {
    error_response_with_id_gen(error, default_error_id)
}

/// Like `error_response`, with an injectable fallback ID generator for deterministic tests.
#[must_use]
pub fn error_response_with_id_gen(
    error: &HttpError,
    fallback_id: impl FnOnce() -> String,
) -> HttpResponse {
    match error {
        HttpError::Herdr(herdr_err) => {
            let status = herdr_error_status(&herdr_err.code);
            let view = REQUEST_CONTEXT_STACK.with(|stack| {
                stack
                    .borrow()
                    .last()
                    .and_then(|ctx| ctx.herdr_failure.clone())
            });
            if let Some(view_fn) = view
                && herdr_err.failed_call
            {
                let fault = view_fn(herdr_err);
                let headers = worded_headers();
                return json_response(
                    &json!({ "error": { "code": fault.code, "message": fault.message } }),
                    status,
                    &headers,
                );
            }
            json_response(
                &json!({ "error": { "code": herdr_err.code, "message": herdr_err.message } }),
                status,
                &IndexMap::new(),
            )
        }
        HttpError::FileBusy(busy) => {
            let mut headers = IndexMap::new();
            headers.insert("retry-after".to_string(), "1".to_string());
            json_response(
                &json!({ "error": { "code": busy.code(), "message": busy.message } }),
                503,
                &headers,
            )
        }
        HttpError::Other(_msg) => {
            let id = REQUEST_CONTEXT_STACK
                .with(|stack| stack.borrow().last().map(|ctx| ctx.id.clone()))
                .unwrap_or_else(fallback_id);
            json_response(
                &json!({ "error": { "code": "internal_error", "message": format!("internal error ({id})") } }),
                500,
                &IndexMap::new(),
            )
        }
    }
}

/// Mirrors `conflictResponse(code, message, headers = {})` in `server/http.ts`.
#[must_use]
pub fn conflict_response(
    code: &str,
    message: &str,
    headers: &IndexMap<String, String>,
) -> HttpResponse {
    json_response(
        &json!({ "error": { "code": code, "message": message } }),
        409,
        headers,
    )
}

/// Mirrors `badRequest(code, message)` in `server/http.ts`.
#[must_use]
pub fn bad_request(code: &str, message: &str) -> HttpResponse {
    json_response(
        &json!({ "error": { "code": code, "message": message } }),
        400,
        &IndexMap::new(),
    )
}

/// Mirrors `readJsonObject(request)` in `server/http.ts` over a raw JSON string body.
pub fn read_json_object(raw_body: &str) -> Result<Map<String, Value>, HttpResponse> {
    let parsed: Value = serde_json::from_str(raw_body)
        .map_err(|_| bad_request("invalid_json", "request body must be JSON"))?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(bad_request(
            "invalid_body",
            "request body must be a JSON object",
        )),
    }
}

// ---------------------------------------------------------------------------
// HTTP Range, 206/416, ETag, Cache-Control, Static Headers, and MIME helpers
// ---------------------------------------------------------------------------

/// Inclusive byte range `[start, end]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

/// Result of parsing an HTTP `Range` header against a resource of `total_len` bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RangeParseResult {
    /// No `Range` header or unsupported unit (serve full 200).
    Ignore,
    /// Single satisfiable byte range (serve 206 Partial Content).
    Satisfiable(ByteRange),
    /// Malformed or out-of-bounds byte range (serve 416 Range Not Satisfiable).
    Unsatisfiable,
}

/// Parses a single HTTP `bytes=` Range header per RFC 9110 §14.1.2.
#[must_use]
pub fn parse_byte_range(header: &str, total_len: u64) -> RangeParseResult {
    let trimmed = js_trim(header);
    let Some(rest) = trimmed
        .strip_prefix("bytes=")
        .or_else(|| trimmed.strip_prefix("BYTES="))
    else {
        return RangeParseResult::Ignore;
    };
    let spec = js_trim(rest);
    if spec.is_empty() || spec.contains(',') {
        return RangeParseResult::Unsatisfiable;
    }
    let Some((start_str, end_str)) = spec.split_once('-') else {
        return RangeParseResult::Unsatisfiable;
    };
    let start_str = js_trim(start_str);
    let end_str = js_trim(end_str);

    if total_len == 0 {
        return RangeParseResult::Unsatisfiable;
    }

    if start_str.is_empty() {
        // Suffix range: bytes=-N
        if end_str.is_empty() || !end_str.bytes().all(|b| b.is_ascii_digit()) {
            return RangeParseResult::Unsatisfiable;
        }
        let Ok(suffix) = end_str.parse::<u64>() else {
            return RangeParseResult::Unsatisfiable;
        };
        if suffix == 0 {
            return RangeParseResult::Unsatisfiable;
        }
        let start = total_len.saturating_sub(suffix);
        return RangeParseResult::Satisfiable(ByteRange {
            start,
            end: total_len - 1,
        });
    }

    if !start_str.bytes().all(|b| b.is_ascii_digit()) {
        return RangeParseResult::Unsatisfiable;
    }
    let Ok(start) = start_str.parse::<u64>() else {
        return RangeParseResult::Unsatisfiable;
    };
    if start >= total_len {
        return RangeParseResult::Unsatisfiable;
    }

    if end_str.is_empty() {
        return RangeParseResult::Satisfiable(ByteRange {
            start,
            end: total_len - 1,
        });
    }

    if !end_str.bytes().all(|b| b.is_ascii_digit()) {
        return RangeParseResult::Unsatisfiable;
    }
    let Ok(raw_end) = end_str.parse::<u64>() else {
        return RangeParseResult::Unsatisfiable;
    };
    if raw_end < start {
        return RangeParseResult::Unsatisfiable;
    }
    let end = raw_end.min(total_len - 1);
    RangeParseResult::Satisfiable(ByteRange { start, end })
}

/// Builds a 206 Partial Content or 416 Range Not Satisfiable response for `payload`.
#[must_use]
pub fn range_response(
    payload: &[u8],
    range_header: Option<&str>,
    content_type: &str,
) -> HttpBinaryResponse {
    let total = payload.len() as u64;
    let mut headers = IndexMap::new();
    headers.insert("accept-ranges".to_string(), "bytes".to_string());

    let Some(raw) = range_header else {
        headers.insert("content-type".to_string(), content_type.to_string());
        headers.insert("content-length".to_string(), total.to_string());
        return HttpBinaryResponse {
            status: 200,
            headers,
            body: payload.to_vec(),
        };
    };

    match parse_byte_range(raw, total) {
        RangeParseResult::Ignore => {
            headers.insert("content-type".to_string(), content_type.to_string());
            headers.insert("content-length".to_string(), total.to_string());
            HttpBinaryResponse {
                status: 200,
                headers,
                body: payload.to_vec(),
            }
        }
        RangeParseResult::Satisfiable(range) => {
            let start = range.start as usize;
            let end = range.end as usize;
            let slice = &payload[start..=end];
            headers.insert("content-type".to_string(), content_type.to_string());
            headers.insert("content-length".to_string(), slice.len().to_string());
            headers.insert(
                "content-range".to_string(),
                format!("bytes {}-{}/{total}", range.start, range.end),
            );
            HttpBinaryResponse {
                status: 206,
                headers,
                body: slice.to_vec(),
            }
        }
        RangeParseResult::Unsatisfiable => {
            headers.insert("content-range".to_string(), format!("bytes */{total}"));
            HttpBinaryResponse {
                status: 416,
                headers,
                body: Vec::new(),
            }
        }
    }
}

/// Evaluates an `If-None-Match` header against a strong or weak ETag using weak comparison
/// (RFC 9110 §13.1.2).
#[must_use]
pub fn if_none_match(header: &str, current_etag: &str) -> bool {
    let trimmed = js_trim(header);
    if trimmed == "*" {
        return true;
    }
    let normalized_current = strip_weak_prefix(js_trim(current_etag));
    if normalized_current.is_empty() {
        return false;
    }
    trimmed.split(',').any(|part| {
        let candidate = strip_weak_prefix(js_trim(part));
        !candidate.is_empty() && candidate == normalized_current
    })
}

fn strip_weak_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/")
        .or_else(|| tag.strip_prefix("w/"))
        .unwrap_or(tag)
}

/// Returns standard Ovis static/API security default headers (absent-only defaults).
pub fn apply_default_security_headers(headers: &mut IndexMap<String, String>) {
    let has_nosniff = headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("x-content-type-options"));
    if !has_nosniff {
        headers.insert("x-content-type-options".to_string(), "nosniff".to_string());
    }
    let has_referrer = headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("referrer-policy"));
    if !has_referrer {
        headers.insert("referrer-policy".to_string(), "no-referrer".to_string());
    }
}

/// Returns the MIME content-type for common static file extensions.
#[must_use]
pub fn content_type_for_extension(ext: &str) -> &'static str {
    let clean = ext.trim_start_matches('.').to_ascii_lowercase();
    match clean.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "txt" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        "woff2" => "font/woff2",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}
