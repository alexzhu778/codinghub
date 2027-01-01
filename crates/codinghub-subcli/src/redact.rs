//! Secret redaction and merge-gate scanning, ported from
//! `scripts/redact-secrets.mjs`.
//!
//! Two strictly separated behaviours:
//! - [`redact_secrets`]: best-effort erasure for archived text (named
//!   secrets, bearer tokens, standalone credential shapes, private-key
//!   blocks) replaced by [`REDACTED_SECRET`]; names/quotes preserved.
//! - [`scan_secrets_for_merge_gate`] / [`scan_diff_for_secrets_detailed`]:
//!   strict fail-closed merge gate that only blocks hardcoded literals
//!   with random-looking features (entropy/distinct/sequence checks),
//!   honouring the per-line allow marker [`SECRET_SCAN_ALLOW_MARKER`]
//!   (the only recognised allow marker — legacy behaviour).
//!
//! Scan results only ever carry file/line/rule names, never values.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

/// Replacement marker used by [`redact_secrets`].
pub const REDACTED_SECRET: &str = "[密钥已删除]";

/// Per-line merge-gate allow marker (`secret-scan:allow`).
pub const SECRET_SCAN_ALLOW_MARKER: &str = "secret-scan:allow";

/// Returns true when the line carries the (only) allow marker.
pub fn line_allows_secret_scan(line: &str) -> bool {
    line.contains(SECRET_SCAN_ALLOW_MARKER)
}

/// Length in UTF-16 code units — exactly JS `String.length`.
/// All merge-gate length checks use this (an emoji counts 2).
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Rule names reported by the loose scan ([`scan_secrets_in_text`]).
pub const SECRET_RULES: &[&str] = &[
    "named-secret",
    "bearer-token",
    "sk-secret",
    "stripe-key",
    "github-token",
    "google-api-key",
    "jwt",
    "private-key",
];

fn is_secret_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.'
}

/// Gate-extra sensitive names (JS `GATE_SENSITIVE_NAME_RE`):
/// like the loose-scan keywords PLUS `access[_-]?key`.
const GATE_EXTRA_KEYWORDS: &[&str] = &[
    "api_key",
    "api-key",
    "apikey",
    "access_key",
    "access-key",
    "accesskey",
    "password",
    "passwd",
    "token",
    "secret",
    "pepper",
    "credential",
    "authorization",
    "cookie",
];

const SECRET_NAME_KEYWORDS: &[&str] = &[
    "api_key",
    "api-key",
    "apikey",
    "password",
    "passwd",
    "token",
    "secret",
    "pepper",
    "credential",
    "authorization",
    "cookie",
];

/// Finds a keyword match starting at char index `i` (case-insensitive).
/// Returns the matched length in chars, preferring the longest keyword.
fn keyword_match_at(chars: &[char], i: usize) -> Option<usize> {
    keyword_match_at_in(chars, i, SECRET_NAME_KEYWORDS)
}

fn keyword_match_at_in(chars: &[char], i: usize, keywords: &[&str]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for kw in keywords {
        let klen = kw.chars().count();
        if i + klen > chars.len() {
            continue;
        }
        let mut ok = true;
        for (off, kch) in kw.chars().enumerate() {
            if chars[i + off].to_ascii_lowercase() != kch {
                ok = false;
                break;
            }
        }
        if ok && best.is_none_or(|b| klen > b) {
            best = Some(klen);
        }
    }
    best
}

fn is_exempt_secret_value(name: &str, value: &str) -> bool {
    if value.chars().count() < 16
        || value == REDACTED_SECRET
        || value.chars().any(char::is_whitespace)
    {
        return true;
    }
    if value.starts_with('$') {
        return true;
    }
    if value.starts_with('<') && value.ends_with('>') {
        return true;
    }
    let lower = name.to_lowercase();
    if !value.is_empty()
        && value.chars().all(|c| c.is_ascii_digit())
        && (lower.ends_with("tokens")
            || lower.ends_with("token_count")
            || lower.ends_with("count")
            || lower.ends_with("usage")
            || lower.ends_with("used"))
    {
        return true;
    }
    false
}

fn chars_to_string(chars: &[char]) -> String {
    chars.iter().collect()
}

/// Extracts the value following a secret name ending at char index
/// `name_end`, mirroring `redactNamedSecrets` value parsing.
/// Returns `(value, value_start, value_end_exclusive)` where the range
/// covers the raw value token (excluding surrounding quotes).
fn extract_value_token(chars: &[char], name_end: usize) -> Option<(String, usize, usize)> {
    let mut i = name_end;
    if chars.get(i) == Some(&'\\') && chars.get(i + 1) == Some(&'"') {
        i += 2;
    } else if matches!(chars.get(i), Some(&'"') | Some(&'\'') | Some(&'`')) {
        i += 1;
    }
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }
    if !matches!(chars.get(i), Some(':') | Some('=')) {
        return None;
    }
    i += 1;
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }
    if i >= chars.len() {
        return None;
    }
    if chars[i] == '\\' && chars.get(i + 1) == Some(&'"') {
        let mut j = i + 2;
        let mut closed = false;
        while j < chars.len() {
            if chars[j] == '\\' && chars.get(j + 1) == Some(&'"') {
                closed = true;
                break;
            }
            let c = chars[j];
            if c == '\\' {
                j += 2;
                continue;
            }
            if c == '"' || c == ' ' || c == '\t' || c == '\r' || c == '\n' {
                break;
            }
            j += 1;
        }
        if !closed {
            return None;
        }
        return Some((chars_to_string(&chars[i + 2..j]), i + 2, j));
    }
    let quote = chars[i];
    if quote == '"' || quote == '\'' || quote == '`' {
        let mut j = i + 1;
        let mut closed = false;
        while j < chars.len() {
            let c = chars[j];
            if c == '\\' {
                j += 2;
                continue;
            }
            if c == quote {
                closed = true;
                break;
            }
            if c == ' ' || c == '\t' || c == '\r' || c == '\n' {
                break;
            }
            j += 1;
        }
        if !closed {
            return None;
        }
        return Some((chars_to_string(&chars[i + 1..j]), i + 1, j));
    }
    let mut j = i;
    while j < chars.len() {
        let c = chars[j];
        if c == ' '
            || c == '\t'
            || c == '\r'
            || c == '\n'
            || c == '"'
            || c == '\''
            || c == '`'
            || c == ','
            || c == ';'
            || c == '}'
            || c == ']'
            || c == ')'
        {
            break;
        }
        j += 1;
    }
    if j == i {
        return None;
    }
    Some((chars_to_string(&chars[i..j]), i, j))
}

