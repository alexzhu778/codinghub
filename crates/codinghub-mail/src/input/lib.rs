//! `m1b`: 1:1 port of `scripts/input/lib.mjs` — config-driven input-box
//! status / locate / copy / clear / paste / submit base.
//!
//! No glyphs, box rules, or engine names are hardcoded: every difference
//! comes from `engines.json` `[engine.input]` (loaded through
//! `codinghub-engines`), normalized with the exact JS defaults/clamps.
//! Transport is injected via [`InputTransport`] (real herdr by default) so
//! `codinghub-lifecycle` and tests share one implementation.
//!
//! JS exports mirrored:
//! - `ENGINES` → [`engines`]
//! - `stripSgrMouseNoise` → [`strip_sgr_mouse_noise`]
//! - `inputRegionHasSgrNoise` → [`input_region_has_sgr_noise`]
//! - `normalizeInputSpec` → [`normalize_input_spec`]
//! - `getInputSpec` → [`get_input_spec`]
//! - `buildPromptRegex` → [`build_prompt_regex`]
//! - `buildMenuRegex` → [`build_menu_regex`]
//! - `normalizePlaceholderText` → [`normalize_placeholder_text`]
//! - `isUnsafePlaceholder` → [`is_unsafe_placeholder`]
//! - `isPlaceholder` → [`is_placeholder`]
//! - `decideStatus` → [`decide_status`]
//! - `locateInput` → [`locate_input`]
//! - `extractSubmitAnchor` → [`extract_submit_anchor`]
//! - `matchQueuedEvidence` → [`match_queued_evidence`]
//! - `actionStatus` → [`action_status`]
//! - `actionLocate` → [`action_locate`]
//! - `actionCopy` → [`action_copy`]
//! - `actionClear` → [`action_clear`]
//! - `collectPastedInput` → [`collect_pasted_input`]
//! - `isCourierNotifyResidue` → [`is_courier_notify_residue`]
//! - `actionPaste` → [`action_paste`]
//! - `actionSubmit` → [`action_submit`]

use crate::input::herdr::{KeysOutcome, ReadScreenOutcome};
use serde_json::{Map, Value};
use std::sync::OnceLock;

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1b";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/input/lib.mjs";

/// 7501 state words allowed to proceed to locating (JS `READY_STATES`).
pub const READY_STATES: &[&str] = &["idle", "done", "working"];

const OPENCODE_STATUS_ROW_RE: &str = r"^(?:Build|Plan)(?:\s+auto)?\s+·\s";
const UNSAFE_MIN_PREFIX_CHARS: usize = 12;

/// JS string `.length`: UTF-16 code-unit count (astral characters count 2).
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `String.slice(0, max_units)` by UTF-16 code units; a cut inside a
/// surrogate pair drops the incomplete character (Rust strings cannot hold
/// a lone surrogate).
fn utf16_take(s: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let mut buf = [0u16; 2];
        let n = ch.encode_utf16(&mut buf).len();
        if used + n > max_units {
            break;
        }
        out.push(ch);
        used += n;
    }
    out
}

/// JS `\s` whitespace set (includes NBSP and FEFF, unlike Rust `\s`).
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// Contents (no brackets) of the JS `\s` character class.
const JS_WHITESPACE_CONTENTS: &str = "\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

/// Rewrites JS shorthand classes/boundaries to Rust-regex equivalents with
/// JS ASCII semantics: `\d`/`\w` are ASCII-only, `\s` is the JS whitespace
/// set (NBSP/FEFF included), and `\b`/`\B` become `(?-u:...)` ASCII word
/// boundaries. A blanket `(?-u)` is unsafe here (`.`/`\S` would then match
/// invalid UTF-8 and fail to compile as a `str` regex), so classes are
/// expanded explicitly and boundaries are scoped instead.
fn js_ascii_pattern(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 32);
    let mut i = 0usize;
    let mut in_class = false;
    let mut class_first = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            if i + 1 >= chars.len() {
                out.push(c);
                break;
            }
            let n = chars[i + 1];
            match n {
                'd' | 'D' | 's' | 'S' | 'w' | 'W' | 'b' | 'B' => {
                    if in_class {
                        match n {
                            'd' => out.push_str("0-9"),
                            's' => out.push_str(JS_WHITESPACE_CONTENTS),
                            'w' => out.push_str("A-Za-z0-9_"),
                            // Negated shorthands and `\b` (backspace inside a
                            // class) keep their Perl-class form; configs do
                            // not use the negated in-class spellings.
                            _ => {
                                out.push('\\');
                                out.push(n);
                            }
                        }
                    } else {
                        match n {
                            'd' => out.push_str("[0-9]"),
                            'D' => out.push_str("[^0-9]"),
                            's' => {
                                out.push('[');
                                out.push_str(JS_WHITESPACE_CONTENTS);
                                out.push(']');
                            }
                            'S' => {
                                out.push_str("[^");
                                out.push_str(JS_WHITESPACE_CONTENTS);
                                out.push(']');
                            }
                            'w' => out.push_str("[A-Za-z0-9_]"),
                            'W' => out.push_str("[^A-Za-z0-9_]"),
                            'b' => out.push_str(r"(?-u:\b)"),
                            'B' => out.push_str(r"(?-u:\B)"),
                            _ => unreachable!("shorthand class matched above"),
                        }
                    }
                    i += 2;
                    class_first = false;
                    continue;
                }
                _ => {
                    out.push(c);
                    out.push(n);
                    i += 2;
                    class_first = false;
                    continue;
                }
            }
        }
        if in_class {
            if c == ']' && !class_first {
                in_class = false;
                out.push(c);
                i += 1;
                continue;
            }
            if class_first && c == '^' {
                out.push(c);
                i += 1;
                continue;
            }
            class_first = false;
            out.push(c);
            i += 1;
            continue;
        }
        if c == '[' {
            in_class = true;
            class_first = true;
            out.push(c);
            i += 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Spec types + normalization (JS DEFAULTS / merge / normalizeInputSpec)
// ---------------------------------------------------------------------------

/// `input.status` section.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusSpec {
    /// Status source label (`herdr-7501`).
    pub source: String,
    /// State words that hold delivery (lowercased).
    pub hold_states: Vec<String>,
    /// Whether an unreported/unknown status may proceed.
    pub allow_unreported: bool,
}

/// `input.prompt` section.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptSpec {
    /// Prompt glyphs (escaped when building regexes).
    pub glyphs: Vec<String>,
    /// Line prefix regex source (leading `^` stripped, JS-style).
    pub prefix: String,
}

/// `input.body` section.
#[derive(Debug, Clone, PartialEq)]
pub struct BodySpec {
    /// Body end kind: `rule` | `box-close` | `blank`.
    pub end: String,
    /// End-line regex (rule/box-close modes).
    pub end_pattern: String,
    /// Continuation-line regex.
    pub continuation: String,
    /// Footer line regexes (body terminators / tail-block peeling).
    pub footer_patterns: Vec<String>,
    /// Left strip regex applied to body lines.
    pub strip_left: String,
    /// Right strip regex applied to prompt/body lines.
    pub strip_right: String,
    /// Max body rows before `too_many_rows`.
    pub max_rows: usize,
}

/// `input.menu` section.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuSpec {
    /// Menu row template with `PREFIX`/`GLYPH` placeholders.
    pub row_pattern: String,
}

/// `input.placeholder` section.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaceholderSpec {
    /// Anchored full-match placeholder patterns.
    pub patterns: Vec<String>,
    /// Truncated-placeholder full candidates (trimmed/lowercased).
    pub truncated_candidates: Vec<String>,
    /// Unsafe overlay candidates (trimmed/lowercased).
    pub unsafe_candidates: Vec<String>,
    /// Min truncated-prefix ratio (0.1..=1).
    pub min_truncated_ratio: f64,
    /// Min truncated-prefix char count.
    pub min_truncated_chars: usize,
    /// Whether an unclearable placeholder may be dropped.
    pub drop_if_unclearable: bool,
}

/// `input.clear` section.
#[derive(Debug, Clone, PartialEq)]
pub struct ClearSpec {
    /// Keys moving the caret to the end before clearing.
    pub move_to_end: Vec<String>,
    /// Clearing keys (sent whole each round).
    pub keys: Vec<String>,
    /// Max clear rounds (1..=10).
    pub max_rounds: u32,
    /// Poll delay between rounds (ms, min 20).
    pub poll_ms: u64,
}

/// `input.paste.collapsed` folded-paste evidence rule.
#[derive(Debug, Clone, PartialEq)]
pub struct CollapsedRule {
    /// Anchored pattern with named groups (`chars`/`lines`/`extraLines`).
    pub pattern: String,
}

/// `input.paste` section.
#[derive(Debug, Clone, PartialEq)]
pub struct PasteSpec {
    /// Paste mode label.
    pub mode: String,
    /// Verify window (ms, min 100).
    pub timeout_ms: u64,
    /// Verify poll delay (ms, min 20).
    pub poll_ms: u64,
    /// Optional folded-paste evidence rule.
    pub collapsed: Option<CollapsedRule>,
}

/// `input.submit.queuedEvidence` section (absent = engine disabled).
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedEvidenceSpec {
    /// Require the input box to be empty/placeholder.
    pub require_input_empty: bool,
    /// Require a this-letter anchor in the queued segment.
    pub require_anchor: bool,
    /// Patterns for queued lines above the prompt.
    pub above_line_patterns: Vec<String>,
    /// Placeholder patterns proving queueing.
    pub placeholder_patterns: Vec<String>,
}

/// `input.submit` section.
#[derive(Debug, Clone, PartialEq)]
pub struct SubmitSpec {
    /// Submit keys.
    pub keys: Vec<String>,
    /// Confirmation window (ms, min 100).
    pub timeout_ms: u64,
    /// Confirmation poll delay (ms, min 20).
    pub poll_ms: u64,
    /// Optional queued-evidence rule.
    pub queued_evidence: Option<QueuedEvidenceSpec>,
}

/// Normalized `[engine.input]` configuration (JS `normalizeInputSpec` output).
#[derive(Debug, Clone, PartialEq)]
pub struct InputSpec {
    /// Status section.
    pub status: StatusSpec,
    /// Prompt section.
    pub prompt: PromptSpec,
    /// Body section.
    pub body: BodySpec,
    /// Menu section.
    pub menu: MenuSpec,
    /// Placeholder section.
    pub placeholder: PlaceholderSpec,
    /// Clear section.
    pub clear: ClearSpec,
    /// Paste section.
    pub paste: PasteSpec,
    /// Submit section.
    pub submit: SubmitSpec,
    /// Read source label (`input.read.source`).
    pub read_source: String,
}

impl Default for InputSpec {
    fn default() -> Self {
        normalize_input_spec(None)
    }
}

fn default_spec_value() -> Value {
    serde_json::json!({
        "status": { "source": "herdr-7501", "holdStates": ["blocked", "error"], "allowUnreported": false },
        "prompt": { "glyphs": [">"], "prefix": "^\\s*" },
        "body": {
            "end": "rule", "endPattern": "^[-_=]{8,}\\s*$", "continuation": "^\\s{2,}\\S",
            "footerPatterns": [], "stripLeft": "", "stripRight": "\\s+$", "maxRows": 200,
        },
        "menu": { "rowPattern": "^PREFIX(?:GLYPH)\\s*\\d+[.)](?:\\s|$)" },
        "placeholder": {
            "patterns": [], "truncatedCandidates": [], "unsafeCandidates": [],
            "minTruncatedRatio": 0.5, "minTruncatedChars": 18, "dropIfUnclearable": true,
        },
        "clear": {
            "moveToEnd": [], "keys": ["ctrl+u", "ctrl+u", "ctrl+u", "ctrl+u", "ctrl+u"],
            "maxRounds": 3, "pollMs": 200,
        },
        "paste": { "mode": "bracketed-no-enter", "timeoutMs": 2000, "pollMs": 100 },
        "submit": { "keys": ["enter"], "timeoutMs": 5000, "pollMs": 200 },
        "read": { "source": "herdr-read" },
    })
}

fn is_obj(v: &Value) -> bool {
    v.is_object()
}

