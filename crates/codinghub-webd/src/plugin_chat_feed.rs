//! 通用插件外部对话流扩展（chatFeedExtension）：发现、清洗、脱敏与控制转发。
//! 1:1 对应 `initializer/src/plugin-chat-feed.mjs` 与 `server.mjs:3238-3355`。
use crate::{auth::{AuthEngine, check_same_origin, json_resp}, guards::decode_uri_component, static_dist::RespBody};
use base64::Engine;
use codinghub_scaffold::allowlist::homedir;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use serde_json::{Map, Value, json};
use std::{collections::{BTreeMap, HashMap, HashSet}, env, fs, path::{Path, PathBuf}, process::Stdio, time::Duration};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, process::Command};

const PLUGIN_API_VERSION: &str = "plugin-api-v1";
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(25);
const REDACTED: &str = "[密钥已删除]";
const REDACT_CAP: usize = 4000;
const MAX_ACTION_BODY: usize = 16 * 1024 * 1024;
const MAX_CONTROL_STDOUT: usize = 16 * 1024 * 1024;
const MAX_RES_BYTES: usize = 2 * 1024 * 1024;
const SECRET_KWS: &[&str] = &["apikey", "password", "passwd", "pwd", "token", "secret", "authorization", "credential", "cookie"];
const ALLOWED_ACTIONS: &[&str] = &["load_older", "refresh", "start", "stop", "start_bridge", "stop_bridge", "send_message", "trigger_action", "read_resource", "wake_seat", "reload_tab", "reopen_tab", "close_tab", "switch_route", "refresh_models", "select_model"];
const SEAT_REQ_ACTIONS: &[&str] = &["load_older", "send_message", "trigger_action", "wake_seat", "reload_tab", "reopen_tab", "close_tab", "switch_route"];
const ATT_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
const RES_KINDS: &[&str] = &["markdown", "text", "code", "unsupported"];

#[derive(Debug, Clone)]
pub struct ChatFeedPlugin { pub name: String, pub title: String, pub plugin_root: PathBuf, pub status_hook_real: PathBuf, pub control_hook_real: PathBuf }

#[derive(Debug, Clone)]
pub struct FeedErr { pub status: u16, pub code: &'static str, pub error: String, pub extra: Map<String, Value> }
impl FeedErr {
    fn new(status: u16, code: &'static str, error: impl Into<String>) -> Self { Self { status, code, error: error.into(), extra: Map::new() } }
    fn into_response(self) -> Response<RespBody> {
        let mut obj = Map::new(); obj.insert("ok".into(), json!(false)); obj.insert("error".into(), json!(self.error)); obj.insert("code".into(), json!(self.code));
        for (k, v) in self.extra { obj.insert(k, v); } json_resp(StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Value::Object(obj), &[])
    }
}
pub fn is_chat_feed_plugin_name(name: &str) -> bool { let b = name.as_bytes(); (1..=64).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-')) }
pub fn is_allowed_chat_feed_action(action: &str) -> bool { ALLOWED_ACTIONS.contains(&action) }
fn is_switch_key(s: &str) -> bool { s.strip_prefix("plugin_").is_some_and(|r| !r.is_empty() && r.as_bytes()[0].is_ascii_alphanumeric() && r.bytes().skip(1).all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))) }
fn is_id_tok(s: &str, max: usize) -> bool { (1..=max).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b':')) }
fn has_ctrl(s: &str) -> bool { s.bytes().any(|b| b <= 0x1f || b == 0x7f) }
fn take(s: &str, max: usize) -> String { s.chars().take(max).collect() }
fn strip_ctrl(s: &str, max: usize) -> String { s.chars().filter(|c| (*c as u32) > 0x1f && (*c as u32) != 0x7f).collect::<String>().trim().chars().take(max).collect() }
fn trunc_utf8(s: &str, max: usize) -> &str { if s.len() <= max { s } else { let mut e = max; while e > 0 && !s.is_char_boundary(e) { e -= 1; } &s[..e] } }
fn clean_seat_id(raw: &str) -> Option<String> { let t = raw.trim(); (!t.is_empty() && t.chars().count() <= 120 && !has_ctrl(t)).then(|| t.to_string()) }
fn gstr<'a>(o: Option<&'a Map<String, Value>>, k: &str) -> Option<&'a str> { o?.get(k)?.as_str() }
fn gbool(o: Option<&Map<String, Value>>, k: &str) -> bool { o.and_then(|x| x.get(k)).and_then(Value::as_bool).unwrap_or(false) }
fn gu64(o: Option<&Map<String, Value>>, k: &str) -> Option<u64> { o?.get(k)?.as_u64() }
fn is_cjk(c: char) -> bool { matches!(c as u32, 0x3000..=0x303f | 0x3040..=0x30ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0xff00..=0xffef) }
fn is_word(c: char) -> bool { c.is_ascii_alphanumeric() || c == '_' }
fn is_ident(c: char) -> bool { c.is_ascii_alphanumeric() || c == '_' || c == '-' }
fn is_secret_key(k: &str) -> bool { let n: String = k.chars().filter(|c| *c != '_' && *c != '-').map(|c| c.to_ascii_lowercase()).collect(); SECRET_KWS.iter().any(|kw| n.contains(kw)) }
fn match_cs(c: &[char], i: usize, lit: &str) -> bool { let b = lit.as_bytes(); i + b.len() <= c.len() && b.iter().enumerate().all(|(k, x)| c[i + k] == *x as char) }
fn match_ci(c: &[char], i: usize, lit: &str) -> bool { let b = lit.as_bytes(); i + b.len() <= c.len() && b.iter().enumerate().all(|(k, x)| c[i + k].eq_ignore_ascii_case(&(*x as char))) }