fn redact_named_secrets(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut cursor = 0usize;
    let mut last_start: i64 = -1;
    let mut last_end: i64 = -1;
    let mut i = 0usize;
    while i < chars.len() {
        let Some(klen) = keyword_match_at(&chars, i) else {
            i += 1;
            continue;
        };
        let m_index = i;
        i += 1;
        if (m_index as i64) >= last_start && (m_index as i64) < last_end {
            continue;
        }
        let mut start = m_index;
        while start > 0 && is_secret_name_char(chars[start - 1]) {
            start -= 1;
        }
        let mut end = m_index + klen;
        while end < chars.len() && is_secret_name_char(chars[end]) {
            end += 1;
        }
        last_start = start as i64;
        last_end = end as i64;
        if start < cursor {
            continue;
        }
        let name = chars_to_string(&chars[start..end]);
        let Some((value, v_start, v_end)) = extract_value_token(&chars, end) else {
            continue;
        };
        if is_exempt_secret_value(&name, &value) {
            continue;
        }
        out.extend_from_slice(&chars[cursor..v_start]);
        out.extend(REDACTED_SECRET.chars());
        cursor = v_end;
    }
    out.extend_from_slice(&chars[cursor..]);
    out.into_iter().collect()
}

fn is_private_key_header(header: &str) -> bool {
    let h = header.trim();
    let Some(core) = h.strip_suffix("PRIVATE KEY") else {
        return false;
    };
    core.is_empty()
        || core.ends_with(' ') && core.chars().all(|c| c.is_ascii_uppercase() || c == ' ')
}

fn redact_private_key_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    let bytes = text.as_bytes();
    while search < text.len() {
        let Some(begin) = find_substr(text, "-----BEGIN ", search) else {
            break;
        };
        let header_start = begin + "-----BEGIN ".len();
        let Some(header_end_rel) = find_substr(text, "-----", header_start) else {
            break;
        };
        let header = &text[header_start..header_end_rel];
        if !is_private_key_header(header) {
            search = header_end_rel + 5;
            continue;
        }
        let mut end_search = header_end_rel + 5;
        let mut matched: Option<usize> = None;
        while end_search < text.len() {
            let Some(end_begin) = find_substr(text, "-----END ", end_search) else {
                break;
            };
            let eh_start = end_begin + "-----END ".len();
            let Some(eh_end_rel) = find_substr(text, "-----", eh_start) else {
                break;
            };
            let eh = &text[eh_start..eh_end_rel];
            if is_private_key_header(eh) {
                matched = Some(eh_end_rel + 5);
                break;
            }
            end_search = eh_end_rel + 5;
        }
        match matched {
            Some(block_end) => {
                out.push_str(&text[cursor..begin]);
                out.push_str(REDACTED_SECRET);
                cursor = block_end;
                search = block_end;
            }
            None => break,
        }
        let _ = bytes;
    }
    out.push_str(&text[cursor..]);
    out
}

fn find_substr(text: &str, needle: &str, from: usize) -> Option<usize> {
    if from > text.len() {
        return None;
    }
    text[from..].find(needle).map(|p| p + from)
}

fn bearer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(Bearer[ \t]+)[A-Za-z0-9\-_~+/=.:]{8,}").expect("bearer regex")
    })
}

fn standalone_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\b(?:sk-[A-Za-z0-9\-_]{8,}|sk_(?:live|test)_[A-Za-z0-9\-_]{8,}|(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{8,}|github_pat_[A-Za-z0-9_]{8,}|AIza[A-Za-z0-9\-_]{8,}|ya29\.[A-Za-z0-9\-_]{8,}|1//0[A-Za-z0-9\-_]{8,}|GOCSPX-[A-Za-z0-9\-_]{8,}|eyJ[A-Za-z0-9\-_]{3,}\.eyJ[A-Za-z0-9\-_]{3,}\.[A-Za-z0-9\-_=]+)",
        )
        .expect("standalone regex")
    })
}

/// Archive redaction: private-key blocks, named secrets, bearer tokens
/// and standalone credential shapes are replaced by
/// [`REDACTED_SECRET`]. Idempotent; bare hashes, placeholders, short
/// values and ordinary prose are left untouched.
pub fn redact_secrets(text: &str) -> String {
    let after_pk = redact_private_key_blocks(text);
    let after_named = redact_named_secrets(&after_pk);
    let after_bearer = bearer_re().replace_all(&after_named, |caps: &regex::Captures<'_>| {
        format!("{}{}", &caps[1], REDACTED_SECRET)
    });
    standalone_re()
        .replace_all(&after_bearer, REDACTED_SECRET)
        .into_owned()
}

/// One loose-scan hit: 1-based line plus rule name (never the value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretHit {
    /// 1-based line number.
    pub line: i64,
    /// Rule name.
    pub rule: String,
}

fn loose_rule_regexes() -> Vec<(&'static str, Regex)> {
    vec![
        (
            "bearer-token",
            Regex::new(r"(?i)\bBearer[ \t]+[A-Za-z0-9\-_~+/=.:]{8,}").expect("re"),
        ),
        (
            "sk-secret",
            Regex::new(r"\bsk-[A-Za-z0-9\-_]{8,}").expect("re"),
        ),
        (
            "stripe-key",
            Regex::new(r"\bsk_(?:live|test)_[A-Za-z0-9\-_]{8,}").expect("re"),
        ),
        (
            "github-token",
            Regex::new(
                r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{8,}|github_pat_[A-Za-z0-9_]{8,})",
            )
            .expect("re"),
        ),
        (
            "google-api-key",
            Regex::new(
                r"\b(?:AIza[A-Za-z0-9\-_]{8,}|ya29\.[A-Za-z0-9\-_]{8,}|1//0[A-Za-z0-9\-_]{8,}|GOCSPX-[A-Za-z0-9\-_]{8,})",
            )
            .expect("re"),
        ),
        (
            "jwt",
            Regex::new(r"\beyJ[A-Za-z0-9\-_]{3,}\.eyJ[A-Za-z0-9\-_]{3,}\.[A-Za-z0-9\-_=]+")
                .expect("re"),
        ),
    ]
}

