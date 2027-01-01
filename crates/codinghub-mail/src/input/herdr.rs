//! `m1b`: 1:1 port of `scripts/input/herdr.mjs` — herdr transport layer.
//!
//! Only herdr (`hc`): `get` keeps the raw `status`/`records`, `read` keeps
//! `complete`/`how`/`why`. No engine differences live here; they all come
//! from `engines.json` `input` sections via [`crate::input::lib`].
//!
//! JS exports mirrored:
//! - `getTerminal` → [`get_terminal`]
//! - `readScreen` → [`read_screen`]
//! - `sendKeys` → [`send_keys`]
//! - `observeRaw` → [`observe_raw`] (async) / [`observe_raw_sync`]
//! - `scanCursor` → [`scan_cursor`]
//! - `escapeBytes` → [`escape_bytes`]

use crate::hc;
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1b";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/input/herdr.mjs";

/// Framed-protocol header length (`ch u32 LE + kind u8 + len u32 LE`).
pub const FRAME_HEADER_LEN: usize = 9;
/// Framed `KIND_DATA`.
pub const KIND_DATA: u8 = 0;
/// Framed `KIND_CLOSE`.
pub const KIND_CLOSE: u8 = 2;

/// One decoded framed-protocol frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Channel id.
    pub channel: u32,
    /// Frame kind (`KIND_DATA` / `KIND_CLOSE`).
    pub kind: u8,
    /// Raw payload bytes.
    pub payload: Vec<u8>,
}

/// Encodes one framed-protocol frame (JS `encodeFrame`).
pub fn encode_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&(channel).to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Incremental framed-protocol parser: retains partial tails, rejects
/// oversized frames (`帧超长`, JS cap).
#[derive(Debug, Clone)]
pub struct FrameParser {
    buf: Vec<u8>,
    max_len: usize,
}

impl Default for FrameParser {
    fn default() -> Self {
        Self::new(8 * 1024 * 1024)
    }
}

impl FrameParser {
    /// Parser with an explicit per-frame payload cap (observe: 8 MiB in JS).
    pub fn new(max_len: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_len,
        }
    }

    /// Feeds bytes; returns every complete frame now available.
    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<Frame>, String> {
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();
        loop {
            if self.buf.len() < FRAME_HEADER_LEN {
                break;
            }
            let len =
                u32::from_le_bytes([self.buf[5], self.buf[6], self.buf[7], self.buf[8]]) as usize;
            if len > self.max_len {
                return Err("herdr-core 帧超长".to_string());
            }
            if self.buf.len() < FRAME_HEADER_LEN + len {
                break;
            }
            let channel = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
            let kind = self.buf[4];
            let payload: Vec<u8> = self.buf[FRAME_HEADER_LEN..FRAME_HEADER_LEN + len].to_vec();
            self.buf.drain(..FRAME_HEADER_LEN + len);
            frames.push(Frame {
                channel,
                kind,
                payload,
            });
        }
        Ok(frames)
    }

    /// Whether a partial frame is still buffered.
    pub fn has_partial(&self) -> bool {
        !self.buf.is_empty()
    }
}

fn sgr_mouse_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"\x1b\[<(\d{1,3});(\d{1,5});(\d{1,5})[Mm]").expect("static regex")
    })
}

fn valid_sgr_numbers(button: i64, col: i64, row: i64) -> bool {
    (0..=255).contains(&button) && (1..=32767).contains(&col) && (1..=32767).contains(&row)
}