/// 1. 单行归一（控制符→空格、合并空白、trim，先不截断）。
fn normalize_single_line(raw: &str) -> String {
    let (mut out, mut ws) = (String::with_capacity(raw.len()), true);
    for ch in raw.chars() { if (ch as u32) <= 0x1f || (ch as u32) == 0x7f || ch.is_whitespace() { if !ws { out.push(' '); ws = true; } } else { out.push(ch); ws = false; } }
    if out.ends_with(' ') { out.pop(); } out
}
/// 2. 脱敏前截断至 4,000 字符；若第 4,000 字符后紧跟非空白符，整段丢弃尾部 `\S+`。
fn truncate_for_redaction(text: &str) -> String {
    let c: Vec<char> = text.chars().collect(); if c.len() <= REDACT_CAP { return text.to_string(); }
    let mut end = REDACT_CAP; if !c[REDACT_CAP].is_whitespace() { while end > 0 && !c[end - 1].is_whitespace() { end -= 1; } }
    c[..end].iter().collect()
}
fn prefix_tok_end(c: &[char], i: usize) -> Option<usize> {
    if i > 0 && is_word(c[i - 1]) { return None; }
    type TokRule = (&'static str, fn(char) -> bool);
    let rules: &[TokRule] = &[
        ("github_pat_", is_word), ("sk_live_", is_ident), ("sk_test_", is_ident), ("glpat-", is_ident), ("AIza", is_ident),
        ("AKIA", |x| x.is_ascii_alphanumeric()), ("ghp_", is_word), ("gho_", is_word), ("ghs_", is_word),
        ("ghu_", is_word), ("ghr_", is_word), ("sk-", is_ident),
    ];
    for (pfx, pred) in rules { if match_cs(c, i, pfx) { let mut j = i + pfx.len(); while j < c.len() && pred(c[j]) { j += 1; } if j - (i + pfx.len()) >= 4 { return Some(j); } } }
    if match_cs(c, i, "xox") {
        let mut p = i + 3;
        if p < c.len() && c[p].is_ascii_lowercase() { p += 1; }
        if p < c.len() && c[p] == '-' { let mut j = p + 1; while j < c.len() && (c[j].is_ascii_alphanumeric() || c[j] == '-') { j += 1; } if j - (p + 1) >= 4 { return Some(j); } }
    }
    None
}
fn url_userinfo_span(c: &[char], i: usize) -> Option<(usize, usize)> {
    if i >= c.len() || !c[i].is_ascii_alphabetic() { return None; }
    let mut s = i + 1; while s < c.len() && s - i < 32 && (c[s].is_ascii_alphanumeric() || matches!(c[s], '+' | '.' | '-')) { s += 1; }
    if !match_cs(c, s, "://") { return None; }
    let (us, ok) = (s + 3, |x: char| !x.is_whitespace() && !matches!(x, '/' | '@' | ':') && !is_cjk(x));
    let mut u = us; while u < c.len() && u - us < 64 && ok(c[u]) { u += 1; }
    if u == us || u >= c.len() || c[u] != ':' { return None; }
    let ps = u + 1; let mut p = ps; while p < c.len() && p - ps < 256 && (ok(c[p]) || c[p] == ':') { p += 1; }
    (p > ps && p < c.len() && c[p] == '@').then_some((us, p + 1))
}
fn jwt_end(c: &[char], i: usize) -> Option<usize> {
    if (i > 0 && is_word(c[i - 1])) || !match_cs(c, i, "eyJ") { return None; }
    let mut j = i + 3;
    for seg in 0..3 {
        let st = j; while j < c.len() && is_ident(c[j]) { j += 1; }
        if j - st < 3 { return None; }
        if seg < 2 { if j >= c.len() || c[j] != '.' { return None; } j += 1; }
    }
    for _ in 0..2 { if j < c.len() && c[j] == '=' { j += 1; } }
    Some(j)
}
fn redact_named_secrets(text: &str) -> String {
    let c: Vec<char> = text.chars().collect();
    let (mut out, mut i) = (String::with_capacity(text.len()), 0);
    while i < c.len() {
        if i == 0 || !is_ident(c[i - 1]) {
            let mut p = i + usize::from(matches!(c[i], '"' | '\''));
            let ks = p; while p < c.len() && p - ks < 64 && is_ident(c[p]) { p += 1; }
            let mut q = p + usize::from(p < c.len() && matches!(c[p], '"' | '\''));
            while q < c.len() && c[q].is_whitespace() { q += 1; }
            if p > ks && q < c.len() && matches!(c[q], ':' | '=') {
                q += 1; while q < c.len() && c[q].is_whitespace() { q += 1; }
                if is_secret_key(&c[ks..p].iter().collect::<String>()) && q < c.len() {
                    if matches!(c[q], '"' | '\'') {
                        let (qt, mut v) = (c[q], q + 1);
                        while v < c.len() {
                            if c[v] == '\\' && v + 1 < c.len() { v += 2; continue; }
                            if c[v] == qt { break; }
                            v += 1;
                        }
                        if v > q + 1 && v < c.len() && c[v] == qt { out.extend(&c[i..=q]); out.push_str(REDACTED); out.push(qt); i = v + 1; continue; }
                    } else {
                        let mut v = q; while v < c.len() && !c[v].is_whitespace() && !is_cjk(c[v]) { v += 1; }
                        let val: String = c[q..v].iter().collect(); let core = val.trim_end_matches(['.', ',', ';', ':']);
                        if core.chars().count() >= 4 && !core.eq_ignore_ascii_case("bearer") && core != REDACTED { out.extend(&c[i..q]); out.push_str(REDACTED); out.push_str(&val[core.len()..]); i = v; continue; }
                    }
                }
            }
        }
        out.push(c[i]); i += 1;
    } out
}
/// 3. 令牌脱敏（纯 Rust 无 `regex`）。
pub fn redact_decision_question_tokens(text: &str) -> String {
    let c: Vec<char> = text.chars().collect();
    let (mut out, mut i) = (String::with_capacity(text.len()), 0);
    while i < c.len() {
        if match_cs(&c, i, "[CH-ID:") {
            let mut j = i + 7; while j < c.len() && !c[j].is_whitespace() && c[j] != ']' { j += 1; }
            out.push_str(REDACTED); i = j + usize::from(j < c.len() && c[j] == ']'); continue;
        }
        if (i == 0 || !is_word(c[i - 1])) && match_cs(&c, i, "CH-ID:") {
            let mut j = i + 6; while j < c.len() && (c[j].is_ascii_alphanumeric() || matches!(c[j], '.' | '_' | ':' | '-')) { j += 1; }
            if j > i + 6 { out.push_str(REDACTED); i = j; continue; }
        }
        if let Some((us, ae)) = url_userinfo_span(&c, i) { out.extend(&c[i..us]); out.push_str(REDACTED); out.push('@'); i = ae; continue; }
        if (i == 0 || !is_word(c[i - 1])) && match_ci(&c, i, "Bearer") {
            let mut j = i + 6; while j < c.len() && matches!(c[j], ' ' | '\t') { j += 1; }
            let ts = j; if j > i + 6 { while j < c.len() && (c[j].is_ascii_alphanumeric() || matches!(c[j], '-' | '_' | '~' | '+' | '/' | '=' | '.' | ':')) { j += 1; } }
            if j > ts && j - ts >= 6 { out.push_str("Bearer "); out.push_str(REDACTED); i = j; continue; }
        }
        if let Some(end) = jwt_end(&c, i).or_else(|| prefix_tok_end(&c, i)) { out.push_str(REDACTED); i = end; continue; }
        out.push(c[i]); i += 1;
    }
    redact_named_secrets(&out)
}
/// C1383/C1384 不可逆脱敏流水线：单行归一 → 4,000 字截断(去断词) → 令牌脱敏 → 160 字截断。
pub fn clean_decision_question(raw: &str) -> String { let n = normalize_single_line(raw); if n.is_empty() { String::new() } else { take(&redact_decision_question_tokens(&truncate_for_redaction(&n)), 160) } }

pub fn sanitize_delivery_lock(raw: Option<&Value>) -> Option<Value> {
    let o = raw?.as_object()?; let phase = o.get("phase")?.as_str()?.trim();
    if phase != "delivering_countdown" && phase != "delivering_locked" { return None; }
    let sec = o.get("countdownSec").and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0).map(|n| (n.floor() as u64).min(3600)).unwrap_or(0);
    let mut out = json!({ "phase": phase, "countdownSec": sec }); let m = out.as_object_mut().unwrap();
    match o.get("unlockAt") { Some(Value::String(s)) if !s.trim().is_empty() => { m.insert("unlockAt".into(), json!(take(s.trim(), 64))); } Some(Value::Null) => { m.insert("unlockAt".into(), Value::Null); } _ => {} }
    if let Some(r) = gstr(Some(o), "reason").map(|s| strip_ctrl(s, 64)).filter(|s| !s.is_empty()) { m.insert("reason".into(), json!(r)); }
    if let Some(q) = gu64(Some(o), "queueLength") { m.insert("queueLength".into(), json!(q.min(999))); } Some(out)
}
pub fn sanitize_model_control(raw: Option<&Value>) -> Option<Value> {
    let o = raw?.as_object()?;
    let (mut models, mut seen) = (Vec::new(), HashSet::new());
    for item in o.get("models").and_then(Value::as_array).into_iter().flatten() {
        if models.len() >= 100 { break; }
        let Some(mo) = item.as_object() else { continue };
        let id = gstr(Some(mo), "id").map(|s| strip_ctrl(s, 240)).unwrap_or_default();
        if id.is_empty() || !seen.insert(id.clone()) { continue; }
        let label = gstr(Some(mo), "label").map(|s| strip_ctrl(s, 240)).filter(|s| !s.is_empty()).unwrap_or_else(|| id.clone());
        models.push(json!({ "id": id, "label": label, "locked": gbool(Some(mo), "locked") }));
    }
    Some(json!({
        "currentModel": gstr(Some(o), "currentModel").map(|s| strip_ctrl(s, 240)).filter(|s| !s.is_empty()),
        "models": models, "menuCapturedAt": gstr(Some(o), "menuCapturedAt").map(|s| strip_ctrl(s, 64)).filter(|s| !s.is_empty()),
        "canSwitchModel": gbool(Some(o), "canSwitchModel"), "canRefreshModels": gbool(Some(o), "canRefreshModels"),
    }))
}
const SVG_TAGS: &[&str] = &["svg", "g", "path", "rect", "circle", "ellipse", "line", "polyline", "polygon", "defs", "clippath", "mask", "lineargradient", "radialgradient", "stop", "title"];
const SVG_ATTRS: &[&str] = &["viewbox", "width", "height", "fill", "fill-opacity", "fill-rule", "stroke", "stroke-width", "stroke-linecap", "stroke-linejoin", "stroke-opacity", "d", "x", "y", "x1", "y1", "x2", "y2", "cx", "cy", "r", "rx", "ry", "points", "transform", "id", "class", "clip-path", "mask", "opacity", "offset", "stop-color", "stop-opacity", "gradientunits", "gradienttransform", "maskunits", "clippathunits", "xmlns", "role", "aria-hidden", "focusable", "preserveaspectratio"];
fn is_safe_svg_attr_val(val: &str) -> bool {
    if val.bytes().any(|b| matches!(b, b'<' | b'>' | b'&')) { return false; }
    let lw = val.to_ascii_lowercase();
    if ["javascript:", "data:", "http:", "https:", "//"].iter().any(|p| lw.contains(p)) { return false; }
    let mut rest = lw.as_str();
    while let Some(pos) = rest.find("url(") {
        let after = &rest[pos + 4..];
        let Some(end) = after.find(')') else { return false };
        let Some(id) = after[..end].trim().strip_prefix('#') else { return false };
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) { return false; }
        rest = &after[end + 1..];
    }
    true
}
pub fn sanitize_inline_svg(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.len() > 16384 || t.bytes().any(|b| (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')) || b == 0x7f) { return None; }
    let lw = t.to_ascii_lowercase();
    if ["<!--", "<?", "<!doctype", "<![cdata["].iter().any(|p| lw.contains(p)) { return None; }
    if !lw.starts_with("<svg") || !lw.as_bytes().get(4).is_some_and(|b| b.is_ascii_whitespace() || matches!(*b, b'/' | b'>')) || !lw.ends_with("</svg>") { return None; }
    let (b, mut i) = (t.as_bytes(), 0usize);
    let is_name = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':');
    while i < b.len() {
        if b[i] == b'>' { return None; }
        if b[i] != b'<' { i += 1; continue; }
        i += 1;
        let closing = i < b.len() && b[i] == b'/';
        if closing { i += 1; }
        let ns = i; while i < b.len() && is_name(b[i]) { i += 1; }
        let tag = std::str::from_utf8(&b[ns..i]).ok()?.to_ascii_lowercase();
        if tag.is_empty() || !SVG_TAGS.contains(&tag.as_str()) { return None; }
        if closing {
            while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
            if i >= b.len() || b[i] != b'>' { return None; }
            i += 1; continue;
        }
        loop {
            let ws = i; while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
            if i >= b.len() { return None; }
            if b[i] == b'>' { i += 1; break; }
            if b[i] == b'/' { if b.get(i + 1) != Some(&b'>') { return None; } i += 2; break; }
            if i == ws { return None; }
            let as_ = i; while i < b.len() && is_name(b[i]) { i += 1; }
            let attr = std::str::from_utf8(&b[as_..i]).ok()?.to_ascii_lowercase();
            if attr.is_empty() || !SVG_ATTRS.contains(&attr.as_str()) { return None; }
            while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
            if b.get(i) != Some(&b'=') { return None; }
            i += 1; while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
            let Some(&qt @ (b'"' | b'\'')) = b.get(i) else { return None };
            i += 1; let vs = i; while i < b.len() && b[i] != qt { i += 1; }
            if i >= b.len() || !is_safe_svg_attr_val(std::str::from_utf8(&b[vs..i]).ok()?) { return None; }
            i += 1;
        }
    }
    Some(t.to_string())
}
pub fn sanitize_chat_seats(raw: Option<&Value>) -> Vec<Value> {
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    for item in raw.and_then(Value::as_array).into_iter().flatten() {
        if out.len() >= 50 { break; }
        let Some(o) = item.as_object() else { continue };
        let Some(id) = gstr(Some(o), "id").and_then(clean_seat_id) else { continue };
        if !seen.insert(id.clone()) { continue; }
        let caps = o.get("capabilities").and_then(Value::as_object);
        let nd = gbool(Some(o), "needsDecision");
        let dq = nd.then(|| gstr(Some(o), "decisionQuestion").map(clean_decision_question)).flatten().filter(|s| !s.is_empty());
        let dc = if nd { gu64(Some(o), "decisionCount").unwrap_or(1).clamp(1, 99) } else { 0 };
        let status = match gstr(Some(o), "status") { Some("online") => "online", Some("idle") => "idle", _ => "offline" };
    let mut seat = json!({ "id": id, "label": gstr(Some(o), "label").map(str::trim).filter(|s| !s.is_empty()).map(|s| take(s, 120)).unwrap_or_else(|| id.clone()), "status": status, "capabilities": { "canSend": gbool(caps, "canSend"), "canLoadOlder": gbool(caps, "canLoadOlder") }, "needsAttention": gbool(Some(o), "needsAttention"), "needsDecision": nd, "decisionQuestion": dq, "decisionCount": dc, "pendingActionsCount": gu64(Some(o), "pendingActionsCount").unwrap_or(0), "accountBound": gbool(Some(o), "accountBound") });
    let m = seat.as_object_mut().unwrap();
        if let Some(u) = gstr(Some(o), "updatedAt").map(str::trim).filter(|s| !s.is_empty()) { m.insert("updatedAt".into(), json!(take(u, 64))); }
        if let Some(n) = gu64(Some(o), "messageCount") { m.insert("messageCount".into(), json!(n)); }
        if let Some(p) = gstr(Some(o), "position").or_else(|| gstr(Some(o), "role")).map(|s| strip_ctrl(s, 64)).filter(|s| !s.is_empty()) { m.insert("position".into(), json!(p)); }
        if let Some(e) = gstr(Some(o), "engine").map(|s| strip_ctrl(s, 64)).filter(|s| !s.is_empty()) { m.insert("engine".into(), json!(e)); }
        if let Some(l) = gstr(Some(o), "engineLabel").map(|s| strip_ctrl(s, 120)).filter(|s| !s.is_empty()) { m.insert("engineLabel".into(), json!(l)); }
        if let Some(pid) = gu64(Some(o), "profileId") { m.insert("profileId".into(), json!(pid)); }
        if let Some(a) = gstr(Some(o), "account").map(|s| strip_ctrl(s, 160)).filter(|s| !s.is_empty()) { m.insert("account".into(), json!(a)); }
        if let Some(t) = o.get("tabOpen").and_then(Value::as_bool) { m.insert("tabOpen".into(), json!(t)); }
        if let Some(w) = gstr(Some(o), "authWarning").filter(|w| matches!(*w, "login_required" | "account_mismatch")) { m.insert("authWarning".into(), json!(w)); }
        if let Some(svg) = gstr(Some(o), "iconSvg").and_then(sanitize_inline_svg) { m.insert("iconSvg".into(), json!(svg)); }
        if let Some(dl) = sanitize_delivery_lock(o.get("deliveryLock")) { m.insert("deliveryLock".into(), dl); }
        if let Some(mc) = sanitize_model_control(o.get("modelControl")) { m.insert("modelControl".into(), mc); }
        if let Some(routes) = o.get("liveRoutes").and_then(Value::as_array) {
            let mut rmap: BTreeMap<u64, Option<String>> = BTreeMap::new();
            for r in routes { if rmap.len() < 16 && let Some(ro) = r.as_object() && let Some(pid) = gu64(Some(ro), "profileId") {
                rmap.entry(pid).or_insert_with(|| gstr(Some(ro), "account").map(|s| strip_ctrl(s, 160)).filter(|s| !s.is_empty()));
            }}
            m.insert("liveRoutes".into(), Value::Array(rmap.into_iter().map(|(pid, acc)| json!({ "profileId": pid, "account": acc })).collect()));
        }
        out.push(seat);
    }
    out
}
pub fn sanitize_chat_messages(raw: Option<&Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for item in raw.and_then(Value::as_array).into_iter().flatten() {
        if out.len() >= 500 { break; }
        let Some(o) = item.as_object() else { continue };
        let Some(role) = gstr(Some(o), "role").filter(|r| *r == "user" || *r == "assistant") else { continue };
        let mut images = Vec::new();
        for r in o.get("images").and_then(Value::as_array).into_iter().flatten() {
            if images.len() >= 8 { break; }
            let Some(src) = gstr(r.as_object(), "src").map(str::trim).filter(|s| !s.is_empty() && s.len() <= 2 * 1024 * 1024) else { continue };
            let lw = src.to_ascii_lowercase();
            let safe = (lw.starts_with("https://") && !has_ctrl(src)) || (["data:image/png;base64,", "data:image/jpeg;base64,", "data:image/jpg;base64,", "data:image/webp;base64,", "data:image/gif;base64,"].iter().any(|p| lw.starts_with(p)) && src.split_once(',').is_some_and(|(_, d)| !d.is_empty() && d.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b' ' | b'\n' | b'\r' | b'\t'))));
            if !safe { continue; }
            let mut e = json!({ "src": src });
            if let Some(alt) = gstr(r.as_object(), "alt").map(str::trim).filter(|s| !s.is_empty()) { e.as_object_mut().unwrap().insert("alt".into(), json!(take(alt, 200))); }
            images.push(e);
        }
        let text = match gstr(Some(o), "text") { Some(t) => t, None if !images.is_empty() => "", None => continue };
        let id = gstr(Some(o), "id").map(str::trim).filter(|s| !s.is_empty()).map(|s| take(s, 160)).unwrap_or_else(|| format!("msg-{}", out.len()));
        let mut msg = json!({ "id": id, "role": role, "ts": gstr(Some(o), "ts").map(str::trim).filter(|s| !s.is_empty()).map(|s| take(s, 64)), "text": trunc_utf8(text, 256 * 1024) });
        if let Some(seq) = gu64(Some(o), "seq") { msg.as_object_mut().unwrap().insert("seq".into(), json!(seq)); }
        if let Some(et) = gstr(Some(o), "end_ts").map(str::trim).filter(|s| !s.is_empty()) { msg.as_object_mut().unwrap().insert("end_ts".into(), json!(take(et, 64))); }
        if gbool(Some(o), "ts_approx") || gbool(Some(o), "tsApprox") { msg.as_object_mut().unwrap().insert("ts_approx".into(), json!(true)); }
        if !images.is_empty() { msg.as_object_mut().unwrap().insert("images".into(), Value::Array(images)); }
        out.push(msg);
    }
    out
}
pub fn sanitize_pending_actions(raw: Option<&Value>) -> Vec<Value> {
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    for item in raw.and_then(Value::as_array).into_iter().flatten() {
        if out.len() >= 10 { break; }
        let Some(o) = item.as_object() else { continue };
        let Some(id) = gstr(Some(o), "id").map(str::trim).filter(|s| is_id_tok(s, 64)) else { continue };
        if seen.contains(id) { continue; }
        let Some(title) = gstr(Some(o), "title").map(str::trim).filter(|s| !s.is_empty()).map(|s| take(s, 160)) else { continue };
        let (mut btns, mut seen_b) = (Vec::new(), HashSet::new());
        for rb in o.get("buttons").and_then(Value::as_array).into_iter().flatten() {
            if btns.len() >= 6 { break; }
            let Some(bo) = rb.as_object() else { continue };
            let Some(bid) = gstr(Some(bo), "id").map(str::trim).filter(|s| is_id_tok(s, 64)) else { continue };
            if !seen_b.insert(bid.to_string()) { continue; }
            let Some(lbl) = gstr(Some(bo), "label").map(str::trim).filter(|s| !s.is_empty()).map(|s| take(s, 64)) else { continue };
            let mut b = json!({ "id": bid, "label": lbl });
            if let Some(v) = gstr(Some(bo), "variant").filter(|v| matches!(*v, "primary" | "danger" | "secondary")) { b.as_object_mut().unwrap().insert("variant".into(), json!(v)); }
            btns.push(b);
        }
        if btns.is_empty() { continue; }
        seen.insert(id.to_string());
        let mut card = json!({ "id": id, "title": title, "buttons": btns });
        if let Some(s) = gstr(Some(o), "summary").map(str::trim).filter(|s| !s.is_empty()) { card.as_object_mut().unwrap().insert("summary".into(), json!(take(s, 600))); }
        out.push(card);
    }
    out
}
pub fn sanitize_send_attachments(raw: Option<&Value>) -> Result<Vec<Value>, (u16, &'static str, &'static str)> {
    let Some(val) = raw.filter(|v| !v.is_null()) else { return Ok(Vec::new()) };
    let Some(arr) = val.as_array() else { return Err((400, "invalid_attachments", "附件参数必须为数组")); };
    if arr.len() > 4 { return Err((400, "too_many_attachments", "单次最多发送 4 张图片")); }
    let (mut out, mut total) = (Vec::new(), 0usize);
    for (i, item) in arr.iter().enumerate() {
        let Some(o) = item.as_object() else { return Err((400, "invalid_attachment", "附件条目格式非法")); };
        let mime = gstr(Some(o), "mimeType").map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
        if !ATT_MIMES.contains(&mime.as_str()) { return Err((400, "invalid_attachment_type", "仅支持 PNG、JPEG、WebP 或 GIF 图片附件")); }
        let raw_d = gstr(Some(o), "dataBase64").map(str::trim).unwrap_or("");
        let data = if raw_d.to_ascii_lowercase().starts_with("data:image/") { raw_d.split_once(";base64,").map(|(_, d)| d).unwrap_or(raw_d) } else { raw_d };
        let stripped: String = data.chars().filter(|c| !c.is_whitespace()).collect();
        if stripped.is_empty() || !stripped.len().is_multiple_of(4) || !stripped.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')) {
            return Err((400, "invalid_attachment_data", "图片附件 Base64 数据非法"));
        }
        let dec = base64::engine::general_purpose::STANDARD.decode(&stripped).map_err(|_| (400, "invalid_attachment_data", "图片附件 Base64 数据非法"))?;
        if dec.is_empty() { return Err((400, "invalid_attachment_data", "图片附件内容不能为空")); }
        if dec.len() > 5 * 1024 * 1024 { return Err((400, "attachment_too_large", "单张图片附件超过 5 MiB 上限")); }
        total += dec.len(); if total > 10 * 1024 * 1024 { return Err((400, "attachments_total_too_large", "图片附件总大小超过 10 MiB 上限")); }
        let ext = if mime == "image/jpeg" { "jpg" } else { &mime[6..] };
        let name: String = gstr(Some(o), "name").map(str::trim).filter(|s| !s.is_empty()).map(|s| s.chars().map(|c| if (c as u32) <= 0x1f || (c as u32) == 0x7f || c == '/' || c == '\\' { '_' } else { c }).take(128).collect()).unwrap_or_else(|| format!("image-{}.{ext}", i + 1));
        out.push(json!({ "name": name, "mimeType": mime, "dataBase64": stripped }));
    }
    Ok(out)
}
pub fn sanitize_http_resource_url(raw: &str) -> Option<String> {
    if has_ctrl(raw) { return None; }
    let t = raw.trim();
    if t.is_empty() || t.chars().count() > 2048 { return None; }
    let lw = t.to_ascii_lowercase();
    let rest = lw.strip_prefix("http://").or_else(|| lw.strip_prefix("https://"))?;
    let host = rest.split(&['/', '?', '#'][..]).next().unwrap_or("");
    (!host.is_empty() && !host.contains(char::is_whitespace)).then(|| t.to_string())
}
pub fn parse_pagination_query(limit: Option<&str>, before: Option<&str>, since_rev: Option<&str>) -> Result<Map<String, Value>, (u16, &'static str, &'static str)> {
    let mut out = Map::new();
    if let Some(r) = limit.map(str::trim).filter(|s| !s.is_empty()) {
        out.insert("limit".into(), json!(r.parse::<u64>().ok().filter(|n| *n > 0 && r.bytes().all(|b| b.is_ascii_digit())).ok_or((400, "invalid_limit", "limit 必须为正整数"))?));
    }
    if let Some(r) = before.map(str::trim).filter(|s| !s.is_empty()) { if !is_id_tok(r, 80) { return Err((400, "invalid_before", "before 参数非法")); } out.insert("before".into(), json!(r)); }
    if let Some(r) = since_rev.map(str::trim).filter(|s| !s.is_empty()) {
        out.insert("sinceRev".into(), json!(r.parse::<u64>().ok().filter(|_| r.bytes().all(|b| b.is_ascii_digit())).ok_or((400, "invalid_since_rev", "sinceRev 必须为非负整数"))?));
    }
    Ok(out)
}
pub fn sanitize_chat_feed_status(plugin: &ChatFeedPlugin, raw: Option<&Value>) -> Value {
    let o = raw.and_then(Value::as_object);
    let mut out = json!({ "name": plugin.name, "title": plugin.title, "ready": gbool(o, "ready"), "connected": gbool(o, "connected"), "hint": gstr(o, "hint").map(|s| take(s, 1024)).unwrap_or_default(), "seats": sanitize_chat_seats(o.and_then(|x| x.get("seats"))) });
    let m = out.as_object_mut().unwrap();
    for k in ["bridgeRunning", "extensionConnected"] { if let Some(b) = o.and_then(|x| x.get(k)).and_then(Value::as_bool) { m.insert(k.into(), json!(b)); } }
    if let Some(dl) = sanitize_delivery_lock(o.and_then(|x| x.get("deliveryLock"))) { m.insert("deliveryLock".into(), dl); }
    out
}
pub fn sanitize_chat_feed_snapshot(seat_id: &str, raw: Option<&Value>) -> Value {
    let o = raw.and_then(Value::as_object);
    let mut out = json!({ "seatId": gstr(o, "seatId").and_then(clean_seat_id).unwrap_or_else(|| seat_id.to_string()), "connected": gbool(o, "connected"), "hasMore": gbool(o, "hasMore"), "loadingOlder": gbool(o, "loadingOlder"), "updatedAt": gstr(o, "updatedAt").map(str::trim).filter(|s| !s.is_empty()).map(|s| take(s, 64)), "messages": sanitize_chat_messages(o.and_then(|x| x.get("messages"))), "pendingActions": sanitize_pending_actions(o.and_then(|x| x.get("pendingActions"))) });
    let m = out.as_object_mut().unwrap();
    if let Some(b) = o.and_then(|x| x.get("unchanged")).and_then(Value::as_bool) { m.insert("unchanged".into(), json!(b)); }
    for k in ["rev", "totalCount"] { if let Some(n) = gu64(o, k) { m.insert(k.into(), json!(n)); } }
    if let Some(nb) = o.and_then(|x| x.get("nextBefore")) {
        match nb { Value::Null => { m.insert("nextBefore".into(), Value::Null); } Value::Number(n) if n.as_u64().is_some() => { m.insert("nextBefore".into(), nb.clone()); } Value::String(s) if is_id_tok(s.trim(), 80) => { m.insert("nextBefore".into(), json!(s.trim())); } _ => {} }
    }
    if let Some(dl) = sanitize_delivery_lock(o.and_then(|x| x.get("deliveryLock"))) { m.insert("deliveryLock".into(), dl); }
    if let Some(mc) = sanitize_model_control(o.and_then(|x| x.get("modelControl"))) { m.insert("modelControl".into(), mc); }
    out
}
pub fn sanitize_chat_resource_preview(requested_url: &str, raw: Option<&Value>) -> Value {
    let (o, sup) = (raw.and_then(Value::as_object), gbool(raw.and_then(Value::as_object), "supported"));
    let fb = requested_url.split_once("://").map(|(_, r)| r.split('/').next().unwrap_or(r)).unwrap_or(requested_url);
    let rk = gstr(o, "kind").map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
    let kind = if sup { if RES_KINDS.contains(&rk.as_str()) && rk != "unsupported" { rk.as_str() } else { "text" } } else { "unsupported" };
    let (content, truncated) = if sup { match gstr(o, "content") { Some(s) if s.len() > MAX_RES_BYTES => (trunc_utf8(s, MAX_RES_BYTES).to_string(), true), Some(s) => (s.to_string(), gbool(o, "truncated")), None => (String::new(), false) } } else { (String::new(), false) };
    let mut out = json!({ "supported": sup, "title": take(gstr(o, "title").map(str::trim).filter(|s| !s.is_empty()).unwrap_or(fb), 240), "kind": kind, "content": content, "truncated": truncated, "mimeType": gstr(o, "mimeType").map(|s| take(s.trim(), 120)).unwrap_or_default(), "url": gstr(o, "url").and_then(sanitize_http_resource_url).unwrap_or_else(|| requested_url.to_string()) });
    if let Some(r) = gstr(o, "reason").map(str::trim).filter(|s| !s.is_empty()) { out.as_object_mut().unwrap().insert("reason".into(), json!(take(r, 240))); } out
}
fn sanitize_action_result(action: &str, seat_id: &str, raw: Option<&Value>) -> Value {
    let o = raw.and_then(Value::as_object);
    let mut out = json!({ "ok": o.and_then(|x| x.get("ok")).and_then(Value::as_bool) != Some(false), "action": action });
    let m = out.as_object_mut().unwrap();
    let sid = if !seat_id.is_empty() { Some(seat_id.to_string()) } else { gstr(o, "seatId").and_then(clean_seat_id) };
    if let Some(s) = sid.as_deref() { m.insert("seatId".into(), json!(s)); }
    for k in ["sent", "triggered", "running", "connected", "bridgeRunning", "extensionConnected", "loadedMore", "queued"] { if let Some(b) = o.and_then(|x| x.get(k)).and_then(Value::as_bool) { m.insert(k.into(), json!(b)); } }
    for k in ["profileId", "totalCount"] { if let Some(n) = gu64(o, k) { m.insert(k.into(), json!(n)); } }
    for (k, max) in [("message", 512usize), ("error", 256), ("code", 64)] { if let Some(s) = gstr(o, k).map(str::trim).filter(|s| !s.is_empty()) { m.insert(k.into(), json!(take(s, max))); } }
    if let Some(fv) = o.and_then(|x| x.get("feed")).filter(|v| v.is_object()) { m.insert("feed".into(), sanitize_chat_feed_snapshot(sid.as_deref().unwrap_or(""), Some(fv))); }
    if let Some(mc) = sanitize_model_control(o.and_then(|x| x.get("modelControl"))).or_else(|| m.get("feed").and_then(|f| f.get("modelControl")).cloned()) { m.insert("modelControl".into(), mc); }
    out
}