/// Loose scan used for archived text: named secrets (same exemptions as
/// [`redact_secrets`]), bearer/standalone shapes, private-key headers.
/// Returns hits sorted by line then rule, deduplicated per line+rule.
pub fn scan_secrets_in_text(text: &str) -> Vec<SecretHit> {
    let mut hits: Vec<SecretHit> = Vec::new();
    let mut seen: BTreeSet<(i64, String)> = BTreeSet::new();
    let mut add = |line: i64, rule: &str, hits: &mut Vec<SecretHit>| {
        if seen.insert((line, rule.to_string())) {
            hits.push(SecretHit {
                line,
                rule: rule.to_string(),
            });
        }
    };
    let rules = loose_rule_regexes();
    for (idx, line_text) in text.lines().enumerate() {
        let line_no = (idx + 1) as i64;
        let chars: Vec<char> = line_text.chars().collect();
        let mut last_start: i64 = -1;
        let mut last_end: i64 = -1;
        let mut i = 0usize;
        while i < chars.len() {
            let Some(klen) = keyword_match_at(&chars, i) else {
                i += 1;
                continue;
            };
            let m_index = i;
            i += 1;
            if (m_index as i64) >= last_start && (m_index as i64) < last_end {
                continue;
            }
            let mut start = m_index;
            while start > 0 && is_secret_name_char(chars[start - 1]) {
                start -= 1;
            }
            let mut end = m_index + klen;
            while end < chars.len() && is_secret_name_char(chars[end]) {
                end += 1;
            }
            last_start = start as i64;
            last_end = end as i64;
            let name = chars_to_string(&chars[start..end]);
            // Gate-style stricter extraction for bare values (token charset).
            let value = extract_value_token(&chars, end).map(|(v, _, _)| v);
            let Some(value) = value else { continue };
            if !value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-~+/=.:!@#$%^&*?".contains(c))
                && extract_was_quoted(&chars, end)
            {
                // Quoted values keep redact semantics; bare non-token
                // values are rejected below via token check only when
                // the raw token was bare. Approximated by re-checking:
                // quoted extraction already bounded the token.
            }
            if is_exempt_secret_value(&name, &value) {
                continue;
            }
            add(line_no, "named-secret", &mut hits);
        }
        for (rule, re) in &rules {
            if re.is_match(line_text) {
                add(line_no, rule, &mut hits);
            }
        }
    }
    // Private-key headers (cross-line, report header line only).
    let pk_re = Regex::new(r"-----BEGIN (?:[A-Z]+ )*PRIVATE KEY-----").expect("re");
    for m in pk_re.find_iter(text) {
        let line = text[..m.start()].matches('\n').count() as i64 + 1;
        add(line, "private-key", &mut hits);
    }
    hits.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.rule.cmp(&b.rule)));
    hits
}

fn extract_was_quoted(chars: &[char], name_end: usize) -> bool {
    let i = name_end;
    if chars.get(i) == Some(&'\\') && chars.get(i + 1) == Some(&'"') {
        return true;
    }
    matches!(chars.get(i), Some(&'"') | Some(&'\'') | Some(&'`'))
}

// ============================================================================
// Strict merge gate
// ============================================================================

const GATE_PLACEHOLDER_WORDS: &[&str] = &[
    "test",
    "example",
    "mock",
    "fake",
    "dummy",
    "invalid",
    "sample",
    "placeholder",
    "redacted",
    "bogus",
    "changeme",
    "notreal",
    "donotuse",
    "donotlog",
];

const GATE_CODE_EXTENSIONS: &[&str] = &[
    ".js", ".mjs", ".cjs", ".ts", ".tsx", ".jsx", ".rs", ".py", ".pyw", ".java", ".go", ".c", ".h",
    ".cpp", ".cc", ".cxx", ".hpp", ".cs", ".rb", ".php", ".swift", ".kt", ".kts", ".scala", ".lua",
    ".pl", ".pm", ".r", ".vue", ".svelte", ".sh", ".bash", ".zsh", ".ps1",
];

fn gate_file_extension(file_name: &str) -> String {
    let base = file_name.rsplit(['/', '\\']).next().unwrap_or(file_name);
    match base.rfind('.') {
        Some(pos) if !base[..pos].is_empty() && !base[pos + 1..].contains(['/', '\\']) => {
            base[pos..].to_lowercase()
        }
        _ => String::new(),
    }
}

fn has_gate_placeholder(value: &str) -> bool {
    let lower = value.to_lowercase();
    GATE_PLACEHOLDER_WORDS.iter().any(|w| lower.contains(w))
}

fn gate_shannon_entropy(value: &str) -> f64 {
    let mut counts: BTreeMap<char, usize> = BTreeMap::new();
    for ch in value.chars() {
        *counts.entry(ch).or_insert(0) += 1;
    }
    // JS: counts iterate code points, but p = n / text.length
    // where text.length counts UTF-16 code units.
    let len = utf16_len(value) as f64;
    if len == 0.0 {
        return 0.0;
    }
    counts
        .values()
        .map(|&n| {
            let p = n as f64 / len;
            -p * p.log2()
        })
        .sum()
}

fn gate_distinct_count(value: &str) -> usize {
    value.chars().collect::<BTreeSet<char>>().len()
}

