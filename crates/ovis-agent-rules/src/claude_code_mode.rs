use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const REPL_TOOL: &str = "REPL";
pub const POLL_TOOL: &str = "Poll";

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplOutput {
    pub eval: u64,
    pub output: String,
    pub error: bool,
    pub at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplOutputOpt {
    pub eval: Option<u64>,
    pub output: String,
    pub error: bool,
    pub at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplDeliveries {
    pub outputs: Vec<ReplOutput>,
    pub other: Vec<String>,
}

fn dispatched_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\(dispatched #([0-9]{1,9})\)$").ok())
        .as_ref()
}

pub fn repl_dispatched(text: &str) -> Option<u64> {
    let re = dispatched_regex()?;
    let caps = re.captures(text.trim())?;
    caps.get(1)?.as_str().parse::<u64>().ok()
}

fn unescape_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"&(lt|gt|amp|quot|#39);").ok())
        .as_ref()
}

fn unescaped(text: &str) -> String {
    let Some(re) = unescape_regex() else {
        return text.to_string();
    };
    re.replace_all(text, |caps: &regex::Captures<'_>| {
        match caps.get(1).map_or("", |m| m.as_str()) {
            "lt" => "<",
            "gt" => ">",
            "amp" => "&",
            "quot" => "\"",
            _ => "'",
        }
    })
    .into_owned()
}

fn is_js_ws(c: char) -> bool {
    c.is_whitespace() && c != '\u{0085}'
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let mut search_from = 0usize;
    while let Some(rel) = tag[search_from..].find(&needle) {
        let pos = search_from + rel;
        if let Some(prev) = tag[..pos].chars().next_back() {
            if is_js_ws(prev) {
                let val_start = pos + needle.len();
                if let Some(end_rel) = tag[val_start..].find('"') {
                    return Some(tag[val_start..val_start + end_rel].to_string());
                }
                return None;
            }
        }
        search_from = pos + 1;
    }
    None
}

fn eval_number_str(s: &str) -> Option<u64> {
    if (1..=9).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<u64>().ok()
    } else {
        None
    }
}

fn eval_number_value(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(num) => {
            if let Some(u) = num.as_u64() {
                return (u <= MAX_SAFE_INTEGER).then_some(u);
            }
            if let Some(f) = num.as_f64() {
                if f.is_finite() && f >= 0.0 && f <= (MAX_SAFE_INTEGER as f64) && f.fract() == 0.0 {
                    return Some(f as u64);
                }
            }
            None
        }
        Value::String(s) => eval_number_str(s),
        _ => None,
    }
}

fn as_text(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if let Some(s) = value.as_str() {
        return s.to_string();
    }
    let Ok(flat) = serde_json::to_string(value) else {
        return String::new();
    };
    if flat.len() <= 2000 {
        serde_json::to_string_pretty(value).unwrap_or(flat)
    } else {
        flat
    }
}

fn is_failed_status(status: &str) -> bool {
    matches!(
        status,
        "threw" | "error" | "failed" | "rejected" | "refused"
    )
}

const CHILD_TAGS: &[&str] = &["log", "result", "error", "refused"];

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn starts_with_child_boundary(s: &str) -> bool {
    let rest = s.strip_prefix("</").or_else(|| s.strip_prefix('<'));
    let Some(rest) = rest else {
        return false;
    };
    for &tag in CHILD_TAGS {
        if let Some(after) = rest.strip_prefix(tag) {
            let next_is_word = after.as_bytes().first().copied().is_some_and(is_word_byte);
            if !next_is_word {
                return true;
            }
        }
    }
    false
}