pub fn get_plugins_dir() -> PathBuf {
    if let Ok(p) = env::var("CODINGHUB_PLUGINS_DIR") && !p.trim().is_empty() { return PathBuf::from(p.trim()); }
    env::var("XDG_CONFIG_HOME").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from).unwrap_or_else(|| homedir().join(".config")).join("codinghub").join("plugins")
}
pub fn resolve_plugin_hook_file(plugin_root: &Path, raw_hook: &str) -> Result<PathBuf, &'static str> {
    let t = raw_hook.trim(); if t.is_empty() { return Err("missing"); }
    let root_real = fs::canonicalize(plugin_root).map_err(|_| "missing")?;
    let hook_real = fs::canonicalize(root_real.join(t)).map_err(|_| "missing")?;
    if !hook_real.starts_with(&root_real) { return Err("escape"); }
    if !hook_real.is_file() { return Err("not_file"); }
    Ok(hook_real)
}
pub fn scan_chat_feed_plugins() -> Result<Vec<ChatFeedPlugin>, String> {
    let dir = get_plugins_dir();
    let mut enabled = HashMap::new();
    for raw in fs::read_to_string(dir.join("plugins.conf")).unwrap_or_default().lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if let Some((k, v)) = line.split_once('=') && is_switch_key(k.trim()) && matches!(v.trim(), "0" | "1") { enabled.insert(k.trim().to_string(), v.trim() == "1"); } }
    if !enabled.values().any(|&v| v) { return Ok(Vec::new()); }
    let Ok(rd) = fs::read_dir(&dir) else { return Ok(Vec::new()) };
    let (mut out, mut seen) = (Vec::new(), HashMap::<String, String>::new());
    for entry in rd.flatten() {
        let dn = entry.file_name().to_string_lossy().into_owned();
        if dn.starts_with('.') || !is_chat_feed_plugin_name(&dn) || !entry.path().is_dir() { continue; }
        let Ok(mr) = fs::canonicalize(entry.path().join("plugin.json")) else { continue };
        let Ok(Value::Object(doc)) = fs::read_to_string(&mr).ok().and_then(|s| serde_json::from_str(&s).ok()).ok_or(()) else { continue };
        if gstr(Some(&doc), "apiVersion") != Some(PLUGIN_API_VERSION) || !gstr(Some(&doc), "switchKey").is_some_and(|s| is_switch_key(s) && enabled.get(s) == Some(&true)) { continue; }
        let name = gstr(Some(&doc), "name").filter(|s| is_chat_feed_plugin_name(s)).unwrap_or(&dn).to_string();
        if let Some(prev) = seen.insert(name.clone(), dn.clone()) { return Err(format!("插件名冲突：{prev} 与 {dn} 均解析为 {name}")); }
        let (Some(root), Some(ext)) = (mr.parent().map(Path::to_path_buf), doc.get("chatFeedExtension").and_then(Value::as_object)) else { continue };
        let (Some(sh), Some(ch)) = (gstr(Some(ext), "statusHook"), gstr(Some(ext), "controlHook")) else { continue };
        let (Ok(status_hook_real), Ok(control_hook_real)) = (resolve_plugin_hook_file(&root, sh), resolve_plugin_hook_file(&root, ch)) else { continue };
        let title = gstr(Some(ext), "title").map(str::trim).filter(|s| !s.is_empty()).map(|s| take(s, 120)).unwrap_or_else(|| name.clone());
        out.push(ChatFeedPlugin { name, title, plugin_root: root, status_hook_real, control_hook_real });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}