fn has_gate_same_char_run(value: &str, min_run: usize) -> bool {
    let mut run = 1usize;
    let mut prev: Option<char> = None;
    for ch in value.chars() {
        if Some(ch) == prev {
            run += 1;
            if run >= min_run {
                return true;
            }
        } else {
            run = 1;
            prev = Some(ch);
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq)]
enum SeqMode {
    Digit,
    Alpha,
    Hex,
}

fn seq_pos(ch: char, mode: SeqMode) -> i32 {
    let lower = ch.to_ascii_lowercase();
    match mode {
        SeqMode::Digit => {
            if lower.is_ascii_digit() {
                (lower as i32) - ('0' as i32)
            } else {
                -1
            }
        }
        SeqMode::Alpha => {
            if lower.is_ascii_alphabetic() {
                (lower as i32) - ('a' as i32)
            } else {
                -1
            }
        }
        SeqMode::Hex => "0123456789abcdef"
            .find(lower)
            .map(|p| p as i32)
            .unwrap_or(-1),
    }
}

fn gate_sequence_run_in_string(text: &str, min_run: usize) -> bool {
    for mode in [SeqMode::Digit, SeqMode::Alpha, SeqMode::Hex] {
        for dir in [1i32, -1i32] {
            let mut run = 0usize;
            let mut prev: Option<i32> = None;
            for ch in text.chars() {
                let pos = seq_pos(ch, mode);
                if pos < 0 {
                    run = 0;
                    prev = None;
                    continue;
                }
                match prev {
                    None => run = 1,
                    Some(p) => {
                        let step_ok = if mode == SeqMode::Digit {
                            let diff = ((pos - p) % 10 + 10) % 10;
                            if dir == 1 { diff == 1 } else { diff == 9 }
                        } else {
                            if dir == 1 { pos == p + 1 } else { pos == p - 1 }
                        };
                        run = if step_ok { run + 1 } else { 1 };
                    }
                }
                if run >= min_run {
                    return true;
                }
                prev = Some(pos);
            }
        }
    }
    false
}

fn has_gate_sequential_run(value: &str, min_run: usize) -> bool {
    if gate_sequence_run_in_string(value, min_run) {
        return true;
    }
    let mut deduped = String::new();
    let mut prev: Option<char> = None;
    for ch in value.chars() {
        if Some(ch) != prev {
            deduped.push(ch);
            prev = Some(ch);
        }
    }
    deduped != value && gate_sequence_run_in_string(&deduped, min_run)
}

fn gate_word_core(segment: &str) -> Option<String> {
    // JS: /^[A-Za-z]+$/ or /^[A-Za-z]+\d+$/ or /^\d+[A-Za-z]+$/
    let chars: Vec<char> = segment.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let lead_letters = chars.iter().take_while(|c| c.is_ascii_alphabetic()).count();
    let lead_digits = chars.iter().take_while(|c| c.is_ascii_digit()).count();
    let shape_ok = (lead_letters == chars.len())
        || (lead_letters >= 1
            && lead_letters < chars.len()
            && chars[lead_letters..].iter().all(|c| c.is_ascii_digit()))
        || (lead_digits >= 1
            && lead_digits < chars.len()
            && chars[lead_digits..].iter().all(|c| c.is_ascii_alphabetic()));
    if !shape_ok {
        return None;
    }
    let letters: String = segment
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .collect();
    if letters.chars().count() < 2 {
        return None;
    }
    if letters != letters.to_lowercase() && letters != letters.to_uppercase() {
        return None;
    }
    Some(letters.to_lowercase())
}

fn has_gate_word_phrase(value: &str) -> bool {
    let segments: Vec<&str> = value
        .split(['-', '_', '.'])
        .filter(|s| !s.is_empty())
        .collect();
    if segments.len() >= 2 {
        let mut word_count = 0usize;
        let mut other_count = 0usize;
        for seg in &segments {
            if gate_word_core(seg).is_some() {
                word_count += 1;
            } else if !seg.chars().all(|c| c.is_ascii_digit()) {
                other_count += 1;
            }
        }
        if word_count >= 3 {
            return true;
        }
        if word_count >= 2 && other_count == 0 {
            return true;
        }
    }
    // JS: /^[A-Za-z]+\d*$/ only (letters, then optional trailing digits)
    let letters_then_digits = {
        let vchars: Vec<char> = value.chars().collect();
        let lead = vchars
            .iter()
            .take_while(|c| c.is_ascii_alphabetic())
            .count();
        lead >= 1 && vchars[lead..].iter().all(|c| c.is_ascii_digit())
    };
    if letters_then_digits {
        let stripped: String = value
            .chars()
            .rev()
            .skip_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        // split camelCase boundaries (lower->upper, upper-run->Upper+lower)
        let mut parts: Vec<String> = Vec::new();
        let chars: Vec<char> = stripped.chars().collect();
        let mut start = 0usize;
        for i in 1..chars.len() {
            let prev = chars[i - 1];
            let cur = chars[i];
            let next_lower = chars.get(i + 1).is_some_and(|c| c.is_ascii_lowercase());
            let boundary = (prev.is_ascii_lowercase() && cur.is_ascii_uppercase())
                || (prev.is_ascii_uppercase() && cur.is_ascii_uppercase() && next_lower);
            if boundary {
                parts.push(chars[start..i].iter().collect());
                start = i;
            }
        }
        if start < chars.len() {
            parts.push(chars[start..].iter().collect());
        }
        if parts.len() >= 3 && parts.iter().all(|p| p.chars().count() >= 3) {
            return true;
        }
    }
    false
}

fn is_gate_path_or_url(value: &str) -> bool {
    let lower = value.to_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ftp://")
        || lower.starts_with("www.")
    {
        return true;
    }
    if value.contains("://") {
        return true;
    }
    if value.starts_with("~/")
        || value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with('/')
    {
        return true;
    }
    if value.contains('\\') {
        return true;
    }
    if value.contains('/') && value.contains('.') {
        return true;
    }
    if value.contains('/') {
        let parts: Vec<&str> = value.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() >= 2
            && parts
                .iter()
                .all(|p| gate_word_core(p).is_some() || p.chars().all(|c| c.is_ascii_digit()))
        {
            return true;
        }
    }
    false
}

fn has_gate_low_random_signals(value: &str) -> bool {
    has_gate_placeholder(value)
        || has_gate_sequential_run(value, 8)
        || has_gate_same_char_run(value, 4)
        || has_gate_word_phrase(value)
}

fn is_gate_generic_random(value: &str, min_length: usize) -> bool {
    if utf16_len(value) < min_length {
        return false;
    }
    if has_gate_low_random_signals(value) {
        return false;
    }
    if gate_distinct_count(value) < 8 {
        return false;
    }
    if gate_shannon_entropy(value) < 2.8 {
        return false;
    }
    true
}

fn is_gate_prefixed_random(core: &str, min_length: usize) -> bool {
    if utf16_len(core) < min_length {
        return false;
    }
    if has_gate_low_random_signals(core) {
        return false;
    }
    if gate_distinct_count(core) < 4 {
        return false;
    }
    if gate_shannon_entropy(core) < 1.8 {
        return false;
    }
    true
}

fn is_gate_jwt_candidate(candidate: &str) -> bool {
    let parts: Vec<&str> = candidate.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    if parts.iter().any(|p| utf16_len(p) < 8) {
        return false;
    }
    if !parts[0].starts_with("eyJ") || !parts[1].starts_with("eyJ") {
        return false;
    }
    if utf16_len(candidate) < 32 {
        return false;
    }
    if has_gate_placeholder(candidate) {
        return false;
    }
    if parts
        .iter()
        .any(|p| has_gate_sequential_run(p, 8) || has_gate_same_char_run(p, 5))
    {
        return false;
    }
    if gate_distinct_count(candidate) < 8 {
        return false;
    }
    if gate_shannon_entropy(candidate) < 2.8 {
        return false;
    }
    true
}

fn find_all<'a>(re: &Regex, text: &'a str) -> Vec<&'a str> {
    re.find_iter(text).map(|m| m.as_str()).collect()
}