/// JS `merge` semantics: deep-merge `over` onto a clone of `base`; object
/// sections keep the base when the override is a scalar/null.
fn merge_value(base: Value, over: &Value) -> Value {
    let mut out = base;
    if !is_obj(over) {
        return out;
    }
    let Some(over_obj) = over.as_object() else {
        return out;
    };
    let Some(out_obj) = out.as_object_mut() else {
        return out;
    };
    for (k, v) in over_obj {
        let cur = out_obj.get(k).cloned();
        match cur {
            Some(cur) if is_obj(&cur) && is_obj(v) => {
                let merged = merge_value(cur, v);
                out_obj.insert(k.clone(), merged);
            }
            Some(cur) if is_obj(&cur) && !is_obj(v) => {
                // Scalar/null override keeps the default object (JS merge).
            }
            _ => {
                out_obj.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

fn num_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// JS `Number(x) || fallback` for the numeric spec fields.
fn js_number_or(v: Option<&Value>, fallback: f64) -> f64 {
    match v.and_then(num_f64) {
        Some(n) if n.is_finite() && n != 0.0 => n,
        _ => fallback,
    }
}

fn str_field(v: Option<&Value>, fallback: &str) -> String {
    v.and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

/// JS `strList`: arrays keep only non-empty strings; non-arrays fall back.
fn str_list(v: Option<&Value>, fallback: &[&str]) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => fallback.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get(key)
}

/// Normalizes a raw `[engine.input]` value (JS `normalizeInputSpec`):
/// deep-merge over conservative defaults, then coerce/clamp every field.
/// `None`/non-object input yields the full default spec; never panics.
pub fn normalize_input_spec(raw: Option<&Value>) -> InputSpec {
    let merged = merge_value(default_spec_value(), raw.unwrap_or(&Value::Null));
    let sec = |name: &str| get(&merged, name).cloned().unwrap_or(Value::Null);

    let status = sec("status");
    let prompt = sec("prompt");
    let body = sec("body");
    let menu = sec("menu");
    let placeholder = sec("placeholder");
    let clear = sec("clear");
    let paste = sec("paste");
    let submit = sec("submit");
    let read = sec("read");

    let hold_states: Vec<String> = str_list(get(&status, "holdStates"), &["blocked", "error"])
        .iter()
        .map(|s| s.to_lowercase())
        .collect();
    let truncated: Vec<String> = str_list(get(&placeholder, "truncatedCandidates"), &[])
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let unsafe_c: Vec<String> = str_list(get(&placeholder, "unsafeCandidates"), &[])
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let ratio_raw = js_number_or(get(&placeholder, "minTruncatedRatio"), 0.5);
    // JS: finite ratios clamp to [0.1, 1]; the `|| default` above already
    // replaced non-finite/zero-ish inputs except negative/over-1 values.
    let ratio = if ratio_raw.is_finite() {
        ratio_raw.clamp(0.1, 1.0)
    } else {
        0.5
    };
    let chars_raw = js_number_or(get(&placeholder, "minTruncatedChars"), 18.0).floor();
    let min_chars: usize = if chars_raw.is_finite() && chars_raw > 0.0 {
        chars_raw as usize
    } else {
        18
    };
    let body_end_raw = str_field(get(&body, "end"), "rule");
    let body_end = if ["rule", "box-close", "blank"].contains(&body_end_raw.as_str()) {
        body_end_raw
    } else {
        "rule".to_string()
    };
    let queued_evidence = match get(&submit, "queuedEvidence") {
        Some(q) if q.is_object() => Some(QueuedEvidenceSpec {
            require_input_empty: get(q, "requireInputEmpty")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            require_anchor: get(q, "requireAnchor")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            above_line_patterns: str_list(get(q, "aboveLinePatterns"), &[]),
            placeholder_patterns: str_list(get(q, "placeholderPatterns"), &[]),
        }),
        _ => None,
    };
    let collapsed = get(&paste, "collapsed")
        .and_then(|c| get(c, "pattern"))
        .and_then(Value::as_str)
        .map(|p| CollapsedRule {
            pattern: p.to_string(),
        });
    let clamp_u = |v: Option<&Value>, fallback: f64, lo: f64, hi: f64| -> u64 {
        let n = js_number_or(v, fallback);
        if n.is_finite() {
            n.clamp(lo, hi) as u64
        } else {
            fallback as u64
        }
    };

    InputSpec {
        status: StatusSpec {
            source: str_field(get(&status, "source"), "herdr-7501"),
            hold_states,
            allow_unreported: get(&status, "allowUnreported")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        prompt: PromptSpec {
            glyphs: str_list(get(&prompt, "glyphs"), &[">"]),
            prefix: str_field(get(&prompt, "prefix"), "^\\s*"),
        },
        body: BodySpec {
            end: body_end,
            end_pattern: str_field(get(&body, "endPattern"), "^[-_=]{8,}\\s*$"),
            continuation: str_field(get(&body, "continuation"), "^\\s{2,}\\S"),
            footer_patterns: str_list(get(&body, "footerPatterns"), &[]),
            strip_left: str_field(get(&body, "stripLeft"), ""),
            strip_right: str_field(get(&body, "stripRight"), "\\s+$"),
            max_rows: clamp_u(get(&body, "maxRows"), 200.0, 1.0, 2000.0) as usize,
        },
        menu: MenuSpec {
            row_pattern: str_field(
                get(&menu, "rowPattern"),
                "^PREFIX(?:GLYPH)\\s*\\d+[.)](?:\\s|$)",
            ),
        },
        placeholder: PlaceholderSpec {
            patterns: str_list(get(&placeholder, "patterns"), &[]),
            truncated_candidates: truncated,
            unsafe_candidates: unsafe_c,
            min_truncated_ratio: ratio,
            min_truncated_chars: min_chars,
            drop_if_unclearable: get(&placeholder, "dropIfUnclearable")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        },
        clear: ClearSpec {
            move_to_end: str_list(get(&clear, "moveToEnd"), &[]),
            keys: str_list(
                get(&clear, "keys"),
                &["ctrl+u", "ctrl+u", "ctrl+u", "ctrl+u", "ctrl+u"],
            ),
            max_rounds: clamp_u(get(&clear, "maxRounds"), 3.0, 1.0, 10.0) as u32,
            poll_ms: clamp_u(get(&clear, "pollMs"), 200.0, 20.0, f64::MAX),
        },
        paste: PasteSpec {
            mode: str_field(get(&paste, "mode"), "bracketed-no-enter"),
            timeout_ms: clamp_u(get(&paste, "timeoutMs"), 2000.0, 100.0, f64::MAX),
            poll_ms: clamp_u(get(&paste, "pollMs"), 100.0, 20.0, f64::MAX),
            collapsed,
        },
        submit: SubmitSpec {
            keys: str_list(get(&submit, "keys"), &["enter"]),
            timeout_ms: clamp_u(get(&submit, "timeoutMs"), 5000.0, 100.0, f64::MAX),
            poll_ms: clamp_u(get(&submit, "pollMs"), 200.0, 20.0, f64::MAX),
            queued_evidence,
        },
        read_source: str_field(get(&read, "source"), "herdr-read"),
    }
}

/// Raw `engines.json` value (bundled fallback included); `None` only when
/// loading fails outright. Shared with `input_row`/`pty_lock` glyph lookups.
pub fn raw_engines_value() -> Option<Value> {
    match codinghub_engines::load_raw_engines_json(None, None, None) {
        Ok((raw, _)) => Some(raw),
        Err(_) => None,
    }
}

fn engines_map(raw: &Value) -> Option<&Map<String, Value>> {
    raw.get("engines")
        .and_then(Value::as_object)
        .or_else(|| raw.as_object())
}

/// Engine ids carrying an `input` section (JS `ENGINES`, dynamic since C231).
pub fn engines() -> Vec<String> {
    let Some(raw) = raw_engines_value() else {
        return Vec::new();
    };
    let Some(map) = engines_map(&raw) else {
        return Vec::new();
    };
    map.iter()
        .filter(|(_, spec)| spec.get("input").is_some_and(|v| !v.is_null()))
        .map(|(id, _)| id.clone())
        .collect()
}

/// Whether `engine` exists in `engines.json` (any section).
pub fn engine_has_input(engine: &str) -> bool {
    let Some(raw) = raw_engines_value() else {
        return false;
    };
    engines_map(&raw)
        .and_then(|m| m.get(engine))
        .and_then(|s| s.get("input"))
        .is_some_and(|v| !v.is_null())
}

/// Configured prompt glyphs for `engine` (empty when unconfigured).
pub fn engine_glyphs(engine: &str) -> Vec<String> {
    let Some(raw) = raw_engines_value() else {
        return Vec::new();
    };
    engines_map(&raw)
        .and_then(|m| m.get(engine))
        .and_then(|s| s.pointer("/input/prompt/glyphs"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Loads and normalizes `[engine.input]`; unknown engines get the
/// conservative default spec (JS `getInputSpec`, never throws).
pub fn get_input_spec(engine: &str) -> InputSpec {
    let raw_input = raw_engines_value().and_then(|raw| {
        engines_map(&raw)
            .and_then(|m| m.get(engine))
            .and_then(|s| s.get("input"))
            .cloned()
    });
    normalize_input_spec(raw_input.as_ref())
}

// ---------------------------------------------------------------------------
// SGR mouse-noise stripping (JS stripSgrMouseNoise / inputRegionHasSgrNoise)
// ---------------------------------------------------------------------------

fn valid_sgr_numbers(button: i64, col: i64, row: i64) -> bool {
    (0..=255).contains(&button) && (1..=32767).contains(&col) && (1..=32767).contains(&row)
}

fn parse_sgr_token(chars: &[char], start: usize) -> Option<(i64, i64, i64, usize)> {
    let mut i = start;
    if chars.get(i) == Some(&'[') {
        i += 1;
    }
    if chars.get(i) != Some(&'<') {
        return None;
    }
    i += 1;
    let read_num = |chars: &[char], i: &mut usize, max_digits: usize| -> Option<i64> {
        let from = *i;
        let mut n: i64 = 0;
        while *i < chars.len() && chars[*i].is_ascii_digit() && (*i - from) < max_digits {
            n = n * 10 + (chars[*i] as i64 - '0' as i64);
            *i += 1;
        }
        if *i == from { None } else { Some(n) }
    };
    let b = read_num(chars, &mut i, 3)?;
    if chars.get(i) != Some(&';') {
        return None;
    }
    i += 1;
    let c = read_num(chars, &mut i, 5)?;
    if chars.get(i) != Some(&';') {
        return None;
    }
    i += 1;
    let r = read_num(chars, &mut i, 5)?;
    if !matches!(chars.get(i), Some('M' | 'm')) {
        return None;
    }
    i += 1;
    Some((b, c, r, i))
}

fn strip_residue_line(line: &str) -> (String, bool) {
    let chars: Vec<char> = line.chars().collect();
    let is_boundary =
        |idx: usize| idx == 0 || matches!(chars.get(idx.wrapping_sub(1)), Some(' ' | '\t'));
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut changed = false;
    let mut i = 0usize;
    while i < chars.len() {
        if is_boundary(i) {
            // Parse a whole residue chain: token ([ \t]* token)*
            let mut j = i;
            let mut chain_end: Option<usize> = None;
            let mut all_valid = true;
            let mut any = false;
            loop {
                let Some((b, c, r, end)) = parse_sgr_token(&chars, j) else {
                    break;
                };
                any = true;
                if !valid_sgr_numbers(b, c, r) {
                    all_valid = false;
                }
                chain_end = Some(end);
                // Look ahead over blanks for a following token.
                let mut k = end;
                while k < chars.len() && (chars[k] == ' ' || chars[k] == '\t') {
                    k += 1;
                }
                if parse_sgr_token(&chars, k).is_some() {
                    j = k;
                    continue;
                }
                break;
            }
            if any {
                let end = chain_end.expect("chain parsed");
                let right_boundary =
                    end >= chars.len() || matches!(chars.get(end), Some(' ' | '\t'));
                if all_valid && right_boundary {
                    changed = true;
                    i = end;
                    continue;
                }
                // Keep the ENTIRE contiguous chain verbatim: if any token is
                // out of bounds (or the chain has no right boundary), later
                // tokens in the same chain must not be stripped one by one.
                out.extend_from_slice(&chars[i..end]);
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    (out.into_iter().collect(), changed)
}

/// Filters SGR mouse-report noise from screen text (JS `stripSgrMouseNoise`):
/// full-ESC forms anywhere; ESC-lost residue only at independent boundaries
/// (line edges or blanks) with range-checked numbers — code/comparisons
/// stay verbatim.
pub fn strip_sgr_mouse_noise(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut changed = false;
    let re = regex::Regex::new(r"\x1b\[<([0-9]{1,3});([0-9]{1,5});([0-9]{1,5})[Mm]")
        .expect("static regex");
    let mut stage = String::with_capacity(text.len());
    let mut last = 0usize;
    for caps in re.captures_iter(text) {
        let m = caps.get(0).expect("full match");
        let parse = |i: usize| caps.get(i).and_then(|g| g.as_str().parse::<i64>().ok());
        let valid = match (parse(1), parse(2), parse(3)) {
            (Some(b), Some(c), Some(r)) => valid_sgr_numbers(b, c, r),
            _ => false,
        };
        stage.push_str(&text[last..m.start()]);
        if valid {
            changed = true;
        } else {
            stage.push_str(m.as_str());
        }
        last = m.end();
    }
    stage.push_str(&text[last..]);

    let mut result = String::with_capacity(stage.len());
    for (idx, line) in stage.split('\n').enumerate() {
        if idx > 0 {
            result.push('\n');
        }
        let (clean, line_changed) = strip_residue_line(line);
        changed |= line_changed;
        result.push_str(&clean);
    }
    if changed && result.trim().is_empty() {
        String::new()
    } else {
        result
    }
}

/// Whether the raw input region still carries SGR mouse noise (JS
/// `inputRegionHasSgrNoise`): same stripping oracle, rows clamped to range.
pub fn input_region_has_sgr_noise(rows: &[String], prompt_row: i64, end_row: i64) -> bool {
    if prompt_row < 0 || prompt_row as usize >= rows.len() {
        return false;
    }
    let start = prompt_row as usize;
    // JS: `last = min(len-1, max(start, endRow >= 0 ? endRow : len-1))` — an
    // end_row before prompt_row clamps to prompt_row, not the screen end.
    let last = if end_row >= 0 {
        (end_row as usize).max(start).min(rows.len() - 1)
    } else {
        rows.len() - 1
    };
    (start..=last).any(|i| strip_sgr_mouse_noise(&rows[i]) != rows[i])
}

// ---------------------------------------------------------------------------
// Regex builders + placeholder oracles
// ---------------------------------------------------------------------------

fn compile(pattern: &str) -> Option<regex::Regex> {
    if pattern.is_empty() {
        return None;
    }
    // Config patterns come from JS: `\d`/`\b`/`\s` carry JS (ASCII) semantics.
    regex::Regex::new(&js_ascii_pattern(pattern)).ok()
}

fn escape_re(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if matches!(
            ch,
            '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn prompt_parts(spec: &InputSpec) -> (String, String) {
    let prefix = spec
        .prompt
        .prefix
        .strip_prefix('^')
        .unwrap_or(&spec.prompt.prefix)
        .to_string();
    let glyphs = spec
        .prompt
        .glyphs
        .iter()
        .map(|g| escape_re(g))
        .collect::<Vec<_>>()
        .join("|");
    (prefix, glyphs)
}

/// Prompt-line regex: prefix + glyph + optional single blank (JS
/// `buildPromptRegex`).
pub fn build_prompt_regex(spec: &InputSpec) -> Option<regex::Regex> {
    let (prefix, glyphs) = prompt_parts(spec);
    compile(&format!("^(?:{prefix})(?:{glyphs})(?:\\s|$)"))
}

/// Menu-line regex (prompt + number): a hit is always ambiguous (JS
/// `buildMenuRegex`).
pub fn build_menu_regex(spec: &InputSpec) -> Option<regex::Regex> {
    let (prefix, glyphs) = prompt_parts(spec);
    let tpl = if spec.menu.row_pattern.is_empty() {
        "^PREFIX(?:GLYPH)\\s*\\d+[.)](?:\\s|$)"
    } else {
        &spec.menu.row_pattern
    };
    let expanded =
        tpl.replacen("PREFIX", &prefix, 1)
            .replacen("GLYPH", &format!("(?:{glyphs})"), 1);
    compile(&expanded)
}

/// Per-line trim + lowercase, CR removed, lines re-joined (JS
/// `normalizePlaceholderText`; no overall trim).
pub fn normalize_placeholder_text(text: &str) -> String {
    text.replace('\r', "")
        .split('\n')
        .map(|line| line.trim().to_lowercase())
        .collect::<Vec<_>>()
        .join("\n")
}

fn compile_anchored(pattern: &str) -> Option<regex::Regex> {
    if pattern.is_empty() {
        return None;
    }
    let src = if pattern.starts_with('^') && pattern.ends_with('$') {
        pattern.to_string()
    } else {
        format!("^(?:{pattern})$")
    };
    compile(&src)
}

fn truncated_bounds(placeholder: &PlaceholderSpec) -> (f64, usize) {
    let ratio = if placeholder.min_truncated_ratio.is_finite() {
        placeholder.min_truncated_ratio.clamp(0.1, 1.0)
    } else {
        0.5
    };
    let chars = if placeholder.min_truncated_chars > 0 {
        placeholder.min_truncated_chars
    } else {
        18
    };
    (ratio, chars)
}

fn matches_truncated_placeholder(norm: &str, placeholder: &PlaceholderSpec) -> bool {
    if placeholder.truncated_candidates.is_empty() || norm.contains('\n') {
        return false;
    }
    let prefix_raw: &str = if let Some(p) = norm.strip_suffix("...") {
        p
    } else if let Some(p) = norm.strip_suffix('…') {
        p
    } else {
        return false;
    };
    let prefix_trimmed = prefix_raw.trim_end();
    if prefix_raw.is_empty() && prefix_trimmed.is_empty() {
        return false;
    }
    let (min_ratio, min_chars) = truncated_bounds(placeholder);
    for raw_cand in &placeholder.truncated_candidates {
        let cand = raw_cand.trim().to_lowercase();
        if cand.is_empty() {
            continue;
        }
        let raw_hit = !prefix_raw.is_empty() && cand.starts_with(prefix_raw);
        let trimmed_hit = !prefix_trimmed.is_empty() && cand.starts_with(prefix_trimmed);
        if !raw_hit && !trimmed_hit {
            continue;
        }
        // JS `.length` thresholds are UTF-16 code-unit counts.
        let effective = [
            if raw_hit { utf16_len(prefix_raw) } else { 0 },
            if trimmed_hit {
                utf16_len(prefix_trimmed)
            } else {
                0
            },
        ]
        .into_iter()
        .max()
        .unwrap_or(0);
        let required = min_chars.max((utf16_len(&cand) as f64 * min_ratio).ceil() as usize);
        if effective >= required {
            return true;
        }
    }
    false
}

/// Unsafe-overlay oracle (JS `isUnsafePlaceholder`, C194 fail-closed):
/// whole-sentence equality (whitespace-folded or whitespace-free) or an
/// ellipsis-truncated prefix clearing both ratio/length thresholds and the
/// 12-char floor. Anything else is `false`.
pub fn is_unsafe_placeholder(text: &str, spec: &InputSpec) -> bool {
    let placeholder = &spec.placeholder;
    if placeholder.unsafe_candidates.is_empty() {
        return false;
    }
    let collapsed = collapse_whitespace(text);
    if collapsed.is_empty() {
        return false;
    }
    let collapsed_no_ws: String = collapsed.chars().filter(|c| !c.is_whitespace()).collect();
    let prefix_full: &str = if let Some(p) = collapsed.strip_suffix("...") {
        p.trim_end()
    } else if let Some(p) = collapsed.strip_suffix('…') {
        p.trim_end()
    } else {
        ""
    };
    let prefix_no_ws: String = prefix_full.chars().filter(|c| !c.is_whitespace()).collect();
    let (min_ratio, min_chars) = truncated_bounds(placeholder);
    for raw_cand in &placeholder.unsafe_candidates {
        let cand_collapsed = collapse_whitespace(raw_cand);
        if cand_collapsed.is_empty() {
            continue;
        }
        let cand_no_ws: String = cand_collapsed
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if collapsed == cand_collapsed || collapsed_no_ws == cand_no_ws {
            return true;
        }
        if prefix_no_ws.is_empty() || !cand_no_ws.starts_with(&prefix_no_ws) {
            continue;
        }
        // JS `.length` thresholds are UTF-16 code-unit counts.
        let required =
            min_chars.max((utf16_len(&cand_collapsed) as f64 * min_ratio).ceil() as usize);
        let prefix_len = utf16_len(prefix_full);
        if prefix_len >= required && prefix_len >= UNSAFE_MIN_PREFIX_CHARS {
            return true;
        }
    }
    false
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in text.replace('\r', "").chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out.trim().to_lowercase()
}

/// Placeholder oracle (JS `isPlaceholder`): unsafe overlays are never
/// clearable placeholders; then anchored patterns or truncated candidates.
pub fn is_placeholder(text: &str, spec: &InputSpec) -> bool {
    if is_unsafe_placeholder(text, spec) {
        return false;
    }
    let norm = normalize_placeholder_text(text);
    if norm.is_empty() {
        return false;
    }
    let pattern_hit = spec
        .placeholder
        .patterns
        .iter()
        .any(|p| compile_anchored(p).is_some_and(|re| re.is_match(&norm)));
    pattern_hit || matches_truncated_placeholder(&norm, &spec.placeholder)
}

// ---------------------------------------------------------------------------
// Status decision (JS decideStatus)
// ---------------------------------------------------------------------------

/// Outcome of `decide_status` (JS `{ state, reason?, status? }`).
#[derive(Debug, Clone, PartialEq)]
pub struct StatusDecision {
    /// `"ready"` or `"hold"`.
    pub state: String,
    /// Hold reason (`terminal_absent` / hold word / `status_unknown`).
    pub reason: Option<String>,
    /// Raw status object on allow paths.
    pub status: Option<Value>,
}

/// 7501 readiness (JS `decideStatus`): absent/non-live/unknown always
/// fail-safe `hold`; only `idle`/`done`/`working` proceed (unless the spec
/// allows unreported). `terminal` is the JS-shaped `hc get` object
/// (`Value::Null` models a missing terminal).
pub fn decide_status(terminal: &Value, spec: &InputSpec) -> StatusDecision {
    if terminal.is_null() || terminal.get("error").is_some_and(|e| !e.is_null()) {
        return StatusDecision {
            state: "hold".into(),
            reason: Some("terminal_absent".into()),
            status: None,
        };
    }
    if terminal.get("state").and_then(Value::as_str) != Some("live") {
        return StatusDecision {
            state: "hold".into(),
            reason: Some("terminal_absent".into()),
            status: None,
        };
    }
    let st = terminal.get("status").cloned().filter(|v| !v.is_null());
    let word = st
        .as_ref()
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .map(|w| w.trim().to_lowercase())
        .unwrap_or_default();
    if word.is_empty() {
        return if spec.status.allow_unreported {
            StatusDecision {
                state: "ready".into(),
                reason: None,
                status: st,
            }
        } else {
            StatusDecision {
                state: "hold".into(),
                reason: Some("status_unknown".into()),
                status: None,
            }
        };
    }
    if spec.status.hold_states.iter().any(|h| h == &word) {
        return StatusDecision {
            state: "hold".into(),
            reason: Some(word),
            status: None,
        };
    }
    if READY_STATES.contains(&word.as_str()) {
        return StatusDecision {
            state: "ready".into(),
            reason: None,
            status: st,
        };
    }
    if spec.status.allow_unreported {
        StatusDecision {
            state: "ready".into(),
            reason: None,
            status: st,
        }
    } else {
        StatusDecision {
            state: "hold".into(),
            reason: Some("status_unknown".into()),
            status: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Screen locating (JS locateInput / collectPastedInput)
// ---------------------------------------------------------------------------

/// `locate_input` result (JS `{ state, promptRow?, bodyEndRow?, text, noise, reason? }`).
#[derive(Debug, Clone, PartialEq)]
pub struct LocateResult {
    /// `ready` | `draft` | `placeholder` | `ambiguous`.
    pub state: String,
    /// Ambiguity/failure reason when applicable.
    pub reason: Option<String>,
    /// Prompt row (0-based) when found.
    pub prompt_row: Option<i32>,
    /// Body end row (exclusive-ish boundary, JS `bodyEndRow`) when found.
    pub body_end_row: Option<i32>,
    /// Located input text (empty for `ready`).
    pub text: String,
    /// Whether the raw input region still carries SGR noise.
    pub noise: bool,
}

impl LocateResult {
    fn ambiguous(
        reason: &str,
        prompt_row: Option<i32>,
        body_end_row: Option<i32>,
        noise: bool,
    ) -> Self {
        Self {
            state: "ambiguous".into(),
            reason: Some(reason.into()),
            prompt_row,
            body_end_row,
            text: String::new(),
            noise,
        }
    }
}

fn is_blank(s: &str) -> bool {
    s.trim().is_empty()
}

fn strip_right_with_spec(s: &str, pattern: &str) -> String {
    if pattern == "\\s+$" {
        return s.trim_end().to_string();
    }
    match compile(pattern) {
        Some(re) => re.replace(s, "").into_owned(),
        None => s.to_string(),
    }
}

fn strip_body_line(raw: &str, spec: &InputSpec) -> String {
    let s = strip_right_with_spec(&raw.replace('\r', ""), &spec.body.strip_right);
    let s = match compile(&spec.body.strip_left) {
        Some(re) => re.replace(&s, "").into_owned(),
        None => s,
    };
    s.trim_end().to_string()
}

fn opencode_status_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| compile(OPENCODE_STATUS_ROW_RE).expect("static regex"))
}

/// Strips one leading box char (`┃│▎▌❯›`) plus following blanks (JS inline
/// `/^[┃│▎▌❯›]\s*/`: JS `\s` includes NBSP and FEFF, so trimming after the
/// box char uses the full JS whitespace set).
fn strip_leading_box(s: &str) -> &str {
    let mut chars = s.char_indices();
    if let Some((_, first)) = chars.next()
        && matches!(first, '┃' | '│' | '▎' | '▌' | '❯' | '›')
    {
        let rest = &s[first.len_utf8()..];
        return rest.trim_start_matches(is_js_whitespace);
    }
    s
}

fn is_opencode_status_line(s: &str) -> bool {
    opencode_status_re().is_match(strip_leading_box(s.trim_matches(is_js_whitespace)))
}

/// Bottom-up last prompt row, skipping C929 status rows (JS `findPromptRow`,
/// the single prompt-row oracle shared by locate/collect).
fn find_prompt_row(rows: &[String], prompt_re: &regex::Regex) -> i32 {
    for (i, row) in rows.iter().enumerate().rev() {
        let Some(m) = prompt_re.find(row) else {
            continue;
        };
        // JS `.trim()` includes NBSP/FEFF; Rust `trim()` misses FEFF.
        let rest = strip_sgr_mouse_noise(&row[m.end()..])
            .trim_matches(is_js_whitespace)
            .to_string();
        if opencode_status_re().is_match(&rest) {
            continue;
        }
        return i as i32;
    }
    -1
}

fn owner_footer_hit(line: &str, spec: &InputSpec) -> bool {
    spec.body
        .footer_patterns
        .iter()
        .any(|p| compile(p).is_some_and(|re| re.is_match(line)))
}

fn join_unsafe_rows(
    prompt_rest: &str,
    clean_rows: &[String],
    last_content: i32,
    spec: &InputSpec,
) -> String {
    let mut parts: Vec<String> = vec![prompt_rest.to_string()];
    if last_content >= 0 {
        for row in clean_rows.iter().take((last_content + 1) as usize) {
            if is_blank(row) {
                continue;
            }
            parts.push(strip_sgr_mouse_noise(&strip_body_line(row, spec)));
        }
    }
    parts.join("\n")
}

/// Locates the input box in a plain screen (JS `locateInput`): last prompt
/// row bottom-up; menu rows never jump upward; anything unrecognized is
/// `ambiguous` (fail-closed). `menu=false` skips the menu-row rejection.
pub fn locate_input(text: &str, spec: &InputSpec) -> LocateResult {
    locate_input_with_menu(text, spec, true)
}

/// [`locate_input`] with the JS `{ menu }` option.
pub fn locate_input_with_menu(text: &str, spec: &InputSpec, menu: bool) -> LocateResult {
    let cleaned = text.replace('\r', "");
    let rows: Vec<String> = cleaned.split('\n').map(str::to_string).collect();
    let Some(prompt_re) = build_prompt_regex(spec) else {
        return LocateResult::ambiguous("bad_prompt_config", None, None, false);
    };
    let prompt_row = find_prompt_row(&rows, &prompt_re);
    if prompt_row < 0 {
        return LocateResult::ambiguous("no_prompt", None, None, false);
    }
    let region_noise =
        |end_row: i64| -> bool { input_region_has_sgr_noise(&rows, prompt_row as i64, end_row) };
    let line = &rows[prompt_row as usize];
    if menu
        && let Some(menu_re) = build_menu_regex(spec)
        && menu_re.is_match(line)
    {
        return LocateResult::ambiguous("menu", Some(prompt_row), None, region_noise(-1));
    }
    let m_end = prompt_re.find(line).map(|m| m.end()).unwrap_or(0);
    let prompt_rest_raw = &line[m_end..];
    let prompt_rest = strip_sgr_mouse_noise(
        strip_right_with_spec(prompt_rest_raw, &spec.body.strip_right).trim_end(),
    );

    let mut body_rows: Vec<String> = Vec::new();
    let mut body_end_row: i32 = -1;

    if spec.body.end == "blank" {
        let mut saw_blank = false;
        let mut i = prompt_row + 1;
        while i < rows.len() as i32 {
            let raw = &rows[i as usize];
            let clean = strip_sgr_mouse_noise(raw);
            if is_blank(&clean) {
                if !is_blank(raw) {
                    i += 1;
                    continue;
                }
                saw_blank = true;
                body_end_row = i;
                i += 1;
                continue;
            }
            if is_opencode_status_line(&clean) {
                if body_end_row < 0 {
                    body_end_row = i;
                }
                break;
            }
            let footer = owner_footer_hit(&clean, spec);
            if saw_blank {
                if footer {
                    if body_end_row < 0 {
                        body_end_row = i;
                    }
                    break;
                }
                return LocateResult::ambiguous(
                    "internal_blank",
                    Some(prompt_row),
                    Some(body_end_row),
                    region_noise(body_end_row as i64),
                );
            }
            if footer {
                if !prompt_rest.is_empty() || body_rows.iter().any(|r| !is_blank(r)) {
                    return LocateResult::ambiguous(
                        "footer_without_blank",
                        Some(prompt_row),
                        Some(body_end_row),
                        region_noise(body_end_row as i64),
                    );
                }
                body_end_row = i;
                break;
            }
            let cont_ok = compile(&spec.body.continuation).is_some_and(|re| re.is_match(&clean));
            if !cont_ok {
                if body_end_row < 0 {
                    body_end_row = i;
                }
                break;
            }
            body_rows.push(strip_sgr_mouse_noise(&strip_body_line(&clean, spec)));
            i += 1;
        }
        if body_end_row < 0 {
            body_end_row = rows.len() as i32;
        }
    } else {
        let Some(end_re) = compile(&spec.body.end_pattern) else {
            return LocateResult::ambiguous(
                "bad_body_end_config",
                Some(prompt_row),
                None,
                region_noise(-1),
            );
        };
        let mut rule_rows: Vec<i32> = Vec::new();
        for i in (prompt_row + 1)..(rows.len() as i32) {
            if end_re.is_match(&rows[i as usize]) {
                rule_rows.push(i);
            }
        }
        if rule_rows.is_empty() {
            return LocateResult::ambiguous(
                "no_body_end",
                Some(prompt_row),
                None,
                region_noise(-1),
            );
        }
        body_end_row = *rule_rows.last().expect("non-empty");
        // Peel trailing footer-only blocks between the last two rules
        // (background-task tails must not swallow into the draft).
        if rule_rows.len() >= 2 && !spec.body.footer_patterns.is_empty() {
            let footer_res: Vec<regex::Regex> = spec
                .body
                .footer_patterns
                .iter()
                .filter_map(|p| compile(p))
                .collect();
            let mut k = rule_rows.len() - 1;
            while k >= 1 {
                let mut between: Vec<String> = Vec::new();
                let mut i = rule_rows[k - 1] + 1;
                while i < rule_rows[k] {
                    let clean = strip_sgr_mouse_noise(&rows[i as usize]);
                    if !is_blank(&clean) {
                        between.push(clean);
                    }
                    i += 1;
                }
                if between.is_empty() {
                    break;
                }
                if !between
                    .iter()
                    .all(|row| footer_res.iter().any(|re| re.is_match(row)))
                {
                    break;
                }
                body_end_row = rule_rows[k - 1];
                k -= 1;
            }
        }
        let start = (prompt_row + 1) as usize;
        let end = body_end_row as usize;
        let raw_rows: Vec<String> = rows[start..end].to_vec();
        let clean_rows: Vec<String> = raw_rows.iter().map(|r| strip_sgr_mouse_noise(r)).collect();
        let mut last_content: i32 = -1;
        for (idx, c) in clean_rows.iter().enumerate() {
            if !is_blank(c) {
                last_content = idx as i32;
            }
        }
        if is_unsafe_placeholder(
            &join_unsafe_rows(&prompt_rest, &clean_rows, last_content, spec),
            spec,
        ) {
            return LocateResult::ambiguous(
                "unsafe_placeholder",
                Some(prompt_row),
                Some(body_end_row),
                region_noise(body_end_row as i64),
            );
        }
        for idx in 0..=(last_content.max(-1)) {
            if idx < 0 {
                break;
            }
            let idx = idx as usize;
            if is_blank(&clean_rows[idx])
                && !is_blank(&raw_rows[idx])
                && (idx as i32) < last_content
            {
                continue;
            }
            if is_blank(&clean_rows[idx]) && (idx as i32) < last_content {
                return LocateResult::ambiguous(
                    "internal_blank",
                    Some(prompt_row),
                    Some(body_end_row),
                    region_noise(body_end_row as i64),
                );
            }
        }
        if last_content >= 0 {
            let cont = compile(&spec.body.continuation);
            for row in clean_rows.iter().take(last_content as usize + 1) {
                if is_blank(row) {
                    continue;
                }
                let ok = cont.as_ref().is_some_and(|re| re.is_match(row));
                if !ok {
                    return LocateResult::ambiguous(
                        "unexpected_body_line",
                        Some(prompt_row),
                        Some(body_end_row),
                        region_noise(body_end_row as i64),
                    );
                }
                body_rows.push(strip_sgr_mouse_noise(&strip_body_line(row, spec)));
            }
        }
    }

    let noise = region_noise(body_end_row as i64);
    if body_rows.len() > spec.body.max_rows {
        return LocateResult::ambiguous(
            "too_many_rows",
            Some(prompt_row),
            Some(body_end_row),
            noise,
        );
    }
    let mut joined = prompt_rest.clone();
    for r in &body_rows {
        joined.push('\n');
        joined.push_str(r);
    }
    let body_text = joined.trim_end().to_string();
    if body_text.trim().is_empty() {
        return LocateResult {
            state: "ready".into(),
            reason: None,
            prompt_row: Some(prompt_row),
            body_end_row: Some(body_end_row),
            text: String::new(),
            noise,
        };
    }
    if is_unsafe_placeholder(&body_text, spec) {
        return LocateResult::ambiguous(
            "unsafe_placeholder",
            Some(prompt_row),
            Some(body_end_row),
            noise,
        );
    }
    if is_placeholder(&body_text, spec) {
        return LocateResult {
            state: "placeholder".into(),
            reason: None,
            prompt_row: Some(prompt_row),
            body_end_row: Some(body_end_row),
            text: body_text,
            noise,
        };
    }
    LocateResult {
        state: "draft".into(),
        reason: None,
        prompt_row: Some(prompt_row),
        body_end_row: Some(body_end_row),
        text: body_text,
        noise,
    }
}

/// This-letter anchor (JS `extractSubmitAnchor`): notification id first,
/// else the first line's first 24 UTF-16 code units (min 4 units, JS
/// `first.length >= 4 ? first.slice(0, 24)`).
pub fn extract_submit_anchor(expect_text: Option<&str>) -> Option<String> {
    let text = expect_text?.replace('\r', "");
    let re = compile(r"〔通知\s+([A-Za-z0-9._-]+)〕").expect("static regex");
    if let Some(caps) = re.captures(&text)
        && let Some(g) = caps.get(1)
    {
        return Some(g.as_str().to_string());
    }
    let first = text.lines().next().unwrap_or("").trim();
    if utf16_len(first) >= 4 {
        Some(utf16_take(first, 24))
    } else {
        None
    }
}

fn matches_queued_placeholder(text: &str, patterns: &[String]) -> bool {
    let raw = text;
    let norm = normalize_placeholder_text(raw);
    patterns
        .iter()
        .any(|p| compile_anchored(p).is_some_and(|re| re.is_match(raw) || re.is_match(&norm)))
}

fn matches_anchor_in_segment(segment: &str, anchor: &str) -> bool {
    if anchor.is_empty() {
        return true;
    }
    if segment.contains(anchor) {
        return true;
    }
    let re = compile(r"〔通知\s+([A-Za-z0-9._-]+)(?:\.\.\.|…)").expect("static regex");
    re.captures(segment).is_some_and(|caps| {
        caps.get(1)
            .is_some_and(|g| utf16_len(g.as_str()) >= 6 && anchor.starts_with(g.as_str()))
    })
}

/// Queued-waiting evidence (JS `matchQueuedEvidence`, read-only): input
/// still a draft or anchor mismatch always yields `{ matched: false }`.
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedEvidenceMatch {
    /// Whether queueing is proven.
    pub matched: bool,
    /// `placeholder` | `above_queue` when matched.
    pub via: Option<String>,
}

/// Read-only queued-evidence verdict (never presses keys, never widens success).
pub fn match_queued_evidence(
    screen_text: &str,
    spec: &InputSpec,
    expect_text: Option<&str>,
) -> QueuedEvidenceMatch {
    let Some(qe) = &spec.submit.queued_evidence else {
        return QueuedEvidenceMatch {
            matched: false,
            via: None,
        };
    };
    let loc = locate_input(screen_text, spec);
    if loc.state == "ambiguous" {
        return QueuedEvidenceMatch {
            matched: false,
            via: None,
        };
    }
    if qe.require_input_empty && loc.state != "ready" && loc.state != "placeholder" {
        return QueuedEvidenceMatch {
            matched: false,
            via: None,
        };
    }
    if !qe.placeholder_patterns.is_empty()
        && loc.state == "placeholder"
        && matches_queued_placeholder(&loc.text, &qe.placeholder_patterns)
    {
        return QueuedEvidenceMatch {
            matched: true,
            via: Some("placeholder".into()),
        };
    }
    if !qe.above_line_patterns.is_empty() {
        let anchor = extract_submit_anchor(expect_text);
        if qe.require_anchor && anchor.is_none() {
            return QueuedEvidenceMatch {
                matched: false,
                via: None,
            };
        }
        let rows: Vec<String> = screen_text
            .replace('\r', "")
            .split('\n')
            .map(str::to_string)
            .collect();
        let prompt_row = loc.prompt_row.unwrap_or(0).max(0) as usize;
        for i in 0..prompt_row.min(rows.len()) {
            let hit = qe
                .above_line_patterns
                .iter()
                .any(|p| compile(p).is_some_and(|re| re.is_match(&rows[i])));
            if !hit {
                continue;
            }
            let mut segment = rows[i].clone();
            if let Some(next) = rows.get(i + 1) {
                segment.push_str(next);
            }
            if let Some(a) = &anchor
                && !matches_anchor_in_segment(&segment, a)
            {
                continue;
            }
            return QueuedEvidenceMatch {
                matched: true,
                via: Some("above_queue".into()),
            };
        }
    }
    QueuedEvidenceMatch {
        matched: false,
        via: None,
    }
}

// ---------------------------------------------------------------------------
// collectPastedInput + paste verification helpers
// ---------------------------------------------------------------------------

/// Paste anchor captured before pasting (prompt/body rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteAnchor {
    /// Prompt row before paste.
    pub prompt_row: i32,
    /// Body end row before paste.
    pub body_end_row: i32,
}

/// `collect_pasted_input` result.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectPastedResult {
    /// Whether collection succeeded.
    pub ok: bool,
    /// Failure reason (`menu` / `no_body_end` / …).
    pub reason: Option<String>,
    /// Prompt row when isolated.
    pub prompt_row: Option<i32>,
    /// Body end row when isolated.
    pub body_end_row: Option<i32>,
    /// Collected text (prompt rest + body, soft wraps rejoined).
    pub text: String,
    /// Selected prompt line diagnostic (first 240 chars).
    pub selected_line: Option<String>,
}

fn prompt_diagnostic(rows: &[String], prompt_row: i32) -> (Option<i32>, Option<String>) {
    if prompt_row < 0 || prompt_row as usize >= rows.len() {
        return (Some(prompt_row), None);
    }
    (
        Some(prompt_row),
        Some(
            rows[prompt_row as usize]
                .chars()
                .take(240)
                .collect::<String>(),
        ),
    )
}

/// Collects the just-pasted body under a known full payload (JS
/// `collectPastedInput`): anchored top boundary, internal blanks allowed,
/// soft-wrap rejoined; anchor drift is `paste_anchor_mismatch`.
pub fn collect_pasted_input(
    text: &str,
    spec: &InputSpec,
    anchor: Option<&PasteAnchor>,
) -> CollectPastedResult {
    let cleaned = text.replace('\r', "");
    let rows: Vec<String> = cleaned.split('\n').map(str::to_string).collect();
    let Some(prompt_re) = build_prompt_regex(spec) else {
        return CollectPastedResult {
            ok: false,
            reason: Some("bad_prompt_config".into()),
            prompt_row: None,
            body_end_row: None,
            text: String::new(),
            selected_line: None,
        };
    };
    let prompt_row = find_prompt_row(&rows, &prompt_re);
    if prompt_row < 0 {
        return CollectPastedResult {
            ok: false,
            reason: Some("no_prompt".into()),
            prompt_row: None,
            body_end_row: None,
            text: String::new(),
            selected_line: None,
        };
    }
    let fail = |reason: &str, rows: &[String], prompt_row: i32| {
        let (pr, sel) = prompt_diagnostic(rows, prompt_row);
        CollectPastedResult {
            ok: false,
            reason: Some(reason.into()),
            prompt_row: pr,
            body_end_row: None,
            text: String::new(),
            selected_line: sel,
        }
    };
    let line = &rows[prompt_row as usize];
    if let Some(menu_re) = build_menu_regex(spec)
        && menu_re.is_match(line)
    {
        return fail("menu", &rows, prompt_row);
    }
    let m_end = prompt_re.find(line).map(|m| m.end()).unwrap_or(0);
    let prompt_rest = strip_right_with_spec(&line[m_end..], &spec.body.strip_right)
        .trim_end()
        .to_string();

    let body_end_row: i32 = if spec.body.end == "blank" {
        let mut footer_row: i32 = -1;
        let mut i = rows.len() as i32 - 1;
        while i > prompt_row {
            let clean = strip_sgr_mouse_noise(&rows[i as usize]);
            let status_row = is_opencode_status_line(&clean);
            if status_row || owner_footer_hit(&rows[i as usize], spec) {
                footer_row = i;
                break;
            }
            i -= 1;
        }
        let mut end = if footer_row < 0 {
            rows.len() as i32
        } else {
            footer_row
        };
        if footer_row >= 0 {
            let mut j = footer_row - 1;
            while j > prompt_row {
                if is_blank(&rows[j as usize]) {
                    end = j;
                    break;
                }
                j -= 1;
            }
        }
        end
    } else {
        let Some(end_re) = compile(&spec.body.end_pattern) else {
            return fail("bad_body_end_config", &rows, prompt_row);
        };
        let ends: Vec<i32> = ((prompt_row + 1)..(rows.len() as i32))
            .filter(|i| end_re.is_match(&rows[*i as usize]))
            .collect();
        if ends.len() != 1 {
            return fail(
                if ends.is_empty() {
                    "no_body_end"
                } else {
                    "ambiguous_body_end"
                },
                &rows,
                prompt_row,
            );
        }
        ends[0]
    };

    let raw: Vec<String> =
        rows[(prompt_row + 1).max(0) as usize..body_end_row.max(0) as usize].to_vec();
    let mut last_content: i32 = -1;
    for (idx, r) in raw.iter().enumerate() {
        if !is_blank(r) {
            last_content = idx as i32;
        }
    }
    let cont = compile(&spec.body.continuation);
    let mut out = prompt_rest;
    if last_content >= 0 {
        for row in raw.iter().take(last_content as usize + 1) {
            if is_blank(row) {
                out.push('\n');
                continue;
            }
            let piece = strip_body_line(row, spec);
            let is_cont = cont.as_ref().is_some_and(|re| re.is_match(row));
            if is_cont {
                out.push('\n');
                out.push_str(&piece);
            } else {
                out.push_str(&piece);
            }
        }
    }
    let anchored = match anchor {
        Some(a) => {
            let pd = prompt_row - a.prompt_row;
            let ed = body_end_row - a.body_end_row;
            pd == 0 || ed == 0 || pd == ed
        }
        None => false,
    };
    if !anchored {
        let mut r = fail("paste_anchor_mismatch", &rows, prompt_row);
        r.prompt_row = Some(prompt_row);
        return r;
    }
    CollectPastedResult {
        ok: true,
        reason: None,
        prompt_row: Some(prompt_row),
        body_end_row: Some(body_end_row),
        text: out.trim_end().to_string(),
        selected_line: None,
    }
}

/// Locate-consistent comparable form (JS `comparable`): per-line trimEnd,
/// overall trimEnd; leading/internal differences preserved.
pub fn comparable(text: &str) -> String {
    text.replace('\r', "")
        .split('\n')
        .map(|line| line.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_string()
}

fn soft_wrap_variants(text: &str) -> Vec<String> {
    let raw = text.replace('\r', "");
    let re = regex::Regex::new(r"[ \t]*\n[ \t]*").expect("static regex");
    let fold_space = re
        .replace_all(&raw, " ")
        .trim_end_matches([' ', '\t'])
        .to_string();
    let fold_join = re
        .replace_all(&raw, "")
        .trim_end_matches([' ', '\t'])
        .to_string();
    if fold_space == fold_join {
        vec![fold_space]
    } else {
        vec![fold_space, fold_join]
    }
}

fn soft_wrapped_equals(screen_text: &str, payload: &str) -> bool {
    let want = comparable(payload);
    if want.is_empty() || want.contains('\n') {
        return false;
    }
    let lines: Vec<String> = screen_text
        .replace('\r', "")
        .split('\n')
        .map(|l| l.trim_end().to_string())
        .collect();
    if lines.len() < 2 {
        return false;
    }
    let mut candidates: Vec<String> = vec![String::new()];
    for line in &lines {
        let mut next: Vec<String> = Vec::new();
        for head in &candidates {
            let base = format!("{head}{line}");
            if !want.starts_with(&base) {
                continue;
            }
            if want.as_bytes().get(base.len()) == Some(&b' ') {
                next.push(format!("{base} "));
            }
            next.push(base);
        }
        candidates = next;
        if candidates.is_empty() {
            return false;
        }
    }
    candidates.iter().any(|c| c == &want)
}

fn looks_truncated(screen_text: &str, payload: &str) -> bool {
    let want = comparable(payload);
    let got = comparable(screen_text);
    if want.is_empty()
        || got.is_empty()
        || got.contains('\n')
        || utf16_len(&got) >= utf16_len(&want)
    {
        return false;
    }
    let stem: &str = if let Some(p) = got.strip_suffix('…') {
        p
    } else if let Some(p) = got.strip_suffix("...") {
        p
    } else {
        &got
    };
    if utf16_len(stem) < 12 {
        return false;
    }
    want.starts_with(stem)
}

/// Whether box text is our own courier-notify residue (JS
/// `isCourierNotifyResidue`): starts with `[邮局] ` and carries a notify
/// marker/keyword (soft-wrap aware). Unconfirmed fragments stay human drafts.
pub fn is_courier_notify_residue(text: &str) -> bool {
    for variant in soft_wrap_variants(text) {
        let s = variant.trim();
        if !s.starts_with("[邮局] ") {
            continue;
        }
        if s.contains("你有新信") || s.contains("封新信") || s.contains("〔通知") {
            return true;
        }
    }
    false
}

fn collapsed_payload_matches(text: &str, payload: &str, spec: &InputSpec) -> bool {
    let Some(rule) = &spec.paste.collapsed else {
        return false;
    };
    let visible = text.trim();
    if visible.is_empty() || visible.contains('\n') {
        return false;
    }
    let Some(re) = compile(&rule.pattern) else {
        return false;
    };
    let Some(caps) = re.captures(visible) else {
        return false;
    };
    let num = |name: &str| -> Option<i64> {
        caps.name(name).and_then(|m| m.as_str().parse::<i64>().ok())
    };
    let payload_chars = payload.chars().count() as i64;
    let payload_lines = payload.split('\n').count() as i64;
    if let Some(chars) = num("chars") {
        if chars != payload_chars {
            return false;
        }
    } else if caps.name("chars").is_some() {
        return false;
    }
    if let Some(lines) = num("lines") {
        if lines != payload_lines {
            return false;
        }
    } else if caps.name("lines").is_some() {
        return false;
    }
    if let Some(extra) = num("extraLines") {
        if extra != payload_lines - 1 {
            return false;
        }
    } else if caps.name("extraLines").is_some() {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Transport + actions (JS defaultDeps / action*)
// ---------------------------------------------------------------------------

/// Injectable terminal transport (JS `deps`): every action runs against
/// this surface; the real implementation is [`HerdrInputTransport`].
pub trait InputTransport {
    /// Raw `hc get` object (`{"error": ...}` on failure, JS-shaped).
    fn get_terminal(&self, term: &str) -> Value;
    /// Plain screen read.
    fn read_screen(&self, term: &str) -> ReadScreenOutcome;
    /// Send keys.
    fn send_keys(&self, term: &str, keys: &[String]) -> KeysOutcome;
    /// Bracketed-paste without Enter.
    fn paste_no_enter(&self, term: &str, text: &str) -> crate::pty_lock::PasteOutcome;
    /// Sleep (poll delays).
    fn sleep_ms(&self, ms: u64);
    /// Clock (ms since epoch).
    fn now_ms(&self) -> i64;
    /// Cooperative cancellation flag checked immediately before issuing any
    /// `hc` write command (`send_keys` / `paste_no_enter`).
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Real transport: `hc get/read/keys` + framed bracketed paste.
pub struct HerdrInputTransport;

impl InputTransport for HerdrInputTransport {
    fn get_terminal(&self, term: &str) -> Value {
        crate::input::herdr::get_terminal(term)
    }
    fn read_screen(&self, term: &str) -> ReadScreenOutcome {
        crate::input::herdr::read_screen(term)
    }
    fn send_keys(&self, term: &str, keys: &[String]) -> KeysOutcome {
        crate::input::herdr::send_keys(term, keys)
    }
    fn paste_no_enter(&self, term: &str, text: &str) -> crate::pty_lock::PasteOutcome {
        crate::pty_lock::paste_text_no_enter_sync(
            term,
            text,
            &crate::pty_lock::PasteOpts::default(),
        )
    }
    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    fn now_ms(&self) -> i64 {
        crate::hc::now_ms()
    }
}

fn keys_failed(r: &KeysOutcome) -> bool {
    r.error.is_some() || r.status != 0
}

fn read_turn(t: &Value) -> Option<i64> {
    t.get("turn")
        .and_then(Value::as_i64)
        .or_else(|| t.pointer("/status/turn").and_then(Value::as_i64))
}

/// `action_status` result.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusActionResult {
    /// Success flag.
    pub ok: bool,
    /// Action name.
    pub action: String,
    /// Failure reason.
    pub reason: Option<String>,
    /// Exit code (3 on hold, JS default).
    pub exit_code: i32,
    /// Engine label.
    pub engine: String,
    /// Terminal addressed.
    pub term: String,
    /// Raw status object when present.
    pub status: Option<Value>,
    /// Normalized status word (`""` when absent).
    pub status_word: String,
    /// Herdr turn when known.
    pub turn: Option<i64>,
}

/// `action_status` (JS): decide 7501 readiness for one terminal.
pub fn action_status(
    deps: &dyn InputTransport,
    term: &str,
    engine: &str,
    spec: &InputSpec,
) -> StatusActionResult {
    let t = deps.get_terminal(term);
    let turn = read_turn(&t);
    let status = t.get("status").cloned().filter(|v| !v.is_null());
    let decided = decide_status(&t, spec);
    if decided.state == "hold" {
        return StatusActionResult {
            ok: false,
            action: "status".into(),
            reason: decided.reason,
            exit_code: 3,
            engine: engine.into(),
            term: term.into(),
            status,
            status_word: String::new(),
            turn,
        };
    }
    let word = t
        .pointer("/status/state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    StatusActionResult {
        ok: true,
        action: "status".into(),
        reason: None,
        exit_code: 0,
        engine: engine.into(),
        term: term.into(),
        status,
        status_word: word,
        turn,
    }
}

/// `action_locate` result.
#[derive(Debug, Clone, PartialEq)]
pub struct LocateActionResult {
    /// Success flag.
    pub ok: bool,
    /// Action name (`locate`, rewritten by copy/clear/paste callers).
    pub action: String,
    /// Failure reason.
    pub reason: Option<String>,
    /// Exit code.
    pub exit_code: i32,
    /// Engine label.
    pub engine: String,
    /// Terminal addressed.
    pub term: String,
    /// Located state (`ready|draft|placeholder`) on success.
    pub state: Option<String>,
    /// Prompt row when known.
    pub prompt_row: Option<i32>,
    /// Selected prompt line diagnostic.
    pub prompt_line: Option<String>,
    /// Body end row on success.
    pub body_end_row: Option<i32>,
    /// Located text on success.
    pub text: String,
    /// Whether the located state is a placeholder.
    pub placeholder: bool,
    /// Whether the raw region carried SGR noise.
    pub noise: bool,
    /// Whether the read reported `complete:false` (informational, I-198).
    pub incomplete: bool,
    /// Read `how` when known.
    pub how: Option<Value>,
    /// Read `why` when known (ambiguous path).
    pub why: Option<Value>,
}

/// I-522: `agy` rating bar replaces the composer momentarily; treat as temporarily busy.
pub fn is_agy_rating_bar(engine: &str, text: &str) -> bool {
    matches!(engine.trim().to_ascii_lowercase().as_str(), "agy" | "antigravity")
        && crate::hc::strip_ansi(text).replace('\r', "").lines().rev().map(str::trim).filter(|l| !l.is_empty()).take(10)
            .any(|l| { let s = l.to_lowercase(); s.contains("how's the cli experience") || s.contains("how\u{2019}s the cli experience") })
}

/// `action_locate` (JS): status gate + read + locate. `complete:false`
/// never vetoes the current screen; `incomplete` is surfaced for logging.
pub fn action_locate(
    deps: &dyn InputTransport,
    term: &str,
    engine: &str,
    spec: &InputSpec,
) -> LocateActionResult {
    let st = action_status(deps, term, engine, spec);
    if !st.ok {
        return LocateActionResult {
            ok: false,
            action: "locate".into(),
            reason: st.reason,
            exit_code: st.exit_code,
            engine: st.engine,
            term: st.term,
            state: None,
            prompt_row: None,
            prompt_line: None,
            body_end_row: None,
            text: String::new(),
            placeholder: false,
            noise: false,
            incomplete: false,
            how: None,
            why: None,
        };
    }
    let scr = deps.read_screen(term);
    if scr.error.is_some() {
        return LocateActionResult {
            ok: false,
            action: "locate".into(),
            reason: Some("read_failed".into()),
            exit_code: 4,
            engine: engine.into(),
            term: term.into(),
            state: None,
            prompt_row: None,
            prompt_line: None,
            body_end_row: None,
            text: String::new(),
            placeholder: false,
            noise: false,
            incomplete: false,
            how: scr.how,
            why: scr.why,
        };
    }
    let incomplete = !scr.complete;
    let loc = locate_input(&scr.text, spec);
    let screen_rows: Vec<String> = scr
        .text
        .replace('\r', "")
        .split('\n')
        .map(str::to_string)
        .collect();
    let prompt_line = loc.prompt_row.and_then(|pr| {
        if pr >= 0 && (pr as usize) < screen_rows.len() {
            Some(
                screen_rows[pr as usize]
                    .chars()
                    .take(240)
                    .collect::<String>(),
            )
        } else {
            None
        }
    });
    if loc.state == "ambiguous" {
        return LocateActionResult {
            ok: false,
            action: "locate".into(),
            reason: if is_agy_rating_bar(engine, &scr.text) { Some("temporarily_busy".into()) } else { loc.reason },
            exit_code: 3,
            engine: engine.into(),
            term: term.into(),
            state: None,
            prompt_row: loc.prompt_row,
            prompt_line,
            body_end_row: loc.body_end_row,
            text: String::new(),
            placeholder: false,
            noise: loc.noise,
            incomplete,
            how: scr.how,
            why: scr.why,
        };
    }
    LocateActionResult {
        ok: true,
        action: "locate".into(),
        reason: None,
        exit_code: 0,
        engine: engine.into(),
        term: term.into(),
        placeholder: loc.state == "placeholder",
        state: Some(loc.state),
        prompt_row: loc.prompt_row,
        prompt_line,
        body_end_row: loc.body_end_row,
        text: loc.text,
        noise: loc.noise,
        incomplete,
        how: scr.how,
        why: None,
    }
}

/// `action_copy` result.
#[derive(Debug, Clone, PartialEq)]
pub struct CopyActionResult {
    /// Success flag.
    pub ok: bool,
    /// Action name.
    pub action: String,
    /// Failure reason.
    pub reason: Option<String>,
    /// Exit code.
    pub exit_code: i32,
    /// Engine label.
    pub engine: String,
    /// Terminal addressed.
    pub term: String,
    /// Copied text on success.
    pub text: String,
    /// Whether the copied text is a placeholder.
    pub placeholder: bool,
    /// Prompt row on success.
    pub prompt_row: Option<i32>,
    /// Body end row on success.
    pub body_end_row: Option<i32>,
}

/// `action_copy` (JS): locate and return the box text.
pub fn action_copy(
    deps: &dyn InputTransport,
    term: &str,
    engine: &str,
    spec: &InputSpec,
) -> CopyActionResult {
    let loc = action_locate(deps, term, engine, spec);
    if !loc.ok {
        return CopyActionResult {
            ok: false,
            action: "copy".into(),
            reason: loc.reason,
            exit_code: loc.exit_code,
            engine: loc.engine,
            term: loc.term,
            text: String::new(),
            placeholder: false,
            prompt_row: loc.prompt_row,
            body_end_row: loc.body_end_row,
        };
    }
    CopyActionResult {
        ok: true,
        action: "copy".into(),
        reason: None,
        exit_code: 0,
        engine: loc.engine,
        term: loc.term,
        text: loc.text,
        placeholder: loc.placeholder,
        prompt_row: loc.prompt_row,
        body_end_row: loc.body_end_row,
    }
}

/// `action_clear` result.
#[derive(Debug, Clone, PartialEq)]
pub struct ClearActionResult {
    /// Success flag.
    pub ok: bool,
    /// Action name.
    pub action: String,
    /// Failure reason.
    pub reason: Option<String>,
    /// Exit code.
    pub exit_code: i32,
    /// Engine label.
    pub engine: String,
    /// Terminal addressed.
    pub term: String,
    /// Whether keys actually cleared something.
    pub cleared: bool,
    /// Initial located state (`ready|draft|placeholder`).
    pub was: Option<String>,
    /// Rounds spent when keys were sent.
    pub rounds: Option<u32>,
    /// Move-to-end keys actually sent.
    pub move_keys: Vec<String>,
    /// Placeholder dropped without textual difference (JS `placeholderDropped`).
    pub placeholder_dropped: bool,
    /// Noise was seen in the region (JS `noise` on failure).
    pub noise: bool,
    /// Noise cleared success (JS `noiseCleared`).
    pub noise_cleared: bool,
}

/// `action_clear` (JS): configured move-to-end + clear keys, re-locating
/// each round; placeholders are attempted too (deletable ⇒ real draft).
/// `allow_internal_blank` widens only the `internal_blank` entry gate.
pub fn action_clear(
    deps: &dyn InputTransport,
    term: &str,
    engine: &str,
    spec: &InputSpec,
    allow_internal_blank: bool,
) -> ClearActionResult {
    let fail = |reason: &str, exit_code: i32| ClearActionResult {
        ok: false,
        action: "clear".into(),
        reason: Some(reason.into()),
        exit_code,
        engine: engine.into(),
        term: term.into(),
        cleared: false,
        was: None,
        rounds: None,
        move_keys: Vec::new(),
        placeholder_dropped: false,
        noise: false,
        noise_cleared: false,
    };
    let first = action_locate(deps, term, engine, spec);
    let unreadable_draft =
        allow_internal_blank && !first.ok && first.reason.as_deref() == Some("internal_blank");
    if !first.ok && !unreadable_draft {
        let mut r = fail(
            first.reason.as_deref().unwrap_or("locate_failed"),
            first.exit_code,
        );
        r.was = first.state.clone();
        return r;
    }
    if first.ok && first.state.as_deref() == Some("ready") && !first.noise {
        return ClearActionResult {
            ok: true,
            action: "clear".into(),
            reason: None,
            exit_code: 0,
            engine: engine.into(),
            term: term.into(),
            cleared: false,
            was: Some("ready".into()),
            rounds: None,
            move_keys: Vec::new(),
            placeholder_dropped: false,
            noise: false,
            noise_cleared: false,
        };
    }
    let was = if first.ok {
        first.state.clone().unwrap_or_else(|| "draft".into())
    } else {
        "draft".into()
    };
    let mut saw_noise = first.noise;
    let first_norm = normalize_placeholder_text(if first.ok { first.text.as_str() } else { "" });
    let mut moved_keys: Vec<String> = Vec::new();
    if !spec.clear.move_to_end.is_empty() {
        if deps.is_cancelled() {
            let mut r = fail("cancelled", 4);
            r.was = Some(was.clone());
            return r;
        }
        let mv = deps.send_keys(term, &spec.clear.move_to_end);
        if keys_failed(&mv) {
            let mut r = fail("read_failed", 4);
            r.was = Some(was.clone());
            return r;
        }
        moved_keys = spec.clear.move_to_end.clone();
    }
    let mut last_state = was.clone();
    for round in 0..spec.clear.max_rounds {
        if deps.is_cancelled() {
            let mut r = fail("cancelled", 4);
            r.was = Some(was.clone());
            r.move_keys = moved_keys.clone();
            return r;
        }
        let k = deps.send_keys(term, &spec.clear.keys);
        if keys_failed(&k) {
            let mut r = fail("read_failed", 4);
            r.was = Some(was.clone());
            r.move_keys = moved_keys.clone();
            return r;
        }
        deps.sleep_ms(spec.clear.poll_ms);
        let again = action_locate(deps, term, engine, spec);
        if !again.ok && again.reason.as_deref() != Some("internal_blank") {
            let mut r = fail(
                again.reason.as_deref().unwrap_or("locate_failed"),
                again.exit_code,
            );
            r.was = Some(was.clone());
            r.move_keys = moved_keys.clone();
            return r;
        }
        if !again.ok {
            last_state = "draft".into();
            continue;
        }
        let again_state = again.state.clone().unwrap_or_default();
        last_state = again_state.clone();
        if again.noise {
            saw_noise = true;
        }
        if saw_noise {
            if again_state == "ready" && !again.noise {
                return ClearActionResult {
                    ok: true,
                    action: "clear".into(),
                    reason: None,
                    exit_code: 0,
                    engine: engine.into(),
                    term: term.into(),
                    cleared: true,
                    was: Some(was.clone()),
                    rounds: Some(round + 1),
                    move_keys: moved_keys,
                    placeholder_dropped: false,
                    noise: false,
                    noise_cleared: true,
                };
            }
            continue;
        }
        let placeholder_transition = again_state == "placeholder"
            && (was == "draft"
                || (was == "placeholder" && normalize_placeholder_text(&again.text) != first_norm));
        if again_state == "ready" || placeholder_transition {
            return ClearActionResult {
                ok: true,
                action: "clear".into(),
                reason: None,
                exit_code: 0,
                engine: engine.into(),
                term: term.into(),
                cleared: true,
                was: Some(was.clone()),
                rounds: Some(round + 1),
                move_keys: moved_keys,
                placeholder_dropped: false,
                noise: false,
                noise_cleared: false,
            };
        }
    }
    if saw_noise {
        let mut r = fail("clear_failed", 4);
        r.was = Some(was);
        r.move_keys = moved_keys;
        r.noise = true;
        return r;
    }
    if was == "placeholder" && last_state == "placeholder" {
        return ClearActionResult {
            ok: true,
            action: "clear".into(),
            reason: None,
            exit_code: 0,
            engine: engine.into(),
            term: term.into(),
            cleared: false,
            was: Some(was),
            rounds: Some(spec.clear.max_rounds),
            move_keys: moved_keys,
            placeholder_dropped: true,
            noise: false,
            noise_cleared: false,
        };
    }
    let mut r = fail("clear_failed", 4);
    r.was = Some(was);
    r.move_keys = moved_keys;
    r
}

/// Known-payload verification detail (JS `detail(...)` in verifyKnownPayload).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VerifyDetail {
    /// Whether the payload is proven present.
    pub ok: bool,
    /// Verification path (`locate` / `collapsed` / `soft_wrap` / `anchored_body` / `read`).
    pub via: Option<String>,
    /// Failure reason.
    pub reason: Option<String>,
    /// Selected prompt row.
    pub prompt_row: Option<i32>,
    /// Selected prompt line (≤240 chars).
    pub selected_line: Option<String>,
    /// Expected comparable text (≤300 chars).
    pub expected: Option<String>,
    /// Actual comparable text (≤300 chars).
    pub actual: Option<String>,
    /// SGR noise present.
    pub noise: bool,
    /// Horizontal truncation detected.
    pub truncated: bool,
    /// Read reported incomplete (informational).
    pub incomplete: bool,
}

fn detail(
    want: &str,
    prompt_row: Option<i32>,
    selected: Option<String>,
    actual: Option<String>,
) -> VerifyDetail {
    VerifyDetail {
        ok: false,
        via: None,
        reason: None,
        prompt_row,
        // JS `slice(0, 240)` / `slice(0, 300)` count UTF-16 code units.
        selected_line: selected.map(|s| utf16_take(&s, 240)),
        expected: Some(utf16_take(want, 300)),
        actual: actual.map(|a| utf16_take(&a, 300)),
        noise: false,
        truncated: false,
        incomplete: false,
    }
}

fn verify_known_payload(
    deps: &dyn InputTransport,
    term: &str,
    engine: &str,
    spec: &InputSpec,
    payload: &str,
    anchor: Option<&PasteAnchor>,
) -> VerifyDetail {
    let loc = action_locate(deps, term, engine, spec);
    let want = comparable(payload);
    if loc.ok {
        let noise = loc.noise;
        let mut base = detail(
            &want,
            loc.prompt_row,
            loc.prompt_line.clone(),
            Some(comparable(&loc.text)),
        );
        if comparable(&loc.text) == want {
            if noise {
                base.via = Some("locate".into());
                base.reason = Some("sgr_noise".into());
                base.noise = true;
                return base;
            }
            base.via = Some("locate".into());
            base.ok = true;
            return base;
        }
        if collapsed_payload_matches(&loc.text, payload, spec) {
            if noise {
                base.via = Some("collapsed".into());
                base.reason = Some("sgr_noise".into());
                base.noise = true;
                return base;
            }
            base.via = Some("collapsed".into());
            base.ok = true;
            return base;
        }
        if soft_wrapped_equals(&loc.text, payload) {
            if noise {
                base.via = Some("soft_wrap".into());
                base.reason = Some("sgr_noise".into());
                base.noise = true;
                return base;
            }
            base.via = Some("soft_wrap".into());
            base.ok = true;
            return base;
        }
        if looks_truncated(&loc.text, payload) {
            base.via = Some("locate".into());
            base.reason = Some("verify_truncated".into());
            base.truncated = true;
            return base;
        }
        base.via = Some("locate".into());
        base.noise = noise;
        return base;
    }
    let reason = loc.reason.clone().unwrap_or_default();
    if reason != "internal_blank" && reason != "unexpected_body_line" {
        let mut d = detail(&want, loc.prompt_row, loc.prompt_line.clone(), None);
        d.via = Some("locate".into());
        d.reason = Some(reason);
        return d;
    }
    let Some(anchor) = anchor else {
        let mut d = detail(&want, loc.prompt_row, loc.prompt_line.clone(), None);
        d.via = Some("locate".into());
        d.reason = Some("paste_anchor_missing".into());
        return d;
    };
    let scr = deps.read_screen(term);
    if scr.error.is_some() {
        let mut d = detail(&want, None, None, None);
        d.via = Some("read".into());
        d.reason = Some("read_failed".into());
        return d;
    }
    let incomplete = !scr.complete;
    let pasted = collect_pasted_input(&scr.text, spec, Some(anchor));
    let rows: Vec<String> = scr
        .text
        .replace('\r', "")
        .split('\n')
        .map(str::to_string)
        .collect();
    let noise = if pasted.ok {
        pasted.prompt_row.is_some_and(|pr| {
            input_region_has_sgr_noise(
                &rows,
                pr as i64,
                pasted.body_end_row.map(|e| e as i64).unwrap_or(-1),
            )
        })
    } else {
        false
    };
    let matched = pasted.ok
        && (comparable(&pasted.text) == want || soft_wrapped_equals(&pasted.text, payload));
    let (diag_row, diag_line, diag_actual) = if pasted.ok {
        (
            pasted.prompt_row,
            pasted.prompt_row.and_then(|pr| {
                rows.get(pr as usize)
                    .map(|r| r.chars().take(240).collect::<String>())
            }),
            Some(pasted.text.clone()),
        )
    } else {
        (
            pasted.prompt_row.or(loc.prompt_row),
            pasted
                .selected_line
                .clone()
                .or_else(|| loc.prompt_line.clone()),
            None,
        )
    };
    let mut d = detail(&want, diag_row, diag_line, diag_actual);
    d.via = Some("anchored_body".into());
    d.incomplete = incomplete;
    if matched && noise {
        d.reason = Some("sgr_noise".into());
        d.noise = true;
        return d;
    }
    if matched {
        d.ok = true;
        d.noise = false;
        return d;
    }
    d.reason = if pasted.ok {
        None
    } else {
        pasted.reason.clone()
    };
    d.noise = noise;
    d
}

fn verify_ok(d: &VerifyDetail) -> bool {
    d.ok
}

/// `action_paste` result.
#[derive(Debug, Clone, PartialEq)]
pub struct PasteActionResult {
    /// Success flag.
    pub ok: bool,
    /// Action name.
    pub action: String,
    /// Failure reason.
    pub reason: Option<String>,
    /// Exit code.
    pub exit_code: i32,
    /// Engine label.
    pub engine: String,
    /// Terminal addressed.
    pub term: String,
    /// `precheck` (nothing pasted yet) or `pasted` (keys already sent).
    pub phase: Option<String>,
    /// Located state for `not_ready` failures.
    pub state: Option<String>,
    /// Machine-readable sub-reason (`why` in JS).
    pub why: Option<String>,
    /// Detail string for transport failures.
    pub detail: Option<String>,
    /// Whether paste was attempted.
    pub pasted: bool,
    /// Verification path on success.
    pub verified_via: Option<String>,
    /// Horizontal truncation (unverifiable, I-196).
    pub truncated: bool,
    /// Truncation ⇒ unverifiable.
    pub unverifiable: bool,
    /// Expected comparable length on final mismatch.
    pub expected_len: Option<usize>,
    /// Last verification detail.
    pub verify: Option<VerifyDetail>,
    /// Pre-paste anchor (`promptRow`/`bodyEndRow`) on success, so callers
    /// can run `action_submit`'s anchored-body verification (JS `anchor`).
    pub anchor: Option<PasteAnchor>,
}

/// `action_paste` (JS): only `ready`/`placeholder` boxes; post-paste
/// full-payload verification; mismatch never retries blindly (one SGR-noise
/// re-paste only). Noise in a ready box is cleared before pasting.
pub fn action_paste(
    deps: &dyn InputTransport,
    term: &str,
    engine: &str,
    spec: &InputSpec,
    payload: &str,
) -> PasteActionResult {
    let fail = |reason: &str, exit_code: i32, phase: &str| PasteActionResult {
        ok: false,
        action: "paste".into(),
        reason: Some(reason.into()),
        exit_code,
        engine: engine.into(),
        term: term.into(),
        phase: Some(phase.into()),
        state: None,
        why: None,
        detail: None,
        pasted: false,
        verified_via: None,
        truncated: false,
        unverifiable: false,
        expected_len: None,
        verify: None,
        anchor: None,
    };
    if payload.is_empty() {
        return fail("empty_text", 2, "precheck");
    }
    let usable = |state: Option<&str>| matches!(state, Some("ready" | "placeholder"));

    // clearBox: scrub (internal-blank tolerant) then re-locate usable.
    // Err carries the JS `reason` string used as paste detail.
    let clear_box = |deps: &dyn InputTransport| -> Result<LocateActionResult, String> {
        let scrub = action_clear(deps, term, engine, spec, true);
        if !scrub.ok {
            return Err(scrub.reason.unwrap_or_else(|| "clear_failed".into()));
        }
        let again = action_locate(deps, term, engine, spec);
        if !again.ok {
            return Err(again
                .reason
                .clone()
                .unwrap_or_else(|| "locate_failed".into()));
        }
        if !usable(again.state.as_deref()) {
            return Err("not_ready".into());
        }
        Ok(again)
    };
    let paste_once = |deps: &dyn InputTransport| -> Option<PasteActionResult> {
        if deps.is_cancelled() {
            let mut r = fail("cancelled", 4, "precheck");
            r.pasted = false;
            return Some(r);
        }
        let pr = deps.paste_no_enter(term, payload);
        if pr.ok {
            return None;
        }
        let why = pr
            .error
            .clone()
            .map(|e| e.chars().take(160).collect::<String>())
            .or_else(|| pr.reason.clone())
            .unwrap_or_else(|| "paste_failed".into());
        let mut r = fail("paste_failed", 4, "pasted");
        r.detail = Some(why);
        r.pasted = true;
        Some(r)
    };

    let mut before = action_locate(deps, term, engine, spec);
    if !before.ok {
        let mut r = fail(
            before.reason.as_deref().unwrap_or("locate_failed"),
            before.exit_code,
            "precheck",
        );
        r.state = before.state.clone();
        return r;
    }
    if !usable(before.state.as_deref()) {
        let mut r = fail("not_ready", 3, "precheck");
        r.state = before.state.clone();
        return r;
    }
    if before.noise {
        match clear_box(deps) {
            Ok(refreshed) => before = refreshed,
            Err(detail_reason) if detail_reason == "cancelled" => {
                return fail("cancelled", 4, "precheck");
            }
            Err(detail_reason) => {
                let mut r = fail("paste_sgr_noise", 4, "pasted");
                r.why = Some("noise_clear_failed".into());
                r.detail = Some(detail_reason);
                r.pasted = true;
                return r;
            }
        }
    }
    if let Some(r) = paste_once(deps) {
        return r;
    }
    let mut anchor = PasteAnchor {
        prompt_row: before.prompt_row.unwrap_or(-1),
        body_end_row: before.body_end_row.unwrap_or(-1),
    };
    let mut repasted = false;
    let mut last_verify;
    let mut deadline = deps.now_ms() + spec.paste.timeout_ms as i64;
    loop {
        let last = verify_known_payload(deps, term, engine, spec, payload, Some(&anchor));
        let ok = verify_ok(&last);
        last_verify = Some(last.clone());
        if ok {
            return PasteActionResult {
                ok: true,
                action: "paste".into(),
                reason: None,
                exit_code: 0,
                engine: engine.into(),
                term: term.into(),
                phase: Some("pasted".into()),
                state: None,
                why: None,
                detail: None,
                pasted: true,
                verified_via: last.via.clone(),
                truncated: false,
                unverifiable: false,
                expected_len: None,
                verify: None,
                anchor: Some(anchor),
            };
        }
        if last.reason.as_deref() == Some("read_failed")
            || last.reason.as_deref() == Some("read_incomplete")
        {
            let mut r = fail(last.reason.as_deref().unwrap_or("read_failed"), 4, "pasted");
            r.pasted = true;
            r.verify = Some(last);
            return r;
        }
        if last.truncated {
            let mut r = fail("paste_mismatch", 4, "pasted");
            r.why = Some("verify_truncated".into());
            r.truncated = true;
            r.unverifiable = true;
            r.pasted = true;
            r.verify = Some(last);
            return r;
        }
        if last.reason.as_deref() == Some("sgr_noise") || last.noise {
            if repasted {
                let mut r = fail("paste_sgr_noise", 4, "pasted");
                r.why = Some("sgr_noise".into());
                r.pasted = true;
                r.verify = Some(last);
                return r;
            }
            match clear_box(deps) {
                Ok(refreshed) => {
                    before = refreshed;
                }
                Err(detail_reason) => {
                    let mut r = fail("paste_sgr_noise", 4, "pasted");
                    r.why = Some("noise_clear_failed".into());
                    r.detail = Some(detail_reason);
                    r.pasted = true;
                    return r;
                }
            }
            anchor = PasteAnchor {
                prompt_row: before.prompt_row.unwrap_or(-1),
                body_end_row: before.body_end_row.unwrap_or(-1),
            };
            if let Some(r) = paste_once(deps) {
                return r;
            }
            repasted = true;
            deadline = deps.now_ms() + spec.paste.timeout_ms as i64;
            continue;
        }
        if let Some(reason) = &last.reason
            && reason != "internal_blank"
            && reason != "unexpected_body_line"
        {
            let mut r = fail("paste_mismatch", 4, "pasted");
            r.pasted = true;
            // Preserve the verify detail (selected row/expected/actual);
            // noise with a null reason is reported as `sgr_noise`.
            if last.noise && last.reason.is_none() {
                r.why = Some("sgr_noise".into());
            }
            r.verify = Some(last);
            return r;
        }
        if deps.now_ms() >= deadline {
            break;
        }
        deps.sleep_ms(spec.paste.poll_ms);
    }
    let mut r = fail("paste_mismatch", 4, "pasted");
    r.pasted = true;
    r.expected_len = Some(utf16_len(&comparable(payload)));
    if last_verify
        .as_ref()
        .is_some_and(|v| v.noise && v.reason.is_none())
    {
        r.why = Some("sgr_noise".into());
    }
    r.verify = last_verify;
    r
}

/// `action_submit` result.
#[derive(Debug, Clone, PartialEq)]
pub struct SubmitActionResult {
    /// Success flag.
    pub ok: bool,
    /// Action name.
    pub action: String,
    /// Failure reason.
    pub reason: Option<String>,
    /// Exit code.
    pub exit_code: i32,
    /// Engine label.
    pub engine: String,
    /// Terminal addressed.
    pub term: String,
    /// Whether submission is proven.
    pub submitted: bool,
    /// Turn after submission.
    pub turn: Option<i64>,
    /// State word after submission (transition/queued paths).
    pub state: Option<String>,
    /// Queued-evidence success.
    pub queued: bool,
    /// Queued evidence path.
    pub queued_via: Option<String>,
    /// Enter may have landed (never auto-retry as definite failure).
    pub uncertain: bool,
    /// Transport may have had side effects.
    pub side_effect_possible: bool,
    /// Transport detail.
    pub detail: Option<String>,
    /// Sub-reason for `not_ready`.
    pub why: Option<String>,
    /// SGR noise blocked submission.
    pub noise: bool,
    /// Pre-submit verification detail.
    pub verify: Option<VerifyDetail>,
}

/// `action_submit` (JS): optional expected-text pre-check (zero keys on
/// mismatch), Enter, then turn-increment / state-leave / queued-evidence
/// confirmation; timeout is `uncertain`, never fake success.
pub fn action_submit(
    deps: &dyn InputTransport,
    term: &str,
    engine: &str,
    spec: &InputSpec,
    expect_text: Option<&str>,
    paste_anchor: Option<&PasteAnchor>,
) -> SubmitActionResult {
    let fail = |reason: &str, exit_code: i32| SubmitActionResult {
        ok: false,
        action: "submit".into(),
        reason: Some(reason.into()),
        exit_code,
        engine: engine.into(),
        term: term.into(),
        submitted: false,
        turn: None,
        state: None,
        queued: false,
        queued_via: None,
        uncertain: false,
        side_effect_possible: false,
        detail: None,
        why: None,
        noise: false,
        verify: None,
    };
    if let Some(expect) = expect_text {
        let seen = verify_known_payload(deps, term, engine, spec, expect, paste_anchor);
        if !verify_ok(&seen) {
            let mut r = fail("not_ready", 3);
            // Preserve the verify detail (selected row/expected/actual);
            // noise present (even with a null reason) reports `sgr_noise`.
            r.noise = seen.noise || seen.reason.as_deref() == Some("sgr_noise");
            r.why = if r.noise {
                Some("sgr_noise".into())
            } else {
                seen.reason.clone()
            };
            r.verify = Some(seen);
            return r;
        }
    }
    let st = action_status(deps, term, engine, spec);
    if !st.ok {
        let mut r = fail(st.reason.as_deref().unwrap_or("status_hold"), st.exit_code);
        r.action = "submit".into();
        return r;
    }
    let before_word = st.status_word.to_lowercase();
    let before_turn = st.turn;
    if deps.is_cancelled() {
        return fail("cancelled", 4);
    }
    let k = deps.send_keys(term, &spec.submit.keys);
    if keys_failed(&k) {
        let mut r = fail("submit_transport", 4);
        r.uncertain = true;
        r.side_effect_possible = true;
        r.detail = Some(k.error.clone().unwrap_or_default());
        return r;
    }
    let deadline = deps.now_ms() + spec.submit.timeout_ms as i64;
    loop {
        deps.sleep_ms(spec.submit.poll_ms);
        let t = deps.get_terminal(term);
        let transport_failed = t.get("error").is_some_and(|e| !e.is_null());
        if !transport_failed {
            let word = t
                .pointer("/status/state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let turn = read_turn(&t);
            if let (Some(bt), Some(now_turn)) = (before_turn, turn)
                && now_turn > bt
            {
                return SubmitActionResult {
                    ok: true,
                    action: "submit".into(),
                    reason: None,
                    exit_code: 0,
                    engine: engine.into(),
                    term: term.into(),
                    submitted: true,
                    turn: Some(now_turn),
                    state: None,
                    queued: false,
                    queued_via: None,
                    uncertain: false,
                    side_effect_possible: false,
                    detail: None,
                    why: None,
                    noise: false,
                    verify: None,
                };
            }
            if spec.status.hold_states.iter().any(|h| h == &word) {
                return fail(&word, 3);
            }
            if ["idle", "done"].contains(&before_word.as_str())
                && !word.is_empty()
                && !["idle", "done"].contains(&word.as_str())
            {
                return SubmitActionResult {
                    ok: true,
                    action: "submit".into(),
                    reason: None,
                    exit_code: 0,
                    engine: engine.into(),
                    term: term.into(),
                    submitted: true,
                    turn: None,
                    state: Some(word),
                    queued: false,
                    queued_via: None,
                    uncertain: false,
                    side_effect_possible: false,
                    detail: None,
                    why: None,
                    noise: false,
                    verify: None,
                };
            }
            if before_word == "working"
                && spec.submit.queued_evidence.is_some()
                && word == "working"
            {
                let scr = deps.read_screen(term);
                if scr.error.is_none() {
                    let hit = match_queued_evidence(&scr.text, spec, expect_text);
                    if hit.matched {
                        return SubmitActionResult {
                            ok: true,
                            action: "submit".into(),
                            reason: None,
                            exit_code: 0,
                            engine: engine.into(),
                            term: term.into(),
                            submitted: true,
                            turn: None,
                            state: Some("working".into()),
                            queued: true,
                            queued_via: hit.via,
                            uncertain: false,
                            side_effect_possible: false,
                            detail: None,
                            why: None,
                            noise: false,
                            verify: None,
                        };
                    }
                }
            }
        }
        if deps.now_ms() >= deadline {
            break;
        }
    }
    let mut r = fail("submit_timeout", 4);
    r.uncertain = true;
    r.side_effect_possible = true;
    r
}