fn find_plugin(name: &str) -> Option<ChatFeedPlugin> { is_chat_feed_plugin_name(name).then(|| scan_chat_feed_plugins().ok()?.into_iter().find(|p| p.name == name)).flatten() }

async fn run_hook(hook: &Path, cwd: &Path, payload: &Value, tout: Duration, max_out: usize) -> Option<Value> {
    let ext = hook.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if matches!(ext.as_str(), "js" | "mjs" | "cjs") { return None; }
    let mut cmd = Command::new(hook);
    cmd.current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = cmd.spawn().ok()?;
    let (mut stdin, mut stdout, mut stderr) = (child.stdin.take()?, child.stdout.take()?, child.stderr.take()?);
    let bytes = serde_json::to_vec(payload).ok()?;
    let res = tokio::time::timeout(tout, async move {
        let w = async move { for ch in bytes.chunks(64 * 1024) { if stdin.write_all(ch).await.is_err() { break; } } drop(stdin); };
        let r = async move { let (mut out, mut buf) = (Vec::new(), [0u8; 8192]); while let Ok(n) = stdout.read(&mut buf).await && n > 0 { if out.len() < max_out { let k = n.min(max_out - out.len()); out.extend_from_slice(&buf[..k]); } } out };
        let e = async move { let mut buf = [0u8; 4096]; while let Ok(n) = stderr.read(&mut buf).await && n > 0 {} };
        let (_, out, _) = tokio::join!(w, r, e);
        child.wait().await.ok()?.success().then_some(out)
    }).await.ok()??;
    serde_json::from_slice::<Value>(&res).ok().filter(Value::is_object)
}
async fn read_status(p: &ChatFeedPlugin, root: &Path) -> Value { sanitize_chat_feed_status(p, run_hook(&p.status_hook_real, &p.plugin_root, &json!({ "projectRoot": root.to_string_lossy() }), STATUS_TIMEOUT, 256 * 1024).await.as_ref()) }
pub async fn list_chat_feed_plugins(root: &Path) -> Result<Vec<Value>, String> { let mut out = Vec::new(); for p in &scan_chat_feed_plugins()? { out.push(read_status(p, root).await); } Ok(out) }