fn gate_strong_rules_for_line(line: &str) -> BTreeSet<String> {
    let mut rules: BTreeSet<String> = BTreeSet::new();
    let sk_re = Regex::new(r"\bsk-(?:ant-)?[A-Za-z0-9][A-Za-z0-9_\-]*").expect("re");
    for cand in find_all(&sk_re, line) {
        if has_gate_placeholder(cand) {
            continue;
        }
        let core = cand.strip_prefix("sk-ant-").unwrap_or_else(|| &cand[3..]);
        if is_gate_prefixed_random(core, 16) {
            rules.insert("sk-secret".to_string());
        }
    }
    let stripe_re = Regex::new(r"\bsk_(?:live|test)_[A-Za-z0-9][A-Za-z0-9_\-]*").expect("re");
    for cand in find_all(&stripe_re, line) {
        if has_gate_placeholder(cand) {
            continue;
        }
        if is_gate_prefixed_random(&cand[8..], 16) {
            rules.insert("stripe-key".to_string());
        }
    }
    let gh_re = Regex::new(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]+").expect("re");
    for cand in find_all(&gh_re, line) {
        if has_gate_placeholder(cand) {
            continue;
        }
        if is_gate_prefixed_random(&cand[4..], 20) {
            rules.insert("github-token".to_string());
        }
    }
    let ghp_re = Regex::new(r"\bgithub_pat_[A-Za-z0-9_]+").expect("re");
    for cand in find_all(&ghp_re, line) {
        if has_gate_placeholder(cand) {
            continue;
        }
        if is_gate_prefixed_random(&cand[11..], 20) {
            rules.insert("github-token".to_string());
        }
    }
    let aiza_re = Regex::new(r"\bAIza[A-Za-z0-9_\-]+").expect("re");
    for cand in find_all(&aiza_re, line) {
        if has_gate_placeholder(cand) {
            continue;
        }
        if is_gate_prefixed_random(&cand[4..], 20) {
            rules.insert("google-api-key".to_string());
        }
    }
    let ya_re = Regex::new(r"\bya29\.[A-Za-z0-9_\-]+").expect("re");
    for cand in find_all(&ya_re, line) {
        if has_gate_placeholder(cand) {
            continue;
        }
        if is_gate_prefixed_random(&cand[5..], 20) {
            rules.insert("google-api-key".to_string());
        }
    }
    let gocspx_re = Regex::new(r"\bGOCSPX-[A-Za-z0-9_\-]+").expect("re");
    for cand in find_all(&gocspx_re, line) {
        if has_gate_placeholder(cand) {
            continue;
        }
        if is_gate_prefixed_random(&cand[7..], 16) {
            rules.insert("google-api-key".to_string());
        }
    }
    let refresh_re = Regex::new(r"\b1//0[A-Za-z0-9_\-]+").expect("re");
    for cand in find_all(&refresh_re, line) {
        if has_gate_placeholder(cand) {
            continue;
        }
        if is_gate_prefixed_random(&cand[4..], 16) {
            rules.insert("google-api-key".to_string());
        }
    }
    let jwt_re =
        Regex::new(r"\beyJ[A-Za-z0-9_\-]+\.eyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+").expect("re");
    for cand in find_all(&jwt_re, line) {
        if is_gate_jwt_candidate(cand) {
            rules.insert("jwt".to_string());
        }
    }
    let akia_re = Regex::new(r"\bAKIA[0-9A-Z]{16}\b").expect("re");
    for cand in find_all(&akia_re, line) {
        if has_gate_placeholder(cand) {
            continue;
        }
        rules.insert("aws-access-key".to_string());
    }
    let slack_re = Regex::new(r"\bxox[baprs]-[0-9A-Za-z\-]{10,}").expect("re");
    for cand in find_all(&slack_re, line) {
        let candidate = cand.trim_end_matches('-');
        if utf16_len(candidate) < 15 {
            continue;
        }
        if has_gate_placeholder(candidate) {
            continue;
        }
        let core = &candidate[5..];
        if utf16_len(core) < 10 {
            continue;
        }
        if has_gate_same_char_run(core, 4) {
            continue;
        }
        if gate_distinct_count(core) < 8 {
            continue;
        }
        if gate_shannon_entropy(core) < 2.8 {
            continue;
        }
        rules.insert("slack-token".to_string());
    }
    rules
}

fn gate_bearer_rules_for_line(line: &str, rules: &mut BTreeSet<String>) {
    let re = Regex::new(r"\bBearer[ \t]+([A-Za-z0-9\-_~+/=.:]{8,})").expect("re");
    for caps in re.captures_iter(line) {
        let raw_token_full = caps[1].to_string();
        let raw_token = raw_token_full.strip_suffix('.').unwrap_or(&raw_token_full);
        if let Some(eq) = raw_token.find('=')
            && eq + 2 < raw_token.len()
        {
            continue;
        }
        let token = raw_token.trim_end_matches('=');
        if utf16_len(token) < 20 {
            continue;
        }
        if has_gate_placeholder(token) {
            continue;
        }
        if token.contains('.') {
            if is_gate_jwt_candidate(token) {
                rules.insert("bearer-token".to_string());
                continue;
            }
            let segs: Vec<&str> = token.split('.').filter(|s| !s.is_empty()).collect();
            if segs.len() < 2 || segs.iter().any(|s| utf16_len(s) < 8) {
                continue;
            }
            if segs.iter().any(|s| has_gate_low_random_signals(s)) {
                continue;
            }
            if gate_distinct_count(token) < 8 || gate_shannon_entropy(token) < 2.8 {
                continue;
            }
            rules.insert("bearer-token".to_string());
            continue;
        }
        if has_gate_low_random_signals(token) {
            continue;
        }
        if gate_distinct_count(token) < 6 {
            continue;
        }
        if gate_shannon_entropy(token) < 2.5 {
            continue;
        }
        rules.insert("bearer-token".to_string());
    }
}

#[derive(Debug, Clone, PartialEq)]
enum GateValueKind {
    Quoted,
    Template,
    Bare,
}

#[derive(Debug, Clone)]
struct GateExtracted {
    value: String,
    kind: GateValueKind,
    value_start: usize,
    /// JS `valueEnd` semantics for the concatenation check.
    value_end: usize,
}