/// Strips complete-ESC SGR mouse-report noise (range-checked; out-of-range
/// lookalikes are kept verbatim, JS `stripFullSgrMouseNoise`).
pub fn strip_full_sgr_mouse_noise(text: &str) -> String {
    let re = sgr_mouse_re();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    for caps in re.captures_iter(text) {
        let m = caps.get(0).expect("full match");
        let parse = |i: usize| caps.get(i).and_then(|g| g.as_str().parse::<i64>().ok());
        let keep = !matches!((parse(1), parse(2), parse(3)), (Some(b), Some(c), Some(r)) if valid_sgr_numbers(b, c, r));
        out.push_str(&text[last..m.start()]);
        if keep {
            out.push_str(m.as_str());
        }
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

fn parse_json(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

fn error_value(msg: impl Into<String>) -> Value {
    serde_json::json!({ "error": msg.into() })
}

/// Raw terminal snapshot `{ state, status, records, labels, ... }`, or
/// `{"error": ...}` on failure (JS `getTerminal`). Never guesses a terminal.
pub fn get_terminal(term: &str) -> Value {
    get_terminal_with(hc::hc_bin(), term)
}

/// [`get_terminal`] with an explicit binary (tests).
pub fn get_terminal_with(bin: Option<&Path>, term: &str) -> Value {
    let t = term;
    if t.is_empty() {
        return error_value("missing_term");
    }
    let r = hc::hc_with_bin(bin, &["get".to_string(), t.to_string()], 10_000);
    if let Some(e) = &r.error {
        return error_value(e.clone());
    }
    if r.status != 0 {
        let tail: String = format!("{}{}", r.err, r.out).chars().take(80).collect();
        return error_value(format!("hc get 失败({}): {tail}", r.status));
    }
    let Some(j) = parse_json(&r.out) else {
        let tail: String = format!("{}{}", r.err, r.out).chars().take(80).collect();
        return error_value(format!("hc get 输出非 JSON: {tail}"));
    };
    if let Some(err) = j.get("error").filter(|e| !e.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        return error_value(if msg.is_empty() { "get_failed" } else { &msg });
    }
    j
}

/// Plain-text screen read result (JS `readScreen`): `complete`/`how`/`why`
/// are retained for pre-locate fail-safe decisions.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadScreenOutcome {
    /// Screen text (mouse noise stripped).
    pub text: String,
    /// Whether the read is complete (`complete !== false` in JS).
    pub complete: bool,
    /// Read mode (`how`), retained verbatim.
    pub how: Option<Value>,
    /// Read failure reason (`why`), retained verbatim.
    pub why: Option<Value>,
    /// Error message when the read failed (`{"error": ...}` in JS).
    pub error: Option<String>,
}

impl ReadScreenOutcome {
    fn failed(msg: impl Into<String>) -> Self {
        Self {
            text: String::new(),
            complete: false,
            how: None,
            why: None,
            error: Some(msg.into()),
        }
    }
}

/// Plain-text `hc read` (JS `readScreen`).
pub fn read_screen(term: &str) -> ReadScreenOutcome {
    read_screen_with(hc::hc_bin(), term)
}

/// [`read_screen`] with an explicit binary (tests).
pub fn read_screen_with(bin: Option<&Path>, term: &str) -> ReadScreenOutcome {
    if term.is_empty() {
        return ReadScreenOutcome::failed("missing_term");
    }
    let r = hc::hc_with_bin(
        bin,
        &["read".to_string(), term.to_string(), "--json".to_string()],
        15_000,
    );
    if let Some(e) = &r.error {
        return ReadScreenOutcome::failed(e.clone());
    }
    if r.status != 0 {
        let tail: String = format!("{}{}", r.err, r.out).chars().take(80).collect();
        return ReadScreenOutcome::failed(format!("hc read 失败({}): {tail}", r.status));
    }
    let Some(j) = parse_json(&r.out) else {
        let tail: String = format!("{}{}", r.err, r.out).chars().take(80).collect();
        return ReadScreenOutcome::failed(format!("hc read 输出非 JSON: {tail}"));
    };
    if let Some(err) = j.get("error").filter(|e| !e.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        return ReadScreenOutcome::failed(if msg.is_empty() { "read_failed" } else { &msg });
    }
    let text = j
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    ReadScreenOutcome {
        text: strip_full_sgr_mouse_noise(&text),
        complete: j
            .get("complete")
            .map(|v| v.as_bool() != Some(false))
            .unwrap_or(true),
        how: j.get("how").cloned().filter(|v| !v.is_null()),
        why: j.get("why").cloned().filter(|v| !v.is_null()),
        error: None,
    }
}

/// Key-send result (JS `sendKeys` raw shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeysOutcome {
    /// Exit status.
    pub status: i32,
    /// Error message (`None` on success; empty key list is a no-op success).
    pub error: Option<String>,
}

impl KeysOutcome {
    /// Success constructor (empty key list / exit 0).
    pub fn ok() -> Self {
        Self {
            status: 0,
            error: None,
        }
    }

    /// Whether keys actually landed.
    pub fn is_ok(&self) -> bool {
        self.error.is_none() && self.status == 0
    }
}

/// Sends keys via `hc keys` (JS `sendKeys`); an empty list never spawns.
pub fn send_keys(term: &str, keys: &[String]) -> KeysOutcome {
    send_keys_with(hc::hc_bin(), term, keys)
}

/// [`send_keys`] with an explicit binary (tests).
pub fn send_keys_with(bin: Option<&Path>, term: &str, keys: &[String]) -> KeysOutcome {
    let keys: Vec<String> = keys.iter().filter(|k| !k.is_empty()).cloned().collect();
    if keys.is_empty() {
        return KeysOutcome::ok();
    }
    let mut args = vec!["keys".to_string(), term.to_string()];
    args.extend(keys);
    let r = hc::hc_with_bin(bin, &args, 15_000);
    let error = r.error.clone().or_else(|| {
        if r.status == 0 {
            None
        } else {
            Some(format!("hc keys 退出 {}", r.status))
        }
    });
    KeysOutcome {
        status: r.status,
        error,
    }
}

/// Read-only observe result: raw data-frame texts (JS `observeRaw`).
#[derive(Debug, Clone, PartialEq)]
pub struct ObserveRawOutcome {
    /// Raw frame texts in arrival order (error path keeps partial frames).
    pub frames: Vec<String>,
    /// Total payload bytes across frames.
    pub bytes: usize,
    /// Terminal columns learned from `terminal.get` (default 120).
    pub cols: u32,
    /// Terminal rows learned from `terminal.get` (default 36).
    pub rows: u32,
    /// Error message when the handshake/attach failed.
    pub error: Option<String>,
}

/// Default framed socket path (`$HERDR_CORE_SOCKET` →
/// `$XDG_RUNTIME_DIR/herdr-core/default.sock` → `/run/user/<uid>/...`).
pub fn default_framed_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("HERDR_CORE_SOCKET") {
        let p = p.trim().to_string();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let base = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            // SAFETY: getuid has no preconditions.
            format!("/run/user/{}", unsafe { libc::getuid() })
        });
    PathBuf::from(base).join("herdr-core").join("default.sock")
}