pub async fn get_chat_feed_messages(plugin_name: &str, seat_id: &str, root: &Path, limit: Option<&str>, before: Option<&str>, since_rev: Option<&str>) -> Result<Value, FeedErr> {
    if !is_chat_feed_plugin_name(plugin_name) { return Err(FeedErr::new(400, "invalid_plugin_name", "非法插件名")); }
    let Some(sid) = clean_seat_id(seat_id) else { return Err(FeedErr::new(400, "invalid_seat_id", "缺少或非法的 seatId 参数")); };
    let pag = parse_pagination_query(limit, before, since_rev).map_err(|(s, c, e)| FeedErr::new(s, c, e))?;
    let plugin = find_plugin(plugin_name).ok_or_else(|| FeedErr::new(404, "not_found", "插件未找到或未声明 chatFeedExtension"))?;
    let mut payload = json!({ "projectRoot": root.to_string_lossy(), "action": "get_messages", "seatId": sid });
    for (k, v) in pag { payload.as_object_mut().unwrap().insert(k, v); }
    let raw = run_hook(&plugin.control_hook_real, &plugin.plugin_root, &payload, CONTROL_TIMEOUT, MAX_CONTROL_STDOUT).await.ok_or_else(|| FeedErr::new(500, "control_hook_failed", "插件消息读取钩子执行失败"))?;
    if let Some(o) = raw.as_object() && o.get("ok").and_then(Value::as_bool) == Some(false) {
        let code = gstr(Some(o), "error").map(str::trim).unwrap_or("chat_feed_messages_failed");
        let st = if matches!(code, "invalid_limit" | "invalid_before" | "invalid_since_rev" | "missing_seat_id") { 400 } else { 500 };
        return Err(FeedErr::new(st, "chat_feed_messages_failed", take(gstr(Some(o), "message").unwrap_or(code), 256)));
    }
    Ok(sanitize_chat_feed_snapshot(&sid, Some(&raw)))
}
pub async fn fetch_chat_feed_resource(plugin_name: &str, url: &str, root: &Path) -> Result<Value, FeedErr> {
    if !is_chat_feed_plugin_name(plugin_name) { return Err(FeedErr::new(400, "invalid_plugin_name", "非法插件名")); }
    let Some(clean_url) = sanitize_http_resource_url(url) else { return Err(FeedErr::new(400, "invalid_url", "仅支持合法的 http:// 或 https:// 链接")); };
    let plugin = find_plugin(plugin_name).ok_or_else(|| FeedErr::new(404, "not_found", "插件未找到或未声明 chatFeedExtension"))?;
    let raw = run_hook(&plugin.control_hook_real, &plugin.plugin_root, &json!({ "projectRoot": root.to_string_lossy(), "action": "read_resource", "url": clean_url }), CONTROL_TIMEOUT, MAX_CONTROL_STDOUT).await;
    Ok(sanitize_chat_resource_preview(&clean_url, raw.as_ref()))
}
pub async fn perform_chat_feed_action(plugin_name: &str, body: &Map<String, Value>, root: &Path) -> Result<Value, FeedErr> {
    if !is_chat_feed_plugin_name(plugin_name) { return Err(FeedErr::new(400, "invalid_plugin_name", "非法插件名")); }
    let action = gstr(Some(body), "action").unwrap_or("");
    if !is_allowed_chat_feed_action(action) { return Err(FeedErr::new(400, "invalid_action", "非法外部对话流动作")); }
    let rs = gstr(Some(body), "seatId").unwrap_or("");
    let sid = if rs.is_empty() { None } else { clean_seat_id(rs) };
    let mut seat_err = false;
    if (!rs.is_empty() && sid.is_none()) || (SEAT_REQ_ACTIONS.contains(&action) && sid.is_none()) { seat_err = true; }
    if seat_err { return Err(FeedErr::new(400, "invalid_seat_id", format!("{action} 动作必须指定合法 seatId"))); }
    let mut payload = json!({ "projectRoot": root.to_string_lossy(), "action": action });
    let pm = payload.as_object_mut().unwrap();
    if let Some(ref s) = sid { pm.insert("seatId".into(), json!(s)); }
    match action {
        "switch_route" => { pm.insert("profileId".into(), json!(gu64(Some(body), "profileId").ok_or_else(|| FeedErr::new(400, "invalid_profile_id", "profileId 必须为非负整数"))?)); }
        "send_message" => {
            if body.get("text").is_some_and(|v| !v.is_string()) { return Err(FeedErr::new(400, "invalid_text", "发送内容格式非法")); }
            let text = gstr(Some(body), "text").unwrap_or("");
            let atts = sanitize_send_attachments(body.get("attachments")).map_err(|(s, c, e)| FeedErr::new(s, c, e))?;
            if text.trim().is_empty() && atts.is_empty() { return Err(FeedErr::new(400, "invalid_text", "发送内容不能为空")); }
            if text.len() > 64 * 1024 { return Err(FeedErr::new(400, "text_too_large", "发送内容超过 64 KiB 上限")); }
            pm.insert("text".into(), json!(text)); if !atts.is_empty() { pm.insert("attachments".into(), Value::Array(atts)); }
        }
        "trigger_action" => {
            let (aid, bid) = (gstr(Some(body), "actionId").map(str::trim).unwrap_or(""), gstr(Some(body), "buttonId").map(str::trim).unwrap_or(""));
            if !is_id_tok(aid, 64) || !is_id_tok(bid, 64) { return Err(FeedErr::new(400, "invalid_action_target", "缺少或非法的 actionId / buttonId 参数")); }
            pm.insert("actionId".into(), json!(aid)); pm.insert("buttonId".into(), json!(bid));
        }
        "select_model" => {
            let m = gstr(Some(body), "model").map(|s| strip_ctrl(s, 240)).unwrap_or_default();
            if m.is_empty() { return Err(FeedErr::new(400, "invalid_model", "model 必须为非空字符串")); }
            pm.insert("model".into(), json!(m));
        }
        _ => {}
    }
    let plugin = find_plugin(plugin_name).ok_or_else(|| FeedErr::new(404, "not_found", "插件未找到或未声明 chatFeedExtension"))?;
    if action == "send_message" || action == "trigger_action" {
        let can = read_status(&plugin, root).await.get("seats").and_then(Value::as_array)
            .and_then(|a| a.iter().find(|s| s.get("id").and_then(Value::as_str) == sid.as_deref()))
            .and_then(|s| s.pointer("/capabilities/canSend")).and_then(Value::as_bool) == Some(true);
        if !can { let (c, m) = if action == "trigger_action" { ("action_not_supported", "该席位不支持触发操作") } else { ("send_not_supported", "该席位不支持发送消息") }; return Err(FeedErr::new(403, c, m)); }
    }
    let raw = run_hook(&plugin.control_hook_real, &plugin.plugin_root, &payload, if action == "send_message" { SEND_TIMEOUT } else { CONTROL_TIMEOUT }, MAX_CONTROL_STDOUT).await.ok_or_else(|| FeedErr::new(500, "control_hook_failed", "插件控制钩子执行失败"))?;
    if let Some(o) = raw.as_object() && (gu64(Some(o), "statusCode") == Some(423) || matches!(gstr(Some(o), "code"), Some("DELIVERY_LOCKED" | "delivery_locked"))) {
        let mut e = FeedErr::new(423, "delivery_locked", take(gstr(Some(o), "message").unwrap_or("自动投递中，请稍候"), 256));
        if let Some(dl) = sanitize_delivery_lock(o.get("deliveryLock")) { e.extra.insert("deliveryLock".into(), dl); }
        return Err(e);
    }
    Ok(sanitize_action_result(action, sid.as_deref().unwrap_or(""), Some(&raw)))
}