/// Linear-time parser matching JS `CHILD` regex:
/// `/<(log|result|error|refused)(?:\s[^>]*)?(?:\/>|>((?:(?!<\/?(?:log|result|error|refused)\b)[\s\S])*)<\/\1>)/g`
fn children_output(body: &str) -> Option<(String, bool)> {
    let mut parts: Vec<String> = Vec::new();
    let mut is_error = false;
    let mut found = false;
    let mut pos = 0usize;

    while let Some(rel_lt) = body[pos..].find('<') {
        let open_start = pos + rel_lt;
        let after_lt = &body[open_start + 1..];

        let matched_tag = CHILD_TAGS.iter().copied().find(|&tag| {
            let Some(after_tag) = after_lt.strip_prefix(tag) else {
                return false;
            };
            after_tag.starts_with("/>")
                || after_tag.starts_with('>')
                || after_tag.chars().next().is_some_and(is_js_ws)
        });

        let Some(tag) = matched_tag else {
            pos = open_start + 1;
            continue;
        };

        let after_tag_idx = open_start + 1 + tag.len();
        let after_tag = &body[after_tag_idx..];

        let (self_closing, tag_end, attrs_have_lt) = if after_tag.starts_with("/>") {
            (true, after_tag_idx + 2, false)
        } else if after_tag.starts_with('>') {
            (false, after_tag_idx + 1, false)
        } else {
            // Must have whitespace followed by [^>]* then /> or >
            let Some(gt_rel) = after_tag.find('>') else {
                pos = open_start + 1;
                continue;
            };
            let gt_idx = after_tag_idx + gt_rel;
            let attrs = &body[after_tag_idx..gt_idx];
            let has_lt = attrs.contains('<');
            if attrs.ends_with('/') {
                (true, gt_idx + 1, has_lt)
            } else {
                (false, gt_idx + 1, has_lt)
            }
        };

        if self_closing {
            found = true;
            if tag == "error" || tag == "refused" {
                is_error = true;
            }
            if tag == "log" {
                parts.push(String::new());
            }
            pos = tag_end;
            continue;
        }

        let content_start = tag_end;
        let close_tag = format!("</{tag}>");
        let mut scan = content_start;
        let mut closed = false;
        let mut blocked_at: Option<usize> = None;

        while let Some(next_lt_rel) = body[scan..].find('<') {
            let lt_idx = scan + next_lt_rel;
            let slice = &body[lt_idx..];
            if slice.starts_with(&close_tag) {
                found = true;
                if tag == "error" || tag == "refused" {
                    is_error = true;
                }
                parts.push(unescaped(&body[content_start..lt_idx]));
                pos = lt_idx + close_tag.len();
                closed = true;
                break;
            }
            if starts_with_child_boundary(slice) {
                blocked_at = Some(lt_idx);
                break;
            }
            scan = lt_idx + 1;
        }

        if !closed {
            if attrs_have_lt {
                pos = open_start + 1;
            } else if let Some(next_candidate) = blocked_at {
                pos = next_candidate;
            } else {
                break;
            }
        }
    }

    if found {
        Some((parts.join("\n"), is_error))
    } else {
        None
    }
}

struct JsonBody {
    eval: Option<u64>,
    output: String,
    error: bool,
}

fn json_output(body: &str) -> Option<JsonBody> {
    let text = body.trim();
    if !text.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let record = value.as_object()?;
    if !["eval", "log", "result", "error", "text"]
        .iter()
        .any(|key| record.contains_key(*key))
    {
        return None;
    }
    let logs: Vec<String> = match record.get("log") {
        Some(Value::Array(items)) => items.iter().map(|v| as_text(Some(v))).collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    };
    let error = record.contains_key("error")
        || record
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(is_failed_status);
    let end_val = if record.contains_key("error") {
        record.get("error")
    } else if record.contains_key("result") {
        record.get("result")
    } else {
        record.get("text")
    };
    let end = as_text(end_val);
    let mut combined = logs;
    if !end.is_empty() {
        combined.push(end);
    }
    Some(JsonBody {
        eval: eval_number_value(record.get("eval")),
        output: combined.join("\n"),
        error,
    })
}

fn event_output(open: &str, body: &str) -> Option<ReplOutput> {
    if attribute(open, "kind").as_deref() != Some("repl-eval") {
        return None;
    }
    let json = json_output(body);
    let children = if json.is_none() {
        children_output(body)
    } else {
        None
    };
    let n = attribute(open, "eval")
        .as_deref()
        .and_then(eval_number_str)
        .or_else(|| json.as_ref().and_then(|j| j.eval))?;
    let (output, read_error) = if let Some(j) = json {
        (j.output, j.error)
    } else if let Some(c) = children {
        c
    } else {
        (unescaped(body.trim()), false)
    };
    let status = attribute(open, "status");
    let error = read_error || status.as_deref().is_some_and(is_failed_status);
    Some(ReplOutput {
        eval: n,
        output,
        error,
        at: attribute(open, "at"),
    })
}

fn event_open_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"^<event nonce="([A-Za-z0-9_-]+)"[^>]*>"#).ok())
        .as_ref()
}

fn event_close_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"</event(?: nonce="[A-Za-z0-9_-]+")?>"#).ok())
        .as_ref()
}