fn extract_gate_named_value(chars: &[char], name_end: usize) -> Option<GateExtracted> {
    let mut i = name_end;
    if chars.get(i) == Some(&'\\') && chars.get(i + 1) == Some(&'"') {
        i += 2;
    } else if matches!(chars.get(i), Some(&'"') | Some(&'\'') | Some(&'`')) {
        i += 1;
    }
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }
    let sep = *chars.get(i)?;
    if sep != ':' && sep != '=' {
        return None;
    }
    if sep == ':' && chars.get(i + 1) == Some(&':') {
        return None;
    }
    if sep == '=' && chars.get(i + 1) == Some(&'=') {
        return None;
    }
    i += 1;
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }
    if i >= chars.len() {
        return None;
    }
    if chars[i] == '\\' && chars.get(i + 1) == Some(&'"') {
        let mut j = i + 2;
        let mut closed = false;
        while j < chars.len() {
            if chars[j] == '\\' && chars.get(j + 1) == Some(&'"') {
                closed = true;
                break;
            }
            let c = chars[j];
            if c == '\\' {
                j += 2;
                continue;
            }
            if c == '"' || c == ' ' || c == '\t' {
                return None;
            }
            j += 1;
        }
        if !closed {
            return None;
        }
        return Some(GateExtracted {
            value: chars_to_string(&chars[i + 2..j]),
            kind: GateValueKind::Quoted,
            value_start: i,
            value_end: j + 1,
        });
    }
    // Transparent wrappers: Some("...") / String("...") etc.
    let rest = chars_to_string(&chars[i..]);
    for wrapper in [
        "Some(",
        "String(",
        "str(",
        "Optional(",
        "Box(",
        "Arc(",
        "Rc(",
        "Ok(",
    ] {
        if let Some(after) = rest.strip_prefix(wrapper) {
            let mut q = i + wrapper.chars().count();
            while matches!(chars.get(q), Some(' ') | Some('\t')) {
                q += 1;
            }
            if matches!(chars.get(q), Some(&'"') | Some(&'\'') | Some(&'`')) {
                let _ = after;
                i = q;
            }
            break;
        }
    }
    let quote = chars[i];
    if quote == '"' || quote == '\'' || quote == '`' {
        let mut j = i + 1;
        let mut closed = false;
        while j < chars.len() {
            let c = chars[j];
            if c == '\\' {
                j += 2;
                continue;
            }
            if c == quote {
                closed = true;
                break;
            }
            if c == ' ' || c == '\t' {
                return None;
            }
            j += 1;
        }
        if !closed {
            return None;
        }
        return Some(GateExtracted {
            value: chars_to_string(&chars[i + 1..j]),
            kind: if quote == '`' {
                GateValueKind::Template
            } else {
                GateValueKind::Quoted
            },
            value_start: i,
            value_end: j,
        });
    }
    let mut j = i;
    while j < chars.len() {
        let c = chars[j];
        if c == ' '
            || c == '\t'
            || c == '"'
            || c == '\''
            || c == '`'
            || c == ','
            || c == ';'
            || c == '}'
            || c == ']'
            || c == ')'
            || c == '('
            || c == '['
        {
            break;
        }
        j += 1;
    }
    if j == i {
        return None;
    }
    Some(GateExtracted {
        value: chars_to_string(&chars[i..j]),
        kind: GateValueKind::Bare,
        value_start: i,
        value_end: j.saturating_sub(1),
    })
}

fn gate_value_is_concatenated(chars: &[char], extracted: &GateExtracted) -> bool {
    let before: String = chars[..extracted.value_start.min(chars.len())]
        .iter()
        .collect();
    if before.trim_end().ends_with('+') {
        return true;
    }
    let after_start = (extracted.value_end + 1).min(chars.len());
    let after: String = chars[after_start..].iter().collect();
    after.trim_start().starts_with('+')
}

fn gate_bare_value_accepted(line: &str, file_name: &str, value: &str) -> bool {
    if !value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_-~+/=.:".contains(c))
    {
        return false;
    }
    // dotted identifier a.b.c
    let ident_re = Regex::new(r"^[A-Za-z_$][\w$]*(\.[A-Za-z_$][\w$]*)+$").expect("re");
    if ident_re.is_match(value) {
        return false;
    }
    let decl_re = Regex::new(r"^\s*(?:const|let|var)\b").expect("re");
    if decl_re.is_match(line) {
        return false;
    }
    let ext = gate_file_extension(file_name);
    if !GATE_CODE_EXTENSIONS.contains(&ext.as_str()) {
        return true;
    }
    if [".sh", ".bash", ".zsh"].contains(&ext.as_str()) {
        let assign_re = Regex::new(r"^(?:export[ \t]+)?[A-Za-z_][A-Za-z0-9_]*[ \t]*=").expect("re");
        return assign_re.is_match(line.trim_start());
    }
    false
}

fn name_ends_with_pathish(name: &str) -> bool {
    let lower = name.to_lowercase();
    [
        "file",
        "filepath",
        "filename",
        "path",
        "dir",
        "directory",
        "_url",
        "url",
    ]
    .iter()
    .any(|suf| lower.ends_with(suf))
}

fn gate_named_rules_for_line(line: &str, file_name: &str) -> BTreeSet<String> {
    let mut rules: BTreeSet<String> = BTreeSet::new();
    let chars: Vec<char> = line.chars().collect();
    let mut last_start: i64 = -1;
    let mut last_end: i64 = -1;
    let mut i = 0usize;
    while i < chars.len() {
        let Some(klen) = keyword_match_at(&chars, i) else {
            i += 1;
            continue;
        };
        let m_index = i;
        i += 1;
        if (m_index as i64) >= last_start && (m_index as i64) < last_end {
            continue;
        }
        let mut start = m_index;
        while start > 0 && is_secret_name_char(chars[start - 1]) {
            start -= 1;
        }
        let mut end = m_index + klen;
        while end < chars.len() && is_secret_name_char(chars[end]) {
            end += 1;
        }
        last_start = start as i64;
        last_end = end as i64;
        let name = chars_to_string(&chars[start..end]);
        if name_ends_with_pathish(&name) {
            continue;
        }
        let Some(extracted) = extract_gate_named_value(&chars, end) else {
            continue;
        };
        if gate_value_is_concatenated(&chars, &extracted) {
            continue;
        }
        let value = &extracted.value;
        if value.is_empty() || value == REDACTED_SECRET {
            continue;
        }
        if value.starts_with('$')
            || value.starts_with('{')
            || value.starts_with('<')
            || value.starts_with('%')
            || value.starts_with('/')
        {
            continue;
        }
        if value.contains("${")
            || value.contains("#{")
            || value.contains("%{")
            || value.contains("{{")
        {
            continue;
        }
        if value.chars().any(char::is_whitespace) || value.contains('\\') || value.contains(':') {
            continue;
        }
        if extracted.kind == GateValueKind::Bare
            && !gate_bare_value_accepted(line, file_name, value)
        {
            continue;
        }
        if is_gate_path_or_url(value) {
            continue;
        }
        if value.contains('/') {
            if value.contains('.') {
                continue;
            }
            if !value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+/=_-".contains(c))
            {
                continue;
            }
        }
        if value.contains('.') {
            let segs: Vec<&str> = value.split('.').collect();
            if segs.iter().any(|s| utf16_len(s) < 8) {
                continue;
            }
            if segs
                .iter()
                .any(|s| gate_word_core(s).is_some_and(|core| core.chars().count() >= 4))
            {
                continue;
            }
        }
        if !is_gate_generic_random(value, 32) {
            continue;
        }
        rules.insert("named-secret".to_string());
    }
    rules
}