fn parse_query(q: Option<&str>) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for p in q.unwrap_or("").split('&') { if let Some((k, v)) = p.split_once('=') && !k.is_empty() { let s = v.replace('+', " "); m.insert(k.into(), decode_uri_component(&s).unwrap_or(s)); } }
    m
}
fn resolve_root(dir: Option<&str>) -> PathBuf { dir.map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from("."))) }
async fn read_json_obj(req: Request<Incoming>, max: usize) -> Result<Map<String, Value>, FeedErr> {
    let (mut body, mut acc) = (req.into_body(), Vec::new());
    while let Some(f) = body.frame().await { let f = f.map_err(|_| FeedErr::new(400, "invalid_json", "非法 JSON 请求体"))?; if let Some(d) = f.data_ref() { if acc.len() + d.len() > max { return Err(FeedErr::new(413, "payload_too_large", "请求体超过大小限制")); } acc.extend_from_slice(d); } }
    match serde_json::from_slice::<Value>(&acc) { Ok(Value::Object(m)) => Ok(m), Ok(_) => Err(FeedErr::new(400, "invalid_body", "请求体必须为 JSON 对象")), Err(_) => Err(FeedErr::new(400, "invalid_json", "非法 JSON 请求体")) }
}
pub async fn handle_portal_plugin_chat_feeds_api(auth: &AuthEngine, req: Request<Incoming>, pathname: &str, query: Option<&str>) -> Response<RespBody> {
    let (method, headers) = (req.method().clone(), req.headers().clone());
    let ar = auth.verify_portal_auth(&headers).await;
    if !ar.authenticated { return FeedErr::new(401, "unauthorized", "未鉴权").into_response(); }
    let q = parse_query(query);
    if pathname == "/_portal/api/plugins/chat-feeds" {
        if !matches!(method, Method::GET | Method::HEAD) { return FeedErr::new(405, "method_not_allowed", "仅支持 GET").into_response(); }
        return match list_chat_feed_plugins(&resolve_root(q.get("dir").map(String::as_str))).await {
            Ok(feeds) => json_resp(StatusCode::OK, json!({ "ok": true, "feeds": feeds }), &[]),
            Err(e) => FeedErr::new(500, "chat_feed_list_failed", e).into_response(),
        };
    }
    let Some((raw_name, leaf)) = pathname.strip_prefix("/_portal/api/plugins/chat-feeds/").and_then(|r| r.split_once('/')) else { return FeedErr::new(404, "not_found", "接口不存在").into_response(); };
    if leaf.contains('/') { return FeedErr::new(404, "not_found", "接口不存在").into_response(); }
    let Some(name) = decode_uri_component(raw_name) else { return FeedErr::new(400, "invalid_plugin_name", "非法插件名").into_response(); };
    let root = resolve_root(q.get("dir").map(String::as_str));
    match leaf {
        "messages" => if !matches!(method, Method::GET | Method::HEAD) { FeedErr::new(405, "method_not_allowed", "仅支持 GET").into_response() } else { match get_chat_feed_messages(&name, q.get("seatId").map(String::as_str).unwrap_or(""), &root, q.get("limit").map(String::as_str), q.get("before").map(String::as_str), q.get("sinceRev").map(String::as_str)).await { Ok(feed) => json_resp(StatusCode::OK, json!({ "ok": true, "feed": feed }), &[]), Err(e) => e.into_response() } },
        "resource" => if !matches!(method, Method::GET | Method::HEAD) { FeedErr::new(405, "method_not_allowed", "仅支持 GET").into_response() } else { match fetch_chat_feed_resource(&name, q.get("url").map(String::as_str).unwrap_or(""), &root).await { Ok(resource) => json_resp(StatusCode::OK, json!({ "ok": true, "resource": resource }), &[]), Err(e) => e.into_response() } },
        "action" => {
            if method != Method::POST { return FeedErr::new(405, "method_not_allowed", "仅支持 POST").into_response(); }
            if ar.role == "watch" { return FeedErr::new(403, "forbidden_watch_role", "只读观察设备无权操作外部对话流插件").into_response(); }
            if let Err(reason) = check_same_origin(&method, &headers) { return FeedErr::new(403, "invalid_origin", reason).into_response(); }
            if !headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase().contains("application/json") {
                return FeedErr::new(415, "unsupported_media_type", "请求必须携带 Content-Type: application/json").into_response();
            }
            let body = match read_json_obj(req, MAX_ACTION_BODY).await { Ok(m) => m, Err(e) => return e.into_response() };
            let root = resolve_root(body.get("dir").and_then(Value::as_str).or_else(|| q.get("dir").map(String::as_str)));
            match perform_chat_feed_action(&name, &body, &root).await {
                Ok(result) => json_resp(StatusCode::OK, json!({ "ok": true, "result": result }), &[]), Err(e) => e.into_response(),
            }
        }
        _ => FeedErr::new(404, "not_found", "接口不存在").into_response(),
    }
}

#[cfg(test)] #[path = "plugin_chat_feed_tests.rs"] mod tests;