#[derive(PartialEq, Clone, Copy)]
enum ObserveStage {
    Hello,
    Get,
    Attach,
    Observe,
}

/// Synchronous read-only observe (JS `observeRaw` core): `hello{framed}` →
/// `terminal.get` → `terminal.attach{observe:true}` → collect data frames
/// for the window → `KIND_CLOSE`. Any failure returns partial frames plus
/// `error`; the socket is always closed. The `HC_BIN`-set test-isolation
/// guard mirrors JS (`mock_hc_env` refuses to dial the host socket).
pub fn observe_raw_sync(term: &str, ms: u64, socket_path: Option<&Path>) -> ObserveRawOutcome {
    let mut out = ObserveRawOutcome {
        frames: Vec::new(),
        bytes: 0,
        cols: 120,
        rows: 36,
        error: None,
    };
    if term.is_empty() {
        out.error = Some("missing_term".to_string());
        return out;
    }
    let hc_bin_set = std::env::var("HC_BIN")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if hc_bin_set && socket_path.is_none() {
        out.error = Some("mock_hc_env".to_string());
        return out;
    }
    let sock_path: PathBuf = socket_path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_framed_socket_path);
    let window_ms = ms.max(100);
    let mut stream = match UnixStream::connect(&sock_path) {
        Ok(s) => s,
        Err(e) => {
            out.error = Some(e.to_string());
            return out;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1_000)));
    let start = Instant::now();
    let deadline = start + Duration::from_millis(window_ms + 3_000);
    let hello = serde_json::json!({
        "jsonrpc": "2.0", "id": 0, "method": "hello", "params": { "framed": true },
    });
    if let Err(e) = stream.write_all(format!("{hello}\n").as_bytes()) {
        out.error = Some(e.to_string());
        return out;
    }
    let mut stage = ObserveStage::Hello;
    let mut parser = FrameParser::default();
    let mut hello_buf: Vec<u8> = Vec::new();
    let mut channel: Option<u32> = None;
    let mut attach_at: Option<Instant> = None;
    let mut closed_at: Option<Instant> = None;
    let mut chunk = [0u8; 16_384];
    let finish = |out: &mut ObserveRawOutcome| {
        out.bytes = out.frames.iter().map(|f| f.len()).sum();
    };
    loop {
        if Instant::now() >= deadline {
            finish(&mut out);
            return out;
        }
        if stage == ObserveStage::Observe {
            let Some(at) = attach_at else {
                finish(&mut out);
                return out;
            };
            if closed_at.is_none() && Instant::now() >= at + Duration::from_millis(window_ms) {
                if let Some(ch) = channel {
                    let _ = stream.write_all(&encode_frame(ch, KIND_CLOSE, &[]));
                }
                closed_at = Some(Instant::now());
            }
            if let Some(ct) = closed_at
                && Instant::now() >= ct + Duration::from_millis(80) {
                    finish(&mut out);
                    return out;
                }
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                finish(&mut out);
                return out;
            }
            Ok(n) => {
                let data = chunk[..n].to_vec();
                if stage == ObserveStage::Hello {
                    hello_buf.extend_from_slice(&data);
                    let Some(nl) = hello_buf.iter().position(|&b| b == b'\n') else {
                        continue;
                    };
                    let line = String::from_utf8_lossy(&hello_buf[..nl]).trim().to_string();
                    let rest: Vec<u8> = hello_buf[nl + 1..].to_vec();
                    hello_buf.clear();
                    let Some(hello_msg) = parse_json(&line) else {
                        out.error = Some("hello 响应非 JSON".to_string());
                        finish(&mut out);
                        return out;
                    };
                    if hello_msg.get("error").is_some_and(|e| !e.is_null()) {
                        let m = hello_msg["error"]
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("rpc_error");
                        out.error = Some(format!("hello 失败: {m}"));
                        finish(&mut out);
                        return out;
                    }
                    if hello_msg.pointer("/result/framed").and_then(Value::as_bool) != Some(true) {
                        out.error = Some("herdr-core 未启用 framed 协议".to_string());
                        finish(&mut out);
                        return out;
                    }
                    stage = ObserveStage::Get;
                    let req = serde_json::json!({
                        "jsonrpc": "2.0", "id": 1, "method": "terminal.get",
                        "params": { "terminal": term },
                    });
                    if let Err(e) =
                        stream.write_all(&encode_frame(0, KIND_DATA, format!("{req}").as_bytes()))
                    {
                        out.error = Some(e.to_string());
                        finish(&mut out);
                        return out;
                    }
                    if !rest.is_empty() {
                        // fallthrough: process `rest` as framed bytes below
                        let frames = match parser.feed(&rest) {
                            Ok(fr) => fr,
                            Err(e) => {
                                out.error = Some(e);
                                finish(&mut out);
                                return out;
                            }
                        };
                        for fr in frames {
                            if handle_observe_frame(
                                &mut stream,
                                &fr,
                                &mut stage,
                                term,
                                &mut out,
                                &mut channel,
                                &mut attach_at,
                            ) {
                                finish(&mut out);
                                return out;
                            }
                        }
                    }
                    continue;
                }
                let frames = match parser.feed(&data) {
                    Ok(fr) => fr,
                    Err(e) => {
                        out.error = Some(e);
                        finish(&mut out);
                        return out;
                    }
                };
                for fr in frames {
                    // Data frames on the observe channel are evidence only.
                    if let Some(ch) = channel
                        && fr.channel == ch
                            && fr.kind == KIND_DATA
                            && stage == ObserveStage::Observe
                        {
                            out.frames
                                .push(String::from_utf8_lossy(&fr.payload).into_owned());
                            continue;
                        }
                    if fr.channel == 0 && fr.kind == KIND_DATA
                        && handle_observe_frame(
                            &mut stream,
                            &fr,
                            &mut stage,
                            term,
                            &mut out,
                            &mut channel,
                            &mut attach_at,
                        ) {
                            finish(&mut out);
                            return out;
                        }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(e) => {
                out.error = Some(e.to_string());
                finish(&mut out);
                return out;
            }
        }
    }
}