fn is_gate_yaml_colon_line(line: &str) -> bool {
    let re = Regex::new(r#"^\s*(?:-\s*)?["'`]?[A-Za-z0-9_.\-]+["'`]?[ \t]*:[ \t]+"#).expect("re");
    re.is_match(line)
}

fn is_gate_bare_context_accepted(line: &str, file_name: &str) -> bool {
    let ext = gate_file_extension(file_name);
    if !GATE_CODE_EXTENSIONS.contains(&ext.as_str()) {
        return true;
    }
    if [".sh", ".bash", ".zsh"].contains(&ext.as_str()) {
        let assign_re = Regex::new(r"^(?:export[ \t]+)?[A-Za-z_][A-Za-z0-9_]*[ \t]*=").expect("re");
        return assign_re.is_match(line.trim_start());
    }
    is_gate_yaml_colon_line(line)
}

fn is_gate_strong_alphanum(value: &str) -> bool {
    if utf16_len(value) < 24 {
        return false;
    }
    let chars: Vec<char> = value.chars().collect();
    if !chars[0].is_ascii_alphanumeric() || !chars[chars.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    if !value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return false;
    }
    if !is_gate_generic_random(value, 24) {
        return false;
    }
    if gate_distinct_count(value) < 10 {
        return false;
    }
    if gate_shannon_entropy(value) < 3.0 {
        return false;
    }
    true
}

fn is_gate_symbol_password(value: &str) -> bool {
    if utf16_len(value) < 16 {
        return false;
    }
    if has_gate_low_random_signals(value) {
        return false;
    }
    let symbols: BTreeSet<char> = value.chars().filter(|c| "!@#$%^&*".contains(*c)).collect();
    let symbol_total: usize = value.chars().filter(|c| "!@#$%^&*".contains(*c)).count();
    let digit_total = value.chars().filter(|c| c.is_ascii_digit()).count();
    let letter_total = value.chars().filter(|c| c.is_ascii_alphabetic()).count();
    if symbol_total < 3 || symbols.len() < 2 {
        return false;
    }
    if digit_total < 2 || letter_total < 6 {
        return false;
    }
    if gate_distinct_count(value) < 12 {
        return false;
    }
    if gate_shannon_entropy(value) < 3.4 {
        return false;
    }
    true
}

fn gate_extra_named_rules_for_line(line: &str, file_name: &str) -> BTreeSet<String> {
    let mut rules: BTreeSet<String> = BTreeSet::new();
    let chars: Vec<char> = line.chars().collect();
    let mut checked_start: i64 = -1;
    let mut checked_end: i64 = -1;
    let mut i = 0usize;
    while i < chars.len() {
        let Some(klen) = keyword_match_at_in(&chars, i, GATE_EXTRA_KEYWORDS) else {
            i += 1;
            continue;
        };
        let m_index = i;
        i += 1;
        if (m_index as i64) >= checked_start && (m_index as i64) < checked_end {
            continue;
        }
        let mut start = m_index;
        while start > 0 && is_secret_name_char(chars[start - 1]) {
            start -= 1;
        }
        let mut end = m_index + klen;
        while end < chars.len() && is_secret_name_char(chars[end]) {
            end += 1;
        }
        checked_start = start as i64;
        checked_end = end as i64;
        let name = chars_to_string(&chars[start..end]);
        if name_ends_with_pathish(&name) {
            continue;
        }
        let Some(extracted) = extract_gate_named_value(&chars, end) else {
            continue;
        };
        if gate_value_is_concatenated(&chars, &extracted) {
            continue;
        }
        if extracted.kind == GateValueKind::Template {
            continue;
        }
        let value = &extracted.value;
        if value.is_empty() || value == REDACTED_SECRET {
            continue;
        }
        if value.starts_with('$')
            || value.starts_with('{')
            || value.starts_with('<')
            || value.starts_with('%')
            || value.starts_with('/')
        {
            continue;
        }
        if value.contains("${")
            || value.contains("#{")
            || value.contains("%{")
            || value.contains("{{")
        {
            continue;
        }
        if value.chars().any(char::is_whitespace) || value.contains('\\') || value.contains(':') {
            continue;
        }
        if is_gate_path_or_url(value) {
            continue;
        }
        if value.contains('/') || value.contains('.') {
            continue;
        }
        if is_gate_strong_alphanum(value) {
            if extracted.kind == GateValueKind::Bare
                && !is_gate_bare_context_accepted(line, file_name)
            {
                continue;
            }
            rules.insert("named-secret".to_string());
            continue;
        }
        if is_gate_symbol_password(value) {
            if extracted.kind == GateValueKind::Bare
                && !is_gate_bare_context_accepted(line, file_name)
            {
                continue;
            }
            rules.insert("named-secret".to_string());
        }
    }
    // aws_secret_access_key special (40-char base64-ish value)
    let aws_re = Regex::new(r"(?i)aws_secret_access_key").expect("re");
    for m in aws_re.find_iter(line) {
        let char_idx = line[..m.start()].chars().count() + m.as_str().chars().count();
        let Some(extracted) = extract_gate_named_value(&chars, char_idx) else {
            continue;
        };
        if gate_value_is_concatenated(&chars, &extracted) {
            continue;
        }
        if extracted.kind == GateValueKind::Template {
            continue;
        }
        let value = &extracted.value;
        if utf16_len(value) != 40 {
            continue;
        }
        if !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+/=_-".contains(c))
        {
            continue;
        }
        if has_gate_low_random_signals(value) {
            continue;
        }
        if gate_distinct_count(value) < 10 {
            continue;
        }
        if gate_shannon_entropy(value) < 3.5 {
            continue;
        }
        if extracted.kind == GateValueKind::Bare && !is_gate_bare_context_accepted(line, file_name)
        {
            continue;
        }
        rules.insert("aws-secret-access-key".to_string());
    }
    rules
}

fn has_gate_single_line_private_key(line: &str) -> bool {
    let begin_re = Regex::new(r"-----BEGIN (?:[A-Z]+ )*PRIVATE KEY-----").expect("re");
    let Some(begin_m) = begin_re.find(line) else {
        return false;
    };
    let rest = &line[begin_m.end()..];
    let end_re = Regex::new(r"-----END (?:[A-Z]+ )*PRIVATE KEY-----").expect("re");
    let Some(end_m) = end_re.find(rest) else {
        return false;
    };
    let raw_body = &rest[..end_m.start()];
    let body: String = raw_body
        .replace("\\n", "")
        .replace("\\r", "")
        .replace('\\', "")
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '`' | ',' | ';'))
        .collect();
    if utf16_len(&body) < 40 {
        return false;
    }
    body.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')
}