fn events(text: &str, nonces: Option<&HashSet<String>>) -> Vec<(String, String)> {
    let Some(open_re) = event_open_regex() else {
        return Vec::new();
    };
    let Some(close_re) = event_close_regex() else {
        return Vec::new();
    };
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    for (at, line) in text.split('\n').enumerate() {
        if let Some(caps) = open_re.captures(line) {
            let whole = caps.get(0).map_or("", |m| m.as_str());
            let nonce = caps.get(1).map_or("", |m| m.as_str());
            let allowed = match nonces {
                None => at == 0,
                Some(set) => set.contains(nonce),
            };
            if allowed {
                found.push((whole.to_string(), vec![line[whole.len()..].to_string()]));
                continue;
            }
        }
        if let Some((_, body_lines)) = found.last_mut() {
            body_lines.push(line.to_string());
        }
    }
    found
        .into_iter()
        .map(|(open, body_lines)| {
            if open.ends_with("/>") {
                return (open, String::new());
            }
            let joined = body_lines.join("\n");
            let last_close = close_re.find_iter(&joined).last();
            let body = match last_close {
                Some(m) => joined[..m.start()].to_string(),
                None => joined.trim_end().to_string(),
            };
            (open, body)
        })
        .collect()
}

fn system_nonces_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<system>authentic event nonces for this delivery:([^\n]*)").ok())
        .as_ref()
}

fn dash_split_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s[—–-]\s").ok()).as_ref()
}

fn nonce_sep_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\s,]+").ok()).as_ref()
}

fn is_valid_nonce(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn delivery_nonces(text: &str) -> HashSet<String> {
    let line = system_nonces_regex()
        .and_then(|re| re.captures(text))
        .and_then(|caps| caps.get(1))
        .map_or("", |m| m.as_str());
    let list = dash_split_regex()
        .and_then(|re| re.split(line).next())
        .unwrap_or(line);
    let Some(sep) = nonce_sep_regex() else {
        return HashSet::new();
    };
    sep.split(list)
        .filter(|tok| is_valid_nonce(tok))
        .map(str::to_string)
        .collect()
}

pub fn repl_deliveries(text: &str, envelope: bool) -> ReplDeliveries {
    let mut outputs = Vec::new();
    let mut other = Vec::new();
    let nonces = if envelope {
        None
    } else {
        Some(delivery_nonces(text))
    };
    for (open, body) in events(text, nonces.as_ref()) {
        if let Some(output) = event_output(&open, &body) {
            outputs.push(output);
        } else {
            let kind = attribute(&open, "kind");
            if kind.as_deref() != Some("repl-status") && kind.as_deref() != Some("repl-eval") {
                other.push(unescaped(body.trim()));
            }
        }
    }
    ReplDeliveries { outputs, other }
}

fn repl_output_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)^\s*(<repl-output(?:\s[^>]*)?>)(.*)</repl-output>\s*$").ok())
        .as_ref()
}

pub fn repl_output(text: &str) -> Option<ReplOutputOpt> {
    let re = repl_output_regex()?;
    let caps = re.captures(text)?;
    let open = caps.get(1)?.as_str();
    let body = caps.get(2)?.as_str();
    let (output, error) = children_output(body).unwrap_or_else(|| (unescaped(body.trim()), false));
    let eval = attribute(open, "eval").as_deref().and_then(eval_number_str);
    Some(ReplOutputOpt {
        eval,
        output,
        error,
        at: None,
    })
}

pub fn virtual_call_output(entry: &Value) -> Option<String> {
    let obj = entry.as_object()?;
    if obj.get("isVirtual") != Some(&Value::Bool(true)) {
        return None;
    }
    let result = obj.get("toolUseResult")?.as_object()?;
    let mut streams: Vec<&str> = Vec::new();
    if let Some(stdout) = result.get("stdout").and_then(Value::as_str) {
        if !stdout.is_empty() {
            streams.push(stdout);
        }
    }
    if let Some(stderr) = result.get("stderr").and_then(Value::as_str) {
        if !stderr.is_empty() {
            streams.push(stderr);
        }
    }
    if !streams.is_empty() {
        return Some(streams.join("\n"));
    }
    if let Some(interp) = result
        .get("returnCodeInterpretation")
        .and_then(Value::as_str)
    {
        if !interp.is_empty() {
            return Some(interp.to_string());
        }
    }
    if let Some(content) = result
        .get("file")
        .and_then(Value::as_object)
        .and_then(|file| file.get("content"))
        .and_then(Value::as_str)
    {
        return Some(content.to_string());
    }
    None
}