/// Handles one channel-0 RPC frame during observe; `true` means finished
/// (error recorded in `out`), mirroring JS `onRpc`.
#[allow(clippy::too_many_arguments)]
fn handle_observe_frame(
    stream: &mut UnixStream,
    frame: &Frame,
    stage: &mut ObserveStage,
    term: &str,
    out: &mut ObserveRawOutcome,
    channel: &mut Option<u32>,
    attach_at: &mut Option<Instant>,
) -> bool {
    let text = String::from_utf8_lossy(&frame.payload);
    let Some(msg) = parse_json(&text) else {
        return false;
    };
    if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
        let label = match stage {
            ObserveStage::Get => "get",
            ObserveStage::Attach => "attach",
            ObserveStage::Hello => "hello",
            ObserveStage::Observe => "observe",
        };
        let m = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("rpc_error");
        out.error = Some(format!("{label} 失败: {m}"));
        return true;
    }
    match stage {
        ObserveStage::Get => {
            let r = msg.get("result").cloned().unwrap_or(Value::Null);
            let num = |v: Option<&Value>| {
                v.and_then(Value::as_f64)
                    .filter(|n| n.is_finite() && *n >= 1.0)
            };
            if let Some(c) = num(r.get("cols").or_else(|| r.pointer("/size/cols"))) {
                out.cols = c.floor() as u32;
            }
            if let Some(w) = num(r.get("rows").or_else(|| r.pointer("/size/rows"))) {
                out.rows = w.floor() as u32;
            }
            *stage = ObserveStage::Attach;
            let req = serde_json::json!({
                "jsonrpc": "2.0", "id": 2, "method": "terminal.attach",
                "params": {
                    "terminal": term, "observe": true, "history": 0,
                    "resize_notifications": false, "cols": out.cols, "rows": out.rows,
                },
            });
            if let Err(e) =
                stream.write_all(&encode_frame(0, KIND_DATA, format!("{req}").as_bytes()))
            {
                out.error = Some(e.to_string());
                return true;
            }
            false
        }
        ObserveStage::Attach => {
            let ch = msg
                .pointer("/result/channel")
                .and_then(Value::as_i64)
                .filter(|c| *c >= 0);
            let Some(ch) = ch else {
                out.error = Some("terminal.attach 缺少 channel".to_string());
                return true;
            };
            *channel = Some(ch as u32);
            *stage = ObserveStage::Observe;
            *attach_at = Some(Instant::now());
            false
        }
        ObserveStage::Hello | ObserveStage::Observe => false,
    }
}