/// Private-key block judgement: the line must be a key header and a
/// real base64 body followed by the END line must appear within the
/// next 100 lines (single-line JSON form also counts).
pub fn has_merge_gate_private_key_block(lines: &[&str], index: usize) -> bool {
    if index >= lines.len() {
        return false;
    }
    let begin_re = Regex::new(r"-----BEGIN (?:[A-Z]+ )*PRIVATE KEY-----").expect("re");
    if !begin_re.is_match(lines[index]) {
        return false;
    }
    if has_gate_single_line_private_key(lines[index]) {
        return true;
    }
    let end_re = Regex::new(r"-----END (?:[A-Z]+ )*PRIVATE KEY-----").expect("re");
    let mut body_count = 0usize;
    let mut body_chars = 0usize;
    let upper = (index + 100).min(lines.len() - 1);
    let mut i = index + 1;
    while i <= upper {
        let raw = lines[i].trim();
        if raw.is_empty() {
            i += 1;
            continue;
        }
        let cleaned = raw
            .trim_start_matches(['"', '\'', '`'])
            .trim_end_matches(['"', '\'', '`', ',', ';']);
        if end_re.is_match(cleaned) {
            return body_count >= 1 && body_chars >= 20;
        }
        if cleaned.starts_with("Proc-Type:") || cleaned.starts_with("DEK-Info:") {
            i += 1;
            continue;
        }
        if utf16_len(cleaned) >= 16
            && cleaned
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')
        {
            body_count += 1;
            body_chars += utf16_len(cleaned);
            i += 1;
            continue;
        }
        return false;
    }
    false
}

/// Single-line strict gate: sorted rule names for one line.
pub fn scan_line_for_merge_gate(line: &str, file_name: &str) -> Vec<String> {
    let mut rules = gate_strong_rules_for_line(line);
    gate_bearer_rules_for_line(line, &mut rules);
    for rule in gate_named_rules_for_line(line, file_name) {
        rules.insert(rule);
    }
    for rule in gate_extra_named_rules_for_line(line, file_name) {
        rules.insert(rule);
    }
    if has_gate_single_line_private_key(line) {
        rules.insert("private-key".to_string());
    }
    rules.into_iter().collect()
}

/// Result of the strict merge-gate text scan.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeGateScan {
    /// Blocking hits (1-based lines).
    pub hits: Vec<SecretHit>,
    /// Hits waived by an allow marker on the same line.
    pub allowed: Vec<SecretHit>,
}

/// Strict merge-gate scan over arbitrary text.
pub fn scan_secrets_for_merge_gate(text: &str, file_name: &str) -> MergeGateScan {
    let lines: Vec<&str> = text.lines().collect();
    let mut scan = MergeGateScan::default();
    let mut seen_hits: BTreeSet<(i64, String)> = BTreeSet::new();
    let mut seen_allowed: BTreeSet<(i64, String)> = BTreeSet::new();
    for (idx, line_text) in lines.iter().enumerate() {
        let line_no = (idx + 1) as i64;
        let mut found = scan_line_for_merge_gate(line_text, file_name);
        if has_merge_gate_private_key_block(&lines, idx)
            && !found.iter().any(|r| r == "private-key")
        {
            found.push("private-key".to_string());
            found.sort();
        }
        let allowed_line = line_allows_secret_scan(line_text);
        for rule in found {
            let key = (line_no, rule.clone());
            if allowed_line {
                if seen_allowed.insert(key) {
                    scan.allowed.push(SecretHit {
                        line: line_no,
                        rule,
                    });
                }
            } else if seen_hits.insert(key) {
                scan.hits.push(SecretHit {
                    line: line_no,
                    rule,
                });
            }
        }
    }
    scan.hits
        .sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.rule.cmp(&b.rule)));
    scan.allowed
        .sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.rule.cmp(&b.rule)));
    scan
}

/// One diff-gate hit: new-side file/line plus rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffSecretHit {
    /// Target file path (new side).
    pub file: String,
    /// New-side line number (1-based).
    pub line: i64,
    /// Rule name.
    pub rule: String,
}

/// Detailed diff scan result.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffScan {
    /// Blocking hits on added lines.
    pub hits: Vec<DiffSecretHit>,
    /// Hits waived by allow markers.
    pub allowed: Vec<DiffSecretHit>,
}

/// Scans unified-diff added lines only, mapping hits to new-side
/// file/line numbers. Private-key blocks are judged per contiguous
/// added-line group in the same file.
pub fn scan_diff_for_secrets_detailed(diff_text: &str) -> DiffScan {
    let mut records: Vec<(String, i64, String)> = Vec::new();
    let mut file: Option<String> = None;
    let mut new_line: Option<i64> = None;
    let hunk_re = Regex::new(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@").expect("re");
    for raw_line in diff_text.lines() {
        if let Some(target) = raw_line.strip_prefix("+++ ") {
            let target = target.trim();
            file = if target == "/dev/null" {
                None
            } else {
                Some(target.strip_prefix("b/").unwrap_or(target).to_string())
            };
            new_line = None;
            continue;
        }
        if raw_line.starts_with("--- ") {
            continue;
        }
        if let Some(caps) = hunk_re.captures(raw_line) {
            new_line = caps[1].parse::<i64>().ok();
            continue;
        }
        let Some(cur_line) = new_line else { continue };
        let Some(cur_file) = &file else { continue };
        if raw_line.starts_with('\\') {
            continue;
        }
        let marker = raw_line.chars().next();
        match marker {
            Some('+') => {
                records.push((
                    cur_file.clone(),
                    cur_line,
                    raw_line.chars().skip(1).collect(),
                ));
                new_line = Some(cur_line + 1);
            }
            Some(' ') => {
                new_line = Some(cur_line + 1);
            }
            _ => {}
        }
    }
    // Contiguous same-file groups (line numbers consecutive).
    struct Group {
        file: String,
        records: Vec<(i64, String)>,
        last_line: i64,
    }
    let mut groups: Vec<Group> = Vec::new();
    for (f, line, text) in records {
        match groups.last_mut() {
            Some(g) if g.file == f && line == g.last_line + 1 => {
                g.records.push((line, text));
                g.last_line = line;
            }
            _ => {
                groups.push(Group {
                    file: f,
                    records: vec![(line, text)],
                    last_line: line,
                });
            }
        }
    }
    let mut scan = DiffScan::default();
    for group in &groups {
        let group_lines: Vec<&str> = group.records.iter().map(|(_, t)| t.as_str()).collect();
        for (idx, (line_no, text)) in group.records.iter().enumerate() {
            let mut found: BTreeSet<String> = scan_line_for_merge_gate(text, &group.file)
                .into_iter()
                .collect();
            if has_merge_gate_private_key_block(&group_lines, idx) {
                found.insert("private-key".to_string());
            }
            let allowed_line = line_allows_secret_scan(text);
            for rule in found {
                let hit = DiffSecretHit {
                    file: group.file.clone(),
                    line: *line_no,
                    rule,
                };
                if allowed_line {
                    if !scan.allowed.contains(&hit) {
                        scan.allowed.push(hit);
                    }
                } else if !scan.hits.contains(&hit) {
                    scan.hits.push(hit);
                }
            }
        }
    }
    scan
}

/// Convenience: blocking diff hits only.
pub fn scan_diff_for_secrets(diff_text: &str) -> Vec<DiffSecretHit> {
    scan_diff_for_secrets_detailed(diff_text).hits
}