/// Async observe (JS `observeRaw`): runs the blocking socket loop on a
/// blocking thread so callers never stall the executor.
pub async fn observe_raw(term: &str, ms: u64, socket_path: Option<PathBuf>) -> ObserveRawOutcome {
    let term = term.to_string();
    let result =
        tokio::task::spawn_blocking(move || observe_raw_sync(&term, ms, socket_path.as_deref()))
            .await;
    match result {
        Ok(o) => o,
        Err(e) => ObserveRawOutcome {
            frames: Vec::new(),
            bytes: 0,
            cols: 120,
            rows: 36,
            error: Some(format!("observe task failed: {e}")),
        },
    }
}

/// Cursor scan evidence (JS `scanCursor`): last absolute CUP plus DECTCEM
/// visibility from raw frames. Evidence only — never a VT emulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorScan {
    /// Whether any CUP was seen.
    pub has_cup: bool,
    /// Last CUP row.
    pub cup_row: Option<u32>,
    /// Last CUP column.
    pub cup_col: Option<u32>,
    /// Total CUP count.
    pub cup_count: usize,
    /// Last DECTCEM value (`"h"` show / `"l"` hide).
    pub dec25: Option<String>,
    /// Total joined byte length.
    pub bytes: usize,
    /// First frame byte length.
    pub first_frame_bytes: usize,
}

/// Scans raw observe frames for cursor evidence (JS `scanCursor`).
pub fn scan_cursor(frames: &[String]) -> CursorScan {
    let text = frames.concat();
    let cup_re = regex::Regex::new(r"\x1b\[(\d+);(\d+)H").expect("static regex");
    let vis_re = regex::Regex::new(r"\x1b\[\?25([hl])").expect("static regex");
    let mut last: Option<(u32, u32)> = None;
    let mut count = 0usize;
    for caps in cup_re.captures_iter(&text) {
        count += 1;
        let r = caps
            .get(1)
            .and_then(|g| g.as_str().parse().ok())
            .unwrap_or(0);
        let c = caps
            .get(2)
            .and_then(|g| g.as_str().parse().ok())
            .unwrap_or(0);
        last = Some((r, c));
    }
    let dec25 = vis_re
        .captures_iter(&text)
        .last()
        .and_then(|caps| caps.get(1).map(|g| g.as_str().to_string()));
    CursorScan {
        has_cup: last.is_some(),
        cup_row: last.map(|(r, _)| r),
        cup_col: last.map(|(_, c)| c),
        cup_count: count,
        dec25,
        bytes: text.len(),
        first_frame_bytes: frames.first().map(|f| f.len()).unwrap_or(0),
    }
}

/// Escapes raw frame bytes for probe evidence logs (JS `escapeBytes`):
/// ESC → `\x1b`, CR → `\r`, LF → `\n<LF>`.
pub fn escape_bytes(frames: &[String]) -> String {
    frames
        .concat()
        .replace('\u{1b}', "\\x1b")
        .replace('\r', "\\r")
        .replace('\n', "\\n\n")
}
