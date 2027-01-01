//! Screen/transcript matching, footer parsing, turn correlation, title extraction,
//! and short/first-exchange matching for Codex sessions.
//!
//! Port of `ovis/server/codex.ts` lines 1036–2258 & 2458–2746.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use indexmap::IndexMap;
use js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end, js_trim_start};
use ovis_codex_rollout_parser::{
    ConversationPart, ConversationTurn, TurnRole, codex_output_text, last_finished_answer,
    parse_codex_transcript, turn_under_way, without_memory_citations,
};
use ovis_skills_scanner::unicode_nfkc::nfkc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::markdown::{MarkdownBlock, codex_shown_text, parse_markdown};

/// Candidate rollout text paired with its canonical path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub path: String,
    pub text: String,
}

/// Candidate for [`match_short_codex_answers`], optionally marked `cut` if truncated/paginated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortCandidate {
    pub path: String,
    pub text: String,
    #[serde(default)]
    pub cut: bool,
}

/// Candidate for [`match_codex_first_exchange`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FirstExchangeCandidate {
    pub path: String,
    pub text: String,
    #[serde(default)]
    pub first_user_message: Option<String>,
    #[serde(default)]
    pub created_at_ms: Option<f64>,
}

/// Flattened normalized text and per-record end offsets for [`may_show_words`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Said {
    pub text: String,
    pub ends: Vec<usize>,
}

/// A segmented piece of a Codex terminal screen (`codexScreenParts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenPart {
    pub prompt: bool,
    pub tool: bool,
    pub text: String,
}

/// Parsed completed-turn footer location (`idleTurnFooter`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenFooter {
    pub index: usize,
    pub line: String,
}

/// Completed answer block and its candidate prompt readings above an idle turn footer (`footedAnswer`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FootedAnswer {
    pub text: String,
    pub prompts: Vec<String>,
    pub rows: Vec<String>,
}

/// A single user/assistant exchange extracted from a screen or rollout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexExchange {
    pub user: String,
    pub assistant: String,
}

/// Placeholder for a decoded named HTML entity in [`entity_form`] / [`may_show_words`].
const ENTITY: char = '\u{E000}';
const WORD_CHECKS: usize = 2048;
const WORD_BUDGET: usize = 1 << 23;
const ENTITY_STEPS: isize = 1 << 20;

// ---------------------------------------------------------------------------
// Regex & string normalization helpers
// ---------------------------------------------------------------------------

pub(crate) fn is_uuid(s: &str) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").ok()
    })
    .as_ref()
    .is_some_and(|re| re.is_match(s))
}

fn non_alnum_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^\p{L}\p{N}]").ok())
        .as_ref()
}

fn non_letter_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^\p{L}]").ok()).as_ref()
}

fn is_unicode_alnum(c: char) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let mut buf = [0u8; 4];
    let s = c.encode_utf8(&mut buf);
    RE.get_or_init(|| Regex::new(r"^[\p{L}\p{N}]$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(s))
}

fn is_unicode_letter(c: char) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let mut buf = [0u8; 4];
    let s = c.encode_utf8(&mut buf);
    RE.get_or_init(|| Regex::new(r"^\p{L}$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(s))
}

/// Collapses runs of JS whitespace to a single ASCII space and trims both ends.
#[must_use]
pub fn collapsed(text: &str) -> String {
    let trimmed = js_trim(text);
    let mut out = String::with_capacity(trimmed.len());
    let mut in_ws = false;
    for ch in trimmed.chars() {
        if is_js_whitespace(ch) {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

fn strip_js_ws(text: &str) -> String {
    text.chars().filter(|&c| !is_js_whitespace(c)).collect()
}

fn starts_with_js_ws_or_empty(line: &str) -> bool {
    line.chars().next().is_none_or(is_js_whitespace)
}

/// NFKC-normalizes `text` and keeps only Unicode letters and numbers (`normalizeDisplay`).
#[must_use]
pub fn normalize_display(text: &str) -> String {
    let norm = nfkc(text);
    match non_alnum_re() {
        Some(re) => re.replace_all(&norm, "").into_owned(),
        None => norm.chars().filter(|&c| is_unicode_alnum(c)).collect(),
    }
}

/// NFKC-normalizes `text`, strips leading `\s*›`, and removes all JS whitespace (`promptKey`).
#[must_use]
pub fn prompt_key(text: &str) -> String {
    let norm = nfkc(text);
    let trimmed = js_trim_start(&norm);
    let rest = trimmed.strip_prefix('\u{203a}').unwrap_or(&norm);
    strip_js_ws(rest)
}

/// NFKC-normalizes `text` and strips all JS whitespace (`markedDisplay`).
#[must_use]
pub fn marked_display(text: &str) -> String {
    strip_js_ws(&nfkc(text))
}

/// Lowercased NFKC Unicode letters and digits (`alnum`).
#[must_use]
pub fn alnum(text: &str) -> String {
    let norm = nfkc(text).to_lowercase();
    match non_alnum_re() {
        Some(re) => re.replace_all(&norm, "").into_owned(),
        None => norm.chars().filter(|&c| is_unicode_alnum(c)).collect(),
    }
}

fn without_parens(text: &str) -> String {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = RE.get_or_init(|| Regex::new(r"\([^()]*\)").ok()).as_ref() else {
        return text.to_string();
    };
    let mut out = text.to_string();
    for _ in 0..4 {
        let next = re.replace_all(&out, "");
        if next == out {
            break;
        }
        out = next.into_owned();
    }
    out
}

/// Letters of `text` without parenthesized stretches, named HTML entities, task checkboxes,
/// HTML tags, digits, or case (`bareLetters`).
#[must_use]
pub fn bare_letters(text: &str) -> String {
    static STRIP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let no_parens = without_parens(text);
    let stripped = match STRIP_RE
        .get_or_init(|| {
            Regex::new(
                r"&[A-Za-z][A-Za-z0-9]{1,31};|\[[ xX]\]|</?[A-Za-z][A-Za-z0-9-]*(?:\s[^<>\n]{0,40})?/?>",
            )
            .ok()
        })
        .as_ref()
    {
        Some(re) => re.replace_all(&no_parens, "").into_owned(),
        None => no_parens,
    };
    let lower = nfkc(&stripped).to_lowercase();
    match non_letter_re() {
        Some(re) => re.replace_all(&lower, "").into_owned(),
        None => lower.chars().filter(|&c| is_unicode_letter(c)).collect(),
    }
}

/// Strips code-fence delimiter lines (`withoutFences`).
#[must_use]
pub fn without_fences(text: &str) -> String {
    let mut kept = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    for line in text.split('\n') {
        let trimmed_start = js_trim_start(line);
        let mark_byte = trimmed_start.as_bytes().first().copied();
        let mark_len = match mark_byte {
            Some(b'`') => trimmed_start.bytes().take_while(|&b| b == b'`').count(),
            Some(b'~') => trimmed_start.bytes().take_while(|&b| b == b'~').count(),
            _ => 0,
        };
        if mark_len >= 3 {
            if fence.is_none() {
                fence = mark_byte.map(|b| (b, mark_len));
                continue;
            }
            if let (Some((fb, flen)), Some(mb)) = (fence, mark_byte)
                && mb == fb
                && mark_len >= flen
                && is_js_blank(&trimmed_start[mark_len..])
            {
                fence = None;
                continue;
            }
        }
        kept.push(line);
    }
    kept.join("\n")
}

/// Returns the suffix of `s` containing the last `max_units` UTF-16 code units (JS `slice(-n)`).
fn slice_last_utf16(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    let mut start = s.len();
    for (idx, ch) in s.char_indices().rev() {
        let u = ch.len_utf16();
        if units + u > max_units {
            break;
        }
        units += u;
        start = idx;
    }
    &s[start..]
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

fn distinct_char_count(s: &str) -> usize {
    let set: HashSet<char> = s.chars().collect();
    set.len()
}

// ---------------------------------------------------------------------------
// Screen & footer regexes (matching codex-steering.ts & codex.ts)
// ---------------------------------------------------------------------------

fn model_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\S+(?:[ \t]+\S+){0,3}[ \t]+(?:default|minimal|none|low|medium|high|xhigh|max|ultra)(?:[ \t]+[Ff]ast)?[ \t]*·",
        )
        .ok()
    })
    .as_ref()
}

fn footer_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\S+(?:[ \t]+\S+){0,3}[ \t]+(?:default|minimal|none|low|medium|high|xhigh|max|ultra)(?:[ \t]+[Ff]ast)?[ \t]*·|^(?:\d+% context left\b|⚠\s*\d+\s*warnings?\b|(?:←[^·]*·\s*)?\?\s*for shortcuts\b|[/\\]|[A-Za-z]:\\)",
        )
        .ok()
    })
    .as_ref()
}

fn codex_tool_call_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^\u{2022} (?:Ran|You ran|Called|Explored|Searched|Waited|Running|Calling|Exploring|Searching|Waiting)(?:\s|$)",
        )
        .ok()
    })
    .as_ref()
}

fn codex_turn_footer_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^[ \t]*Worked for <?\d+(?:ms|s|m|h)(?: \d+(?:ms|s|m|h))*(?: \u{2022} (?:[A-Z][a-z]{2} \d{1,2}(?:, \d{4})? at )?(?:(?:1[0-2]|[1-9]):[0-5]\d [AP]M|(?:[01]\d|2[0-3]):[0-5]\d))?[ \t]*\r?$",
        )
        .ok()
    })
    .as_ref()
}

fn limit_notice_compact_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^⚠weeklylimit:(?:100|\d{1,2})%left(?:·resetsat(?:1[0-2]|[1-9]):[0-5]\d[AP]Mon\d{1,2}[A-Z][a-z]{2})?·/status$",
        )
        .ok()
    })
    .as_ref()
}

fn heads_up_notice_compact_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^⚠Headsup,youhavelessthan(?:100|\d{1,2})%ofyourweeklylimitleft\.Run/statusforabreakdown\.$",
        )
        .ok()
    })
    .as_ref()
}

fn background_notice_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*[1-9]\d* background terminals? running · /ps to view · /stop to close\s*$")
            .ok()
    })
    .as_ref()
}

fn status_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^[\u{2022}\u{25e6}] (?:.* \((?:\d+h )?(?:\d+m )?\d+s(?: \u{2022} .* to interrupt)?\)(?: \u{00b7} .*)?|.*\u{2026})$",
        )
        .ok()
    })
    .as_ref()
}

fn model_change_row_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\u{2022} Model changed to [\w.-]+(?: [\w.-]+)?$").ok())
        .as_ref()
}

fn ends_in_turn_footer(text: &str) -> bool {
    let last = js_trim_end(text).split('\n').next_back().unwrap_or("");
    codex_turn_footer_re().is_some_and(|re| re.is_match(last))
}

// ---------------------------------------------------------------------------
// Screen parsing & footer detection
// ---------------------------------------------------------------------------

/// Cuts a Codex screen into prompt, tool, and assistant-text spans (`codexScreenParts`).
#[must_use]
pub fn codex_screen_parts(screen: &str) -> Vec<ScreenPart> {
    static FOLDED_TOOL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let folded_re = FOLDED_TOOL_RE
        .get_or_init(|| Regex::new(r"^ {4,}[\u{25b8}\u{25be}\u{2315}] \S").ok())
        .as_ref();

    let mut parts: Vec<ScreenPart> = Vec::new();
    for line in screen.split('\n') {
        let trimmed_start = js_trim_start(line);
        let is_prompt = line.starts_with('\u{203a}')
            || line.starts_with('\u{00bb}')
            || trimmed_start.strip_prefix('\u{21b3}').is_some_and(|rest| {
                rest.is_empty() || rest.chars().next().is_some_and(is_js_whitespace)
            });
        let has_leading_ws = line.chars().next().is_some_and(is_js_whitespace);
        let is_tool = !is_prompt
            && ((has_leading_ws
                && trimmed_start.strip_prefix('\u{2514}').is_some_and(|rest| {
                    rest.is_empty() || rest.chars().next().is_some_and(is_js_whitespace)
                }))
                || folded_re.is_some_and(|re| re.is_match(line))
                || codex_tool_call_re().is_some_and(|re| re.is_match(line)));

        if is_prompt || is_tool {
            parts.push(ScreenPart {
                prompt: is_prompt,
                tool: is_tool,
                text: line.to_string(),
            });
        } else if let Some(last) = parts.last_mut()
            && (last.prompt || last.tool)
            && starts_with_js_ws_or_empty(line)
        {
            last.text.push('\n');
            last.text.push_str(line);
        } else if let Some(last) = parts.last_mut()
            && !last.prompt
            && !last.tool
        {
            last.text.push('\n');
            last.text.push_str(line);
        } else {
            parts.push(ScreenPart {
                prompt: false,
                tool: false,
                text: line.to_string(),
            });
        }
    }
    parts
}

/// Extracts only assistant answer blocks since the last Codex header (`shownAnswers`).
#[must_use]
pub fn shown_answers(screen: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut answer = false;
    for line in screen.split('\n') {
        if line.contains("OpenAI Codex (v") {
            kept.clear();
            answer = false;
        } else if line.chars().next().is_some_and(|c| !is_js_whitespace(c)) {
            let row = js_trim_end(line);
            answer = line.starts_with('\u{2022}')
                && !status_row_re().is_some_and(|re| re.is_match(row))
                && !model_change_row_re().is_some_and(|re| re.is_match(row))
                && !codex_tool_call_re().is_some_and(|re| re.is_match(line));
        } else if line.chars().next().is_some_and(is_js_whitespace) {
            let rest = js_trim_start(line);
            let stops_answer = rest.starts_with("answer: ")
                || rest.starts_with("note: ")
                || rest
                    .strip_prefix('\u{2514}')
                    .or_else(|| rest.strip_prefix('\u{21b3}'))
                    .is_some_and(|after| {
                        after.is_empty() || after.chars().next().is_some_and(is_js_whitespace)
                    });
            if stops_answer {
                answer = false;
            }
        }
        if answer {
            kept.push(line);
        }
    }
    kept.join("\n")
}

/// Strips hook rows and post-composer hint rows (`footedView`).
#[must_use]
pub fn footed_view(screen: &str) -> String {
    let lines: Vec<&str> = screen.split('\n').collect();
    let mut composer: Option<usize> = None;
    for (at, line) in lines.iter().enumerate().rev() {
        if line.starts_with('\u{203a}') || line.starts_with('\u{00bb}') {
            composer = Some(at);
            break;
        }
    }
    let mut kept = Vec::with_capacity(lines.len());
    let mut at = 0usize;
    while at < lines.len() {
        let line = lines[at];
        if composer.is_some_and(|c| at > c) && is_hint_row(line) {
            at += 1;
            continue;
        }
        if !is_hook_row(line) {
            kept.push(line);
            at += 1;
            continue;
        }
        while at + 1 < lines.len() && !is_js_blank(lines[at + 1]) {
            at += 1;
        }
        if at + 1 < lines.len() {
            at += 1;
        }
        at += 1;
    }
    kept.join("\n")
}

fn is_hook_row(line: &str) -> bool {
    js_trim_start(line).starts_with("\u{21b3} Hook \u{00b7} ")
}

fn is_hint_row(line: &str) -> bool {
    let t = js_trim_start(line);
    if t.starts_with('\u{2190}') {
        return true;
    }
    if let Some(rest) = t.strip_prefix('?') {
        let mut chars = rest.chars();
        if chars.next().is_some_and(is_js_whitespace) {
            let after = js_trim_start(rest);
            if let Some(after_for) = after.strip_prefix("for") {
                return after_for
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
            }
        }
    }
    false
}

fn notice_start(rows: &[(String, usize)], end: usize, kind: &str) -> usize {
    let low = end.saturating_sub(4);
    for start in (low..=end).rev() {
        let joined: String = rows[start..=end]
            .iter()
            .map(|(line, _)| js_trim(line))
            .collect::<String>()
            .chars()
            .filter(|&c| !is_js_whitespace(c))
            .collect();
        let matched = if kind == "limit" {
            limit_notice_compact_re().is_some_and(|re| re.is_match(&joined))
        } else {
            heads_up_notice_compact_re().is_some_and(|re| re.is_match(&joined))
        };
        if matched {
            return start;
        }
    }
    end + 1
}

/// Finds the line index of Codex's idle completed-turn footer (`idleTurnFooter`).
#[must_use]
pub fn idle_turn_footer(lines: &[&str]) -> Option<usize> {
    let rows: Vec<(String, usize)> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| !is_js_blank(line))
        .map(|(at, line)| ((*line).to_string(), at))
        .collect();
    let composer = rows
        .iter()
        .rposition(|(line, _)| line.starts_with('\u{203a}') || line.starts_with('\u{00bb}'))?;
    let composer_trimmed = js_trim(&rows[composer].0);
    if !is_empty_composer(composer_trimmed) {
        return None;
    }
    let at = rows[composer].1;
    let bordered = if at > 0 && at + 1 < lines.len() {
        let top = js_trim_end(lines[at - 1]);
        !top.is_empty() && top.chars().all(|c| c == '\u{2500}') && js_trim_end(lines[at + 1]) == top
    } else {
        false
    };
    let status_start = composer + if bordered { 2 } else { 1 };
    let mut status: Vec<(String, usize)> = Vec::new();
    for (line, row_at) in rows.get(status_start..).unwrap_or(&[]) {
        let indent = |s: &str| s.len() - js_trim_start(s).len();
        let merged = if let Some(last) = status.last_mut()
            && *row_at == last.1 + 1
            && model_row_re().is_some_and(|re| re.is_match(js_trim(&last.0)))
            && !footer_re().is_some_and(|re| re.is_match(js_trim(line)))
            && indent(line) > 0
            && indent(line) == indent(&last.0)
        {
            last.0.push(' ');
            last.0.push_str(js_trim(line));
            last.1 = *row_at;
            true
        } else {
            false
        };
        if !merged {
            status.push((line.clone(), *row_at));
        }
    }
    if status.is_empty()
        || status.len() > 4
        || !status
            .iter()
            .all(|(line, _)| footer_re().is_some_and(|re| re.is_match(js_trim(line))))
    {
        return None;
    }
    let sub = if bordered { 2 } else { 1 };
    let mut before: isize = composer as isize - sub as isize;
    let mut notices: HashSet<&str> = HashSet::new();
    for _ in 0..3 {
        if before < 0 {
            break;
        }
        let b = before as usize;
        let mut removed = false;
        for kind in ["limit", "heads-up"] {
            let start = if notices.contains(kind) {
                b + 1
            } else {
                notice_start(&rows, b, kind)
            };
            if start <= b {
                notices.insert(kind);
                before = start as isize - 1;
                removed = true;
                break;
            }
        }
        if removed {
            continue;
        }
        if !notices.contains("background")
            && background_notice_re().is_some_and(|re| re.is_match(&rows[b].0))
        {
            notices.insert("background");
            before -= 1;
            continue;
        }
        break;
    }
    if before < 0 {
        return None;
    }
    let (footer_line, index) = rows.get(before as usize)?;
    if !codex_turn_footer_re().is_some_and(|re| re.is_match(footer_line)) {
        return None;
    }
    if *index < 2 || !is_js_blank(lines[*index - 1]) || is_js_blank(lines[*index - 2]) {
        return None;
    }
    Some(*index)
}

fn is_empty_composer(trimmed: &str) -> bool {
    let Some(rest) = trimmed
        .strip_prefix('\u{203a}')
        .or_else(|| trimmed.strip_prefix('\u{00bb}'))
    else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    rest.chars().next().is_some_and(is_js_whitespace)
        && js_trim_start(rest) == "Ask Codex to do anything"
}

/// Extracts the completed answer block and its prompt readings above an idle turn footer (`footedAnswer`).
#[must_use]
pub fn footed_answer(screen: &str) -> Option<FootedAnswer> {
    let lines: Vec<&str> = screen
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let index = idle_turn_footer(&lines)?;
    let mut start = index - 2;
    while start > 0 && starts_with_js_ws_or_empty(lines[start]) {
        start -= 1;
    }
    if !lines[start].starts_with("\u{2022} ") {
        return None;
    }
    let mut prompt: isize = start as isize - 1;
    while prompt >= 0 && !lines[prompt as usize].starts_with('\u{203a}') {
        prompt -= 1;
    }
    if prompt < 0 {
        return None;
    }
    let prompt_idx = prompt as usize;
    let mut end = prompt_idx + 1;
    while end < start && starts_with_js_ws_or_empty(lines[end]) {
        end += 1;
    }
    let mut rows: Vec<String> = lines[prompt_idx..end]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if let Some(first) = rows.first_mut() {
        *first = first.strip_prefix('\u{203a}').unwrap_or(first).to_string();
    }
    let mut prompts = Vec::new();
    for (at, row) in rows.iter().enumerate() {
        if is_js_blank(row) {
            continue;
        }
        let reading = collapsed(&rows[..=at].join("\n"));
        if !alnum(&reading).is_empty() {
            prompts.push(reading);
        }
    }
    let joined = lines[start..index - 1].join("\n");
    let body = joined.strip_prefix("\u{2022} ").unwrap_or(&joined);
    Some(FootedAnswer {
        text: js_trim(body).to_string(),
        prompts,
        rows,
    })
}

// ---------------------------------------------------------------------------
// Link cutting, entity/markup forms, and word matching
// ---------------------------------------------------------------------------

struct LinkPiece<'a> {
    text: &'a str,
    target: &'a str,
}

fn cut_at_link_targets(text: &str) -> Vec<LinkPiece<'_>> {
    let mut pieces = Vec::new();
    let mut start = 0usize;
    let mut search = 0usize;
    let bytes = text.as_bytes();

    while let Some(rel) = text[search..].find("](") {
        let at = search + rel;
        let mut end = at + 2;
        let preview = &text[end..text.len().min(end + 4)];
        let local = is_local_link_prefix(preview);

        if bytes.get(end) == Some(&b'<') {
            while end < bytes.len()
                && bytes[end] != b'>'
                && bytes[end] != b'\r'
                && bytes[end] != b'\n'
            {
                end += 1;
            }
            if bytes.get(end) != Some(&b'>') {
                search = end;
                continue;
            }
            end += 1;
        } else {
            while end < bytes.len()
                && bytes[end] != b')'
                && bytes[end] != b'\r'
                && bytes[end] != b'\n'
            {
                let ch = text[end..].chars().next().unwrap_or('\0');
                if !local && is_js_whitespace(ch) {
                    break;
                }
                end += ch.len_utf8();
            }
        }
        if bytes.get(end) != Some(&b')') {
            search = end;
            continue;
        }
        pieces.push(LinkPiece {
            text: &text[start..at],
            target: &text[at + 2..end],
        });
        start = end + 1;
        search = start;
    }
    pieces.push(LinkPiece {
        text: &text[start..],
        target: "",
    });
    pieces
}

fn is_local_link_prefix(s: &str) -> bool {
    let rest = s.strip_prefix('<').unwrap_or(s);
    if rest.starts_with('/') {
        return true;
    }
    let bytes = rest.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Splits `text` at markdown link targets and normalizes each piece (`saidText`).
#[must_use]
pub fn said_text(text: &str) -> Vec<String> {
    cut_at_link_targets(text)
        .into_iter()
        .map(|p| normalize_display(p.text))
        .collect()
}

fn entity_form(text: &str) -> String {
    static ENTITY_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = ENTITY_RE
        .get_or_init(|| Regex::new(r"&[A-Za-z][A-Za-z0-9]{1,31};").ok())
        .as_ref()
    else {
        return String::new();
    };
    let pieces: Vec<&str> = re.split(text).collect();
    if pieces.len() <= 1 {
        return String::new();
    }
    let sep = ENTITY.to_string();
    pieces
        .into_iter()
        .map(normalize_display)
        .collect::<Vec<_>>()
        .join(&sep)
}

fn sign_entity_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"&(?:amp|lt|gt|quot|apos|nbsp|ensp|emsp|thinsp|middot|bull|hellip|mdash|ndash|lsquo|rsquo|ldquo|rdquo|laquo|raquo|larr|rarr|uarr|darr|harr|times|divide|plusmn|deg|sect|para|copy|reg|cent|pound|euro|yen|shy|zwj|zwnj);",
        )
        .ok()
    })
    .as_ref()
}

fn decoded(text: &str) -> String {
    static NUM_ENTITY_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static PCT_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let step1 = match NUM_ENTITY_RE
        .get_or_init(|| Regex::new(r"&#(\d{1,7});|&#[xX]([0-9A-Fa-f]{1,6});").ok())
        .as_ref()
    {
        Some(re) => re
            .replace_all(text, |caps: &regex::Captures<'_>| {
                let code = if let Some(dec) = caps.get(1) {
                    dec.as_str().parse::<u32>().ok()
                } else if let Some(hex) = caps.get(2) {
                    u32::from_str_radix(hex.as_str(), 16).ok()
                } else {
                    None
                };
                if let Some(c) = code
                    .filter(|&c| c > 0 && c <= 0x10_ffff)
                    .and_then(char::from_u32)
                {
                    c.to_string()
                } else {
                    caps.get(0)
                        .map_or_else(String::new, |m| m.as_str().to_string())
                }
            })
            .into_owned(),
        None => text.to_string(),
    };

    match PCT_RE
        .get_or_init(|| Regex::new(r"(?:%[0-9A-Fa-f]{2})+").ok())
        .as_ref()
    {
        Some(re) => re
            .replace_all(&step1, |caps: &regex::Captures<'_>| {
                let raw = caps.get(0).map_or("", |m| m.as_str());
                percent_decode_strict(raw).unwrap_or_else(|| raw.to_string())
            })
            .into_owned(),
        None => step1,
    }
}

fn percent_decode_strict(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 3);
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] != b'%' {
            return None;
        }
        let hi = (bytes[i + 1] as char).to_digit(16)?;
        let lo = (bytes[i + 2] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        i += 3;
    }
    String::from_utf8(out).ok()
}

fn shown_markup(text: &str) -> String {
    static DEF_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static REF_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LOC_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let s1 = match DEF_RE
        .get_or_init(|| Regex::new(r"(?m)^ {0,3}\[[^\]\n]+\]:[^\n]*$").ok())
        .as_ref()
    {
        Some(re) => re.replace_all(text, "").into_owned(),
        None => text.to_string(),
    };
    let s2 = match REF_RE
        .get_or_init(|| Regex::new(r"\]\[[^\]\n]*\]").ok())
        .as_ref()
    {
        Some(re) => re.replace_all(&s1, "]").into_owned(),
        None => s1,
    };
    match LOC_RE
        .get_or_init(|| Regex::new(r"#L(\d+)(?:C(\d+))?(?:-L(\d+)(?:C(\d+))?)?").ok())
        .as_ref()
    {
        Some(re) => re
            .replace_all(&s2, |caps: &regex::Captures<'_>| {
                let mut nums = Vec::new();
                for idx in 1..=4 {
                    if let Some(m) = caps.get(idx) {
                        nums.push(m.as_str());
                    }
                }
                format!(":{}", nums.join(":"))
            })
            .into_owned(),
        None => s2,
    }
}

fn shown_forms(text: &str) -> Vec<String> {
    let mut forms = vec![text.to_string()];
    let mut add = |form: String| {
        if form != text && !forms.contains(&form) {
            forms.push(form);
        }
    };
    if text.contains("&#") || text.contains('%') {
        add(decoded(text));
    }
    if text.contains("][") || text.contains("]:") || text.contains("#L") {
        add(shown_markup(text));
    }
    if text.contains("<oai-mem-citation>") {
        add(without_memory_citations(text));
    }
    forms
}

fn unescaped_json_string(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut chars = json.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(next) = chars.next() else {
            out.push('\\');
            break;
        };
        if next == 'u' {
            let mut hex = String::with_capacity(4);
            let mut clone = chars.clone();
            let mut ok = true;
            for _ in 0..4 {
                if let Some(h) = clone.next()
                    && h.is_ascii_hexdigit()
                {
                    hex.push(h);
                } else {
                    ok = false;
                    break;
                }
            }
            if ok && let Ok(code) = u32::from_str_radix(&hex, 16) {
                for _ in 0..4 {
                    chars.next();
                }
                if let Some(c) = char::from_u32(code) {
                    out.push(c);
                }
                continue;
            }
            out.push('u');
        } else {
            match next {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' | 'b' | 'f' => out.push(' '),
                other => out.push(other),
            }
        }
    }
    out
}

fn strings_in(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                strings_in(item, out);
            }
        }
        Value::Object(map) => {
            for val in map.values() {
                strings_in(val, out);
            }
        }
        _ => {}
    }
}

fn deep_strings(value: &Value, out: &mut Vec<String>) {
    let mut raw = Vec::new();
    strings_in(value, &mut raw);
    for s in raw {
        let trimmed = js_trim_start(&s);
        let looks_json = trimmed.starts_with('[') || trimmed.starts_with('{');
        out.push(s.clone());
        if looks_json && let Ok(parsed) = serde_json::from_str::<Value>(&s) {
            deep_strings(&parsed, out);
        }
    }
}

/// Flattens all deep JSON strings in a rollout tail via [`said_text`] (`tailSaid`).
#[must_use]
pub fn tail_said(text: &str) -> String {
    let mut out = String::new();
    for line in text.split('\n') {
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            let mut strs = Vec::new();
            deep_strings(&val, &mut strs);
            for s in strs {
                for piece in said_text(&s) {
                    out.push_str(&piece);
                }
            }
        }
    }
    out
}

fn holds_stretch(said: &str, shown: &str) -> bool {
    let chars: Vec<char> = shown.chars().collect();
    if chars.len() <= 48 {
        return !shown.is_empty() && said.contains(shown);
    }
    let mut at = 0usize;
    while at + 48 <= chars.len() {
        let sub: String = chars[at..at + 48].iter().collect();
        if said.contains(&sub) {
            return true;
        }
        at += 16;
    }
    let tail: String = chars[chars.len() - 48..].iter().collect();
    said.contains(&tail)
}

fn said_anywhere(rollout: &str, letters: &str, bare: &str, words: Option<&[String]>) -> bool {
    let mut said = String::new();
    let mut ends: Vec<usize> = Vec::new();
    let mut stripped = String::new();

    fn weigh(said: &mut String, stripped: &mut String, text: &str) {
        for form in shown_forms(text) {
            let pieces = said_text(&form);
            for p in &pieces {
                said.push_str(p);
            }
            if pieces.len() > 1 {
                said.push_str(&normalize_display(&form));
            }
            if form.contains('&') {
                let replaced = match sign_entity_re() {
                    Some(re) => re.replace_all(&form, " ").into_owned(),
                    None => form.clone(),
                };
                said.push_str(&entity_form(&replaced));
            }
            let unfenced = if form.contains("```") || form.contains("~~~") {
                without_fences(&form)
            } else {
                form
            };
            stripped.push_str(&bare_letters(&unfenced));
        }
    }

    for line in rollout.split('\n') {
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            let mut strs = Vec::new();
            deep_strings(&val, &mut strs);
            for s in strs {
                weigh(&mut said, &mut stripped, &s);
            }
        } else if !is_js_blank(line) {
            let once = unescaped_json_string(line);
            let twice = unescaped_json_string(&once);
            let mut uniq: Vec<&str> = vec![line];
            if !uniq.contains(&once.as_str()) {
                uniq.push(&once);
            }
            if !uniq.contains(&twice.as_str()) {
                uniq.push(&twice);
            }
            for s in uniq {
                weigh(&mut said, &mut stripped, s);
            }
        }
        if said.len() > ends.last().copied().unwrap_or(0) {
            ends.push(said.len());
        }
    }

    holds_stretch(&said, letters)
        || holds_stretch(&stripped, bare)
        || words.is_some_and(|w| may_show_words(w, &Said { text: said, ends }))
}

/// Checks whether any single record in `said` could have rendered all `words` (`mayShowWords`).
#[must_use]
pub fn may_show_words(words: &[String], said: &Said) -> bool {
    let Some(&last) = said.ends.last() else {
        return false;
    };
    if words.is_empty() || last == 0 || last > said.text.len() {
        return false;
    }
    let text = &said.text;
    let mut longest: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for w in words {
        if seen.insert(w.as_str()) {
            longest.push(w.as_str());
        }
    }
    longest.sort_by_key(|b| std::cmp::Reverse(b.chars().count()));

    let entity_str = ENTITY.to_string();
    let entities = text[..last].contains(ENTITY);
    let mut rarest: Option<&str> = longest.first().copied();
    let mut fewest = usize::MAX;

    for &word in longest.iter().take(3) {
        let mut count = 0usize;
        let mut search = 0usize;
        while search < last && count <= WORD_CHECKS {
            let Some(rel) = text[search..last].find(word) else {
                break;
            };
            count += 1;
            let hit = search + rel;
            let step = text[hit..].chars().next().map_or(1, char::len_utf8);
            search = hit + step;
        }
        if count == 0 {
            if !entities {
                return false;
            }
            rarest = None;
            break;
        }
        if count < fewest {
            fewest = count;
            rarest = Some(word);
        }
    }
    if rarest.is_some() && fewest > WORD_CHECKS {
        return true;
    }

    let mut weighed_records: HashSet<usize> = HashSet::new();
    let mut weighed = 0usize;
    let mut steps = ENTITY_STEPS;

    let needles: [Option<&str>; 2] = [rarest, entities.then_some(entity_str.as_str())];
    for needle in needles.into_iter().flatten() {
        let mut search = 0usize;
        while search < last {
            let Some(rel) = text[search..last].find(needle) else {
                break;
            };
            let at = search + rel;
            let mut record = 0usize;
            let mut high = said.ends.len() - 1;
            while record < high {
                let middle = (record + high) >> 1;
                if said.ends[middle] > at {
                    high = middle;
                } else {
                    record = middle + 1;
                }
            }
            let rec_end = said.ends[record].min(last);
            search = rec_end;
            if !weighed_records.insert(record) {
                continue;
            }
            let rec_start = if record > 0 { said.ends[record - 1] } else { 0 };
            let slice = &text[rec_start..rec_end];
            weighed += slice.chars().count();
            if weighed_records.len() > WORD_CHECKS || weighed > WORD_BUDGET {
                return true;
            }
            if longest.iter().all(|&word| {
                slice.contains(word)
                    || (slice.contains(ENTITY) && through_entities(slice, word, &mut steps))
            }) {
                return true;
            }
        }
    }
    false
}

fn through_entities(text: &str, word: &str, steps: &mut isize) -> bool {
    let tchars: Vec<char> = text.chars().collect();
    let wchars: Vec<char> = word.chars().collect();
    let wlen = wchars.len();
    for entity in 0..tchars.len() {
        if tchars[entity] != ENTITY {
            continue;
        }
        let start_min = entity.saturating_sub(wlen);
        for start in start_min..=entity {
            let mut reached: HashSet<usize> = HashSet::new();
            reached.insert(0);
            let limit = (start + 4 * wlen + 1).min(tchars.len());
            for &tc in &tchars[start..limit] {
                if reached.is_empty() {
                    break;
                }
                *steps -= 1;
                if *steps < 0 {
                    return true;
                }
                let mut next = HashSet::new();
                for &done in &reached {
                    if tc == ENTITY {
                        for more in 0..=3 {
                            if done + more <= wlen {
                                next.insert(done + more);
                            }
                        }
                    } else if done < wlen && wchars[done] == tc {
                        next.insert(done + 1);
                    }
                }
                if next.contains(&wlen) {
                    return true;
                }
                reached = next;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Completed rows / markdown answer matching
// ---------------------------------------------------------------------------

/// Checks whether soft-wrapped `screen` rows match whitespace-collapsed `answer` (`completedRowsMatch`).
#[must_use]
pub fn completed_rows_match(answer: &str, screen: &str) -> bool {
    let expected = collapsed(answer);
    let mut offsets: HashSet<usize> = HashSet::new();
    offsets.insert(0);
    for raw_row in screen.split('\n') {
        let row = collapsed(raw_row);
        if row.is_empty() {
            continue;
        }
        let mut next = HashSet::new();
        for &at in &offsets {
            let starts: [Option<usize>; 2] = if at > 0 && expected.as_bytes().get(at) == Some(&b' ')
            {
                [Some(at), Some(at + 1)]
            } else {
                [Some(at), None]
            };
            for start in starts.into_iter().flatten() {
                if expected[start..].starts_with(&row) {
                    next.insert(start + row.len());
                }
            }
        }
        if next.is_empty() {
            return false;
        }
        offsets = next;
    }
    offsets.contains(&expected.len())
}

/// Checks whether a Markdown `answer` renders to `screen` (`completedAnswerMatches`).
#[must_use]
pub fn completed_answer_matches(
    answer: &str,
    screen: &str,
    document_labels: Option<&HashSet<String>>,
) -> bool {
    if completed_rows_match(answer, screen) {
        return true;
    }
    let mut words = Vec::new();
    let mut table = false;
    for block in parse_markdown(answer) {
        match block {
            MarkdownBlock::Paragraph { lines } => {
                for line in lines {
                    let Some(text) = codex_shown_text(&line, document_labels) else {
                        return false;
                    };
                    words.push(text);
                }
            }
            MarkdownBlock::Table { header, rows } => {
                table = true;
                for row in std::iter::once(header).chain(rows) {
                    let mut cells = Vec::with_capacity(row.len());
                    for cell in row {
                        let Some(text) = codex_shown_text(&cell, document_labels) else {
                            return false;
                        };
                        cells.push(text);
                    }
                    words.push(cells.join(" "));
                }
            }
            MarkdownBlock::List {
                ordered: true,
                start,
                items,
            } => {
                let base = start.unwrap_or(1);
                for (index, item) in items.into_iter().enumerate() {
                    if item.checked.is_some() || !item.blocks.is_empty() {
                        return false;
                    }
                    let Some(text) = codex_shown_text(&item.content, document_labels) else {
                        return false;
                    };
                    words.push(format!("{}. {text}", base + index as u64));
                }
            }
            _ => return false,
        }
    }
    let shown = if table {
        screen
            .split('\n')
            .filter(|line| {
                line.is_empty()
                    || !line
                        .chars()
                        .all(|c| matches!(c, ' ' | '\t' | '\u{2500}' | '\u{2501}'))
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        screen.to_string()
    };
    completed_rows_match(&words.join(" "), &shown)
}

/// Checks whether a finished-turn `answer` matches `screen`, including Codex 0.174 document-label
/// hiding for absolute `.md`/`.markdown` links (`footedAnswerMatches`).
#[must_use]
pub fn footed_answer_matches(answer: &str, screen: &str) -> bool {
    static DOC_PATH_RE: OnceLock<Option<Regex>> = OnceLock::new();

    if completed_answer_matches(answer, screen, None) {
        return true;
    }
    let doc_re = DOC_PATH_RE
        .get_or_init(|| {
            Regex::new(r"(?i)^(?:/[^/]|[A-Za-z]:[\\/])[^?#\x00-\x1f\x7f]*\.(?:md|markdown)$").ok()
        })
        .as_ref();
    let labels: HashSet<String> = cut_at_link_targets(answer)
        .into_iter()
        .filter(|p| !p.target.is_empty())
        .map(|p| {
            p.target
                .strip_prefix('<')
                .and_then(|s| s.strip_suffix('>'))
                .unwrap_or(p.target)
                .to_string()
        })
        .filter(|path| path.len() <= 4096 && doc_re.is_some_and(|re| re.is_match(path)))
        .collect();
    !labels.is_empty() && completed_answer_matches(answer, screen, Some(&labels))
}

// ---------------------------------------------------------------------------
// Rollout fact extraction helpers
// ---------------------------------------------------------------------------

fn spoken_text(part: &ConversationPart) -> Option<&str> {
    match part {
        ConversationPart::Text { text, failed, .. } if *failed != Some(true) => Some(text.as_str()),
        _ => None,
    }
}

fn answers_of(turns: &[ConversationTurn]) -> Vec<String> {
    turns
        .iter()
        .filter(|t| t.role == TurnRole::Assistant)
        .flat_map(|t| t.parts.iter())
        .filter_map(spoken_text)
        .map(ToString::to_string)
        .collect()
}

fn finished_answer_texts(rollout: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in rollout.split('\n') {
        if !line.contains("\"task_complete\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(payload) = val.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if payload.get("type").and_then(Value::as_str) == Some("task_complete")
            && let Some(msg) = payload.get("last_agent_message").and_then(Value::as_str)
        {
            out.push(msg.to_string());
        }
    }
    out
}

fn asked_prompts(rollout: &str) -> Vec<String> {
    let mut asked: IndexMap<String, String> = IndexMap::new();
    for line in rollout.split('\n') {
        if !line.contains("\"item_completed\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(payload) = val.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if payload.get("type").and_then(Value::as_str) != Some("item_completed") {
            continue;
        }
        let Some(turn) = payload.get("turn_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(item) = payload.get("item").and_then(Value::as_object) else {
            continue;
        };
        if item.get("type").and_then(Value::as_str) != Some("UserMessage") {
            continue;
        }
        let Some(content) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        let chunk: String = content
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect();
        asked.entry(turn.to_string()).or_default().push_str(&chunk);
    }
    asked.into_values().collect()
}

fn ends_on_unfinished_answer(rollout: &str) -> bool {
    let mut open = false;
    for line in rollout.split('\n') {
        if !line.contains("\"assistant\"")
            && !line.contains("\"agent_message\"")
            && !line.contains("\"task_complete\"")
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let entry_type = val.get("type").and_then(Value::as_str);
        let Some(payload) = val.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let ptype = payload.get("type").and_then(Value::as_str);
        if ptype == Some("task_complete") {
            open = false;
        } else if (entry_type == Some("event_msg") && ptype == Some("agent_message"))
            || (entry_type == Some("response_item")
                && ptype == Some("message")
                && payload.get("role").and_then(Value::as_str) == Some("assistant")
                && payload.get("channel").and_then(Value::as_str) != Some("analysis"))
        {
            open = true;
        }
    }
    open
}

struct LastFinishedTurn {
    asked: Option<String>,
    answer: String,
}

fn last_finished_turn(rollout: &str) -> Option<LastFinishedTurn> {
    let mut asked: HashMap<String, String> = HashMap::new();
    let mut last: Option<LastFinishedTurn> = None;
    for line in rollout.split('\n') {
        if !line.contains("\"item_completed\"") && !line.contains("\"task_complete\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(payload) = val.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let Some(turn) = payload.get("turn_id").and_then(Value::as_str) else {
            continue;
        };
        let ptype = payload.get("type").and_then(Value::as_str);
        if ptype == Some("item_completed")
            && let Some(item) = payload.get("item").and_then(Value::as_object)
            && item.get("type").and_then(Value::as_str) == Some("UserMessage")
            && let Some(content) = item.get("content").and_then(Value::as_array)
        {
            let chunk: String = content
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect();
            asked.entry(turn.to_string()).or_default().push_str(&chunk);
        } else if ptype == Some("task_complete") {
            last = payload
                .get("last_agent_message")
                .and_then(Value::as_str)
                .map(|answer| LastFinishedTurn {
                    asked: asked.get(turn).cloned(),
                    answer: answer.to_string(),
                });
        }
    }
    last
}

struct Told {
    any: bool,
    footer_ended: bool,
    users: Vec<String>,
    last_answer: Option<String>,
}

fn told_of_turns(turns: &[ConversationTurn]) -> Told {
    let answers = answers_of(turns);
    let footer_ended = answers.iter().any(|a| ends_in_turn_footer(a));
    let users = turns
        .iter()
        .filter(|t| t.role == TurnRole::User)
        .map(|t| {
            let joined = t
                .parts
                .iter()
                .filter_map(|p| match p {
                    ConversationPart::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            alnum(&joined)
        })
        .collect();
    let last_answer = answers.last().cloned();
    Told {
        any: !turns.is_empty(),
        footer_ended,
        users,
        last_answer,
    }
}

fn turnless(candidate: &Candidate) -> bool {
    let turns = parse_codex_transcript(&candidate.text, usize::MAX);
    !told_of_turns(&turns).any
        && asked_prompts(&candidate.text).is_empty()
        && finished_answer_texts(&candidate.text).is_empty()
        && !candidate.text.contains("\"task_complete\"")
        && turn_under_way(&candidate.text) != Some(true)
}

// ---------------------------------------------------------------------------
// Anchor & block helpers
// ---------------------------------------------------------------------------

struct ShownBlock {
    text: String,
    bulleted: bool,
}

fn shown_blocks(text: &str) -> Vec<ShownBlock> {
    let mut blocks: Vec<ShownBlock> = Vec::new();
    let mut open = false;
    for line in text.split('\n') {
        if line.starts_with('\u{2500}') {
            open = false;
        } else if open && starts_with_js_ws_or_empty(line) {
            if let Some(last) = blocks.last_mut() {
                last.text.push('\n');
                last.text.push_str(line);
            }
        } else if !is_js_blank(line) {
            let bulleted = line.starts_with('\u{2022}') || line.starts_with('\u{25e6}');
            let stripped = if let Some(rest) = line
                .strip_prefix('\u{2022}')
                .or_else(|| line.strip_prefix('\u{25e6}'))
            {
                if let Some(first) = rest.chars().next()
                    && is_js_whitespace(first)
                {
                    &rest[first.len_utf8()..]
                } else {
                    rest
                }
            } else {
                line
            };
            blocks.push(ShownBlock {
                text: stripped.to_string(),
                bulleted,
            });
            open = true;
        }
    }
    blocks
}

struct Anchor {
    anchor: String,
    words: Vec<String>,
    whole: Regex,
}

fn words_ending(text: &str, length: usize, letters_only: bool) -> Vec<String> {
    let norm = nfkc(text);
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in norm.chars() {
        let keep = if letters_only {
            is_unicode_letter(ch)
        } else {
            is_unicode_alnum(ch)
        };
        if keep {
            cur.push(ch);
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }

    let mut taken = Vec::new();
    let mut left = length;
    for word in words.into_iter().rev() {
        if left == 0 {
            break;
        }
        let ulen = utf16_len(&word);
        if ulen > left {
            taken.push(slice_last_utf16(&word, left).to_string());
            left = 0;
        } else {
            left -= ulen;
            taken.push(word);
        }
    }
    taken.reverse();
    taken
}

fn answer_anchor(text: &str) -> Option<Anchor> {
    let pieces: Vec<String> = cut_at_link_targets(text)
        .into_iter()
        .map(|p| {
            if p.target.is_empty() {
                p.text.to_string()
            } else if let Some(open) = p.text.rfind('[') {
                format!("{}{}", &p.text[..open], &p.text[open + 1..])
            } else {
                p.text.to_string()
            }
        })
        .collect();

    for piece in pieces.iter().rev() {
        let norm = normalize_display(piece);
        let anchor = slice_last_utf16(&norm, 160).to_string();
        if utf16_len(&anchor) >= 64 && distinct_char_count(&anchor) >= 12 {
            let escaped: Vec<String> = pieces
                .iter()
                .map(|p| regex::escape(&marked_display(p)))
                .collect();
            let pattern = format!("^{}$", escaped.join(r"\(.*\)"));
            let whole = Regex::new(&pattern).ok()?;
            let words = words_ending(piece, utf16_len(&anchor), false);
            return Some(Anchor {
                anchor,
                words,
                whole,
            });
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Footed turn ownership & main transcript matchers
// ---------------------------------------------------------------------------

struct FootedTurn {
    path: String,
    asked: String,
    answer: String,
    readings: Vec<String>,
}

impl FootedTurn {
    fn asked_elsewhere(
        &self,
        candidates: &[Candidate],
        parsed: &[Vec<ConversationTurn>],
        displays: &[String],
        footed_text: &str,
        unread: bool,
    ) -> bool {
        let ends_as_shown = |asked: &str| self.readings.iter().any(|r| asked.ends_with(r.as_str()));
        candidates.iter().enumerate().any(|(idx, candidate)| {
            if candidate.path == self.path {
                return false;
            }
            let last = last_finished_turn(&candidate.text);
            if let Some(ref last) = last
                && last
                    .asked
                    .as_deref()
                    .is_none_or(|a| ends_as_shown(&alnum(a)))
            {
                return true;
            }
            let prompts = asked_prompts(&candidate.text);
            let told = told_of_turns(&parsed[idx]);
            if prompts.is_empty() && told.users.is_empty() {
                return unread
                    || (ends_on_unfinished_answer(&candidate.text)
                        && told.last_answer.as_deref().is_some_and(|answer| {
                            let Some(found) = answer_anchor(answer) else {
                                return true;
                            };
                            displays.iter().any(|d| d.contains(&found.anchor))
                                || footed_answer_matches(answer, footed_text)
                        }));
            }
            if let Some(ref last) = last
                && prompts.last() == last.asked.as_ref()
            {
                return !told.users.is_empty() && ends_as_shown(&told.users.join(""));
            }
            prompts.iter().any(|a| ends_as_shown(&alnum(a)))
                || (0..told.users.len()).any(|at| ends_as_shown(&told.users[..=at].join("")))
        })
    }
}

fn footed_turn_owner<F>(
    footed: &FootedAnswer,
    candidates: &[Candidate],
    parsed: &[Vec<ConversationTurn>],
    footer_owners: Option<&HashSet<String>>,
    fits: F,
) -> Option<FootedTurn>
where
    F: Fn(&str) -> bool,
{
    if candidates.iter().enumerate().any(|(idx, candidate)| {
        told_of_turns(&parsed[idx]).footer_ended
            || finished_answer_texts(&candidate.text)
                .iter()
                .any(|a| ends_in_turn_footer(a))
    }) {
        return None;
    }
    let readings: Vec<String> = footed.prompts.iter().map(|p| alnum(p)).collect();
    if readings.is_empty() {
        return None;
    }
    let ends_as_shown = |asked: &str| readings.iter().any(|r| asked.ends_with(r.as_str()));

    let mut matched_idx: Option<usize> = None;
    for (idx, candidate) in candidates.iter().enumerate() {
        let Some(last) = last_finished_turn(&candidate.text) else {
            continue;
        };
        if fits(&last.answer)
            && last
                .asked
                .as_deref()
                .is_none_or(|a| ends_as_shown(&alnum(a)))
        {
            if matched_idx.is_some() {
                return None;
            }
            matched_idx = Some(idx);
        }
    }
    let owner_idx = matched_idx?;
    let owner = &candidates[owner_idx];
    if let Some(owners) = footer_owners
        && !owners.contains(&owner.path)
    {
        return None;
    }
    let owner_last = last_finished_turn(&owner.text)?;
    let asked = owner_last.asked?;
    Some(FootedTurn {
        path: owner.path.clone(),
        asked,
        answer: owner_last.answer,
        readings,
    })
}

fn asked_as_shown(asked: &str, rows: &[String]) -> bool {
    rows.iter()
        .enumerate()
        .any(|(at, row)| !is_js_blank(row) && completed_rows_match(asked, &rows[..=at].join("\n")))
}

/// Matches the conversation whose last finished answer appears above an idle turn footer
/// when its start scrolled off or contains code fences (`footedTailTranscript`).
#[must_use]
pub fn footed_tail_transcript<W, L>(
    screen: &str,
    candidates: &[Candidate],
    owners: &HashSet<String>,
    whole_read: W,
    leads: L,
) -> Option<String>
where
    W: Fn(&str) -> bool,
    L: Fn() -> Vec<Candidate>,
{
    let header = screen.rfind("OpenAI Codex (v");
    let slice = match header {
        Some(idx) => &screen[idx..],
        None => screen,
    };
    let view = footed_view(slice);
    let lines: Vec<&str> = view
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let footer = idle_turn_footer(&lines)?;
    let mut above: isize = footer as isize - 1;
    while above >= 0 && !codex_turn_footer_re().is_some_and(|re| re.is_match(lines[above as usize]))
    {
        above -= 1;
    }
    let body_start = (above + 1) as usize;
    let body_end = footer - 1;
    let parts = codex_screen_parts(&lines[body_start..body_end].join("\n"));
    let block = parts.last()?;
    if block.prompt || block.tool {
        return None;
    }
    let rows: Vec<&str> = block.text.split('\n').collect();
    let mut start: isize = rows.len() as isize - 1;
    while start >= 0 && starts_with_js_ws_or_empty(rows[start as usize]) {
        start -= 1;
    }
    let whole = start >= 0;
    if whole {
        if !rows[start as usize].starts_with("\u{2022} ") {
            return None;
        }
    } else if header.is_some() || above >= 0 || parts.len() != 1 {
        return None;
    }
    let drawn = if whole {
        let joined = rows[start as usize..].join("\n");
        joined
            .strip_prefix("\u{2022} ")
            .unwrap_or(&joined)
            .to_string()
    } else {
        block.text.clone()
    };
    let shown = marked_display(&drawn);
    let letters = normalize_display(&shown);
    if utf16_len(&letters) < 64 || distinct_char_count(&letters) < 12 {
        return None;
    }
    if candidates.iter().any(|c| {
        finished_answer_texts(&c.text)
            .iter()
            .any(|a| ends_in_turn_footer(a))
    }) {
        return None;
    }
    let fits = |answer: &str| {
        let recorded = marked_display(&without_fences(answer));
        if whole {
            recorded == shown
        } else {
            recorded.ends_with(&shown)
        }
    };
    let found: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| last_finished_answer(&c.text).is_some_and(|a| fits(&a)))
        .collect();
    if found.len() != 1 {
        return None;
    }
    let own = found[0];
    if !owners.contains(&own.path) {
        return None;
    }
    let footed = if whole {
        footed_answer(&lines.join("\n"))
    } else {
        None
    };
    if let Some(ref footed) = footed {
        let parsed: Vec<Vec<ConversationTurn>> = candidates
            .iter()
            .map(|c| parse_codex_transcript(&c.text, usize::MAX))
            .collect();
        let turn = footed_turn_owner(footed, candidates, &parsed, Some(owners), fits)?;
        if turn.path != own.path
            || !asked_as_shown(&turn.asked, &footed.rows)
            || turn.asked_elsewhere(candidates, &parsed, &[], &footed.text, true)
        {
            return None;
        }
    }
    if candidates
        .iter()
        .any(|c| turn_under_way(&c.text).unwrap_or_else(|| !whole_read(&c.path)))
    {
        return None;
    }
    let anchor = slice_last_utf16(&letters, 160);
    let bare_full = bare_letters(&drawn);
    let bare = slice_last_utf16(&bare_full, 160);
    if utf16_len(bare) < 48 {
        return None;
    }
    let words = if footed.is_none() {
        Some(words_ending(
            &without_parens(&drawn),
            utf16_len(anchor),
            true,
        ))
    } else {
        None
    };
    if candidates
        .iter()
        .any(|c| c.path != own.path && said_anywhere(&c.text, anchor, bare, words.as_deref()))
    {
        return None;
    }
    if leads().iter().any(|lead| {
        lead.path != own.path && said_anywhere(&lead.text, anchor, bare, words.as_deref())
    }) {
        return None;
    }
    Some(own.path.clone())
}

/// Matches a short finished answer above an idle turn footer (`footedShortTranscript`).
#[must_use]
pub fn footed_short_transcript<W>(
    screen: &str,
    candidates: &[Candidate],
    owners: &HashSet<String>,
    whole: W,
) -> Option<String>
where
    W: Fn(&str) -> bool,
{
    let start = screen.rfind("OpenAI Codex (v").unwrap_or(0);
    let footed = footed_answer(&footed_view(&screen[start..]))?;
    let shown = alnum(&footed.text);
    if shown.is_empty() || footed.prompts.is_empty() {
        return None;
    }
    let weighed: Vec<Candidate> = candidates
        .iter()
        .filter(|c| !(turnless(c) && whole(&c.path)))
        .cloned()
        .collect();
    let parsed: Vec<Vec<ConversationTurn>> = weighed
        .iter()
        .map(|c| parse_codex_transcript(&c.text, usize::MAX))
        .collect();
    let footed_alnum = alnum(&footed.text);
    let turn = footed_turn_owner(&footed, &weighed, &parsed, Some(owners), |answer| {
        alnum(answer) == footed_alnum
            || (answer.contains("](") && footed_answer_matches(answer, &footed.text))
    })?;
    if answer_anchor(&turn.answer).is_some() {
        return None;
    }
    if !asked_as_shown(&turn.asked, &footed.rows)
        || !completed_rows_match(&turn.answer, &footed.text)
    {
        return None;
    }
    if turn.asked_elsewhere(&weighed, &parsed, &[], &footed.text, true) {
        return None;
    }
    if weighed.iter().any(|c| {
        c.path != turn.path
            && finished_answer_texts(&c.text)
                .iter()
                .any(|a| alnum(a) == shown)
    }) {
        return None;
    }
    Some(turn.path)
}

/// Primary screen-to-rollout matcher (`matchCodexTranscript` in `ovis/server/codex.ts`).
#[must_use]
pub fn match_codex_transcript(
    screen: &str,
    candidates: &[Candidate],
    scrutinized: &HashSet<String>,
    said: &HashMap<String, Said>,
    blocks: bool,
    footer_owners: Option<&HashSet<String>>,
) -> Option<String> {
    let answer_parts: Vec<String> = if blocks {
        split_before_bullet(screen)
    } else {
        let slice = match screen.rfind("OpenAI Codex (v") {
            Some(idx) => &screen[idx..],
            None => screen,
        };
        codex_screen_parts(slice)
            .into_iter()
            .filter(|part| !part.prompt && !part.tool)
            .map(|part| part.text)
            .collect()
    };
    let texts: Vec<String> = if blocks {
        answer_parts.clone()
    } else {
        vec![answer_parts.join("\n")]
    };
    let displays: Vec<String> = texts.iter().map(|t| normalize_display(t)).collect();
    let screen_blocks: Vec<ShownBlock> =
        answer_parts.iter().flat_map(|p| shown_blocks(p)).collect();
    let whole_blocks: Vec<String> = screen_blocks
        .iter()
        .map(|b| marked_display(&b.text))
        .collect();
    let rendered_blocks: Vec<(&str, String)> = screen_blocks
        .iter()
        .filter(|b| b.bulleted)
        .map(|b| (b.text.as_str(), normalize_display(&b.text)))
        .collect();
    let parsed: Vec<Vec<ConversationTurn>> = candidates
        .iter()
        .map(|c| parse_codex_transcript(&c.text, usize::MAX))
        .collect();
    let footed = if blocks {
        None
    } else {
        let start = screen.rfind("OpenAI Codex (v").unwrap_or(0);
        footed_answer(&screen[start..])
    };
    let turn = footed.as_ref().and_then(|f| {
        let footed_alnum = alnum(&f.text);
        footed_turn_owner(f, candidates, &parsed, footer_owners, |answer| {
            alnum(answer) == footed_alnum
                || (answer.contains("](") && footed_answer_matches(answer, &f.text))
        })
    });
    let footed_owner: Option<String> = match (&footed, &turn) {
        (Some(f), Some(t))
            if f.prompts.contains(&collapsed(&t.asked))
                && !t.asked_elsewhere(candidates, &parsed, &displays, &f.text, false)
                && (collapsed(&t.answer) == collapsed(&f.text)
                    || (!t.asked_elsewhere(candidates, &parsed, &displays, &f.text, true)
                        && footed_answer_matches(&t.answer, &f.text))) =>
        {
            Some(t.path.clone())
        }
        _ => None,
    };

    let mut shown_cache: Option<Vec<Said>> = None;
    let mut matching: HashSet<String> = HashSet::new();
    let mut open = false;

    for (index, candidate) in candidates.iter().enumerate() {
        let turns = &parsed[index];
        if footed_owner.as_deref() == Some(candidate.path.as_str())
            && let Some(ref f) = footed
            && answers_of(turns).iter().any(|text| {
                let substantial = normalize_display(text);
                utf16_len(&substantial) >= 64
                    && distinct_char_count(&substantial) >= 12
                    && footed_answer_matches(text, &f.text)
            })
        {
            matching.insert(candidate.path.clone());
        }

        let recent_start = turns.len().saturating_sub(100);
        let recent_answers = answers_of(&turns[recent_start..]);
        let ans_start = recent_answers.len().saturating_sub(8);
        let anchors: Vec<Anchor> = recent_answers[ans_start..]
            .iter()
            .filter_map(|text| {
                let found = answer_anchor(text)?;
                let in_display = displays.iter().any(|d| d.contains(&found.anchor));
                if !in_display {
                    return None;
                }
                let ok = whole_blocks.iter().any(|b| found.whole.is_match(b))
                    || rendered_blocks.iter().any(|(btext, bletters)| {
                        bletters.contains(&found.anchor)
                            && completed_answer_matches(text, btext, None)
                    })
                    || (footed_owner.as_deref() == Some(candidate.path.as_str())
                        && footed
                            .as_ref()
                            .is_some_and(|f| footed_answer_matches(text, &f.text)));
                ok.then_some(found)
            })
            .collect();

        if anchors.is_empty() {
            continue;
        }
        if !scrutinized.contains(&candidate.path) {
            matching.insert(candidate.path.clone());
        } else {
            let shown_list = shown_cache.get_or_insert_with(|| {
                parsed
                    .iter()
                    .enumerate()
                    .map(|(at, t)| {
                        said.get(&candidates[at].path)
                            .cloned()
                            .unwrap_or_else(|| Said {
                                text: answers_of(t)
                                    .iter()
                                    .flat_map(|a| said_text(a))
                                    .collect::<String>(),
                                ends: Vec::new(),
                            })
                    })
                    .collect()
            });
            let unique_anchor = anchors.iter().any(|anchor| {
                !shown_list.iter().enumerate().any(|(at, given)| {
                    at != index
                        && (given.text.contains(&anchor.anchor)
                            || may_show_words(&anchor.words, given))
                })
            });
            if unique_anchor {
                matching.insert(candidate.path.clone());
            } else {
                open = true;
            }
        }
    }

    if !open && matching.len() == 1 {
        matching.into_iter().next()
    } else {
        None
    }
}

fn split_before_bullet(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let bullet = "\u{2022}";
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' && text[i + 1..].starts_with(bullet) {
            out.push(text[start..i].to_string());
            start = i + 1;
        }
        i += 1;
    }
    out.push(text[start..].to_string());
    out
}

// ---------------------------------------------------------------------------
// Short answers & first exchange matchers
// ---------------------------------------------------------------------------

fn shown_answer(text: &str) -> Option<String> {
    if cut_at_link_targets(text).len() > 1 {
        return None;
    }
    let norm = normalize_display(text);
    Some(slice_last_utf16(&norm, 160).to_string())
}

struct ShownShort {
    text: String,
    index: usize,
    at: usize,
}

fn newest_answers_shown(display: &str, answers: &[String]) -> Option<Vec<ShownShort>> {
    let tail_start = answers.len().saturating_sub(5);
    let newest: Vec<Option<String>> = answers[tail_start..]
        .iter()
        .map(|a| shown_answer(a))
        .rev()
        .collect();
    for skip in [0usize, 1usize] {
        let mut before = display.len();
        let mut shown: Vec<ShownShort> = Vec::new();
        let end = (skip + 4).min(newest.len());
        if skip >= newest.len() {
            continue;
        }
        for (offset, answer) in newest[skip..end].iter().enumerate() {
            let Some(ans) = answer.as_deref() else {
                break;
            };
            if utf16_len(ans) < 16 || ans.len() > before {
                break;
            }
            let Some(at) = display[..before].rfind(ans) else {
                break;
            };
            before = at;
            shown.push(ShownShort {
                text: ans.to_string(),
                index: answers.len() - 1 - skip - offset,
                at,
            });
            let joined: String = shown.iter().map(|s| s.text.as_str()).collect();
            if shown.len() >= 2 && utf16_len(&joined) >= 64 && distinct_char_count(&joined) >= 12 {
                return Some(shown);
            }
        }
    }
    None
}

/// Matches a thread whose answers are individually too short for [`match_codex_transcript`]
/// by checking its newest consecutive answers under their prompts (`matchShortCodexAnswers`).
#[must_use]
pub fn match_short_codex_answers(screen: &str, candidates: &[ShortCandidate]) -> Option<String> {
    if candidates.iter().any(|c| c.cut) {
        return None;
    }
    let slice = match screen.rfind("OpenAI Codex (v") {
        Some(idx) => &screen[idx..],
        None => screen,
    };
    let mut display = String::new();
    let mut prompts: Vec<(usize, String)> = Vec::new();
    for part in codex_screen_parts(slice) {
        if part.prompt && part.text.starts_with('\u{203a}') {
            prompts.push((display.len(), prompt_key(&part.text)));
        }
        if part.prompt || part.tool {
            display.push('\0');
        } else {
            display.push_str(&normalize_display(&part.text));
        }
    }
    let exchanges: Vec<Vec<(String, String)>> = candidates
        .iter()
        .map(|candidate| {
            let mut prompt = String::new();
            let mut out = Vec::new();
            for turn in parse_codex_transcript(&candidate.text, usize::MAX) {
                let texts: Vec<&str> = turn.parts.iter().filter_map(spoken_text).collect();
                if turn.role == TurnRole::User {
                    prompt = prompt_key(&texts.join("\n"));
                } else if turn.role == TurnRole::Assistant {
                    for text in texts {
                        out.push((text.to_string(), prompt.clone()));
                    }
                }
            }
            out
        })
        .collect();
    let answers: Vec<Vec<String>> = exchanges
        .iter()
        .map(|own| own.iter().map(|(t, _)| t.clone()).collect())
        .collect();

    let mut found: Option<(usize, Vec<ShownShort>)> = None;
    for (index, own) in answers.iter().enumerate() {
        let Some(shown) = newest_answers_shown(&display, own) else {
            continue;
        };
        if found.is_some() {
            return None;
        }
        found = Some((index, shown));
    }
    let (only, found_answers) = found?;

    for answer in &found_answers {
        let above = prompts.iter().rfind(|(at, _)| *at < answer.at)?;
        if above.1 != exchanges[only][answer.index].1 {
            return None;
        }
    }
    let shown: Vec<&str> = found_answers.iter().map(|a| a.text.as_str()).collect();
    for (index, other) in answers.iter().enumerate() {
        if index == only {
            continue;
        }
        let said = normalize_display(&other.join("\n"));
        if shown.iter().any(|ans| said.contains(ans)) {
            return None;
        }
        for text in other {
            let pieces = cut_at_link_targets(text);
            if pieces.len() < 2 {
                continue;
            }
            let around: Vec<String> = pieces
                .into_iter()
                .map(|p| normalize_display(p.text))
                .filter(|p| !p.is_empty())
                .collect();
            if around.is_empty() {
                continue;
            }
            if shown.iter().any(|ans| {
                let mut from = 0usize;
                around.iter().all(|piece| {
                    if let Some(rel) = ans[from..].find(piece.as_str()) {
                        from += rel + piece.len();
                        true
                    } else {
                        false
                    }
                })
            }) {
                return None;
            }
        }
    }
    Some(candidates[only].path.clone())
}

fn codex_exchanges(text: &str) -> Vec<CodexExchange> {
    let turns = parse_codex_transcript(text, usize::MAX);
    let mut exchanges = Vec::new();
    let mut user: Option<String> = None;
    let mut assistant: Vec<String> = Vec::new();
    for turn in turns {
        let prose = turn
            .parts
            .iter()
            .filter_map(spoken_text)
            .collect::<Vec<_>>()
            .join("\n");
        if turn.role == TurnRole::User {
            if let Some(u) = user.take() {
                exchanges.push(CodexExchange {
                    user: u,
                    assistant: assistant.join("\n"),
                });
            }
            user = Some(prose);
            assistant.clear();
        } else if user.is_some() && !prose.is_empty() {
            assistant.push(prose);
        }
    }
    if let Some(u) = user {
        exchanges.push(CodexExchange {
            user: u,
            assistant: assistant.join("\n"),
        });
    }
    exchanges
}

/// Extracts the first user/assistant exchange visible after the last Codex header (`displayedFirstExchange`).
#[must_use]
pub fn displayed_first_exchange(
    screen: &str,
    keep_completion_footer: bool,
) -> Option<CodexExchange> {
    static SKIP_BULLET_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static SHORT_FOOTER_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let header = screen.rfind("OpenAI Codex (v")?;
    let lines: Vec<&str> = screen[header..]
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let skip_re = SKIP_BULLET_RE
        .get_or_init(|| {
            Regex::new(
                r"^\u{2022} (?:Model changed|Unrecognized command|Working directory changed)(?:[ \t]|$)",
            )
            .ok()
        })
        .as_ref();

    let mut prompt_at: Option<usize> = None;
    for (index, &line) in lines.iter().enumerate() {
        if skip_re.is_some_and(|re| re.is_match(line)) {
            continue;
        }
        if is_bullet_line(line) {
            return None;
        }
        if is_prompt_with_space(line) {
            prompt_at = Some(index);
            break;
        }
    }
    let prompt_at = prompt_at?;
    let mut answer_at: Option<usize> = None;
    for (index, &line) in lines.iter().enumerate().skip(prompt_at + 1) {
        if is_prompt_with_space(line) {
            return None;
        }
        if is_bullet_line(line) {
            answer_at = Some(index);
            break;
        }
    }
    let answer_at = answer_at?;
    let user = lines[prompt_at..answer_at]
        .iter()
        .enumerate()
        .map(|(i, &l)| {
            if i == 0 {
                l.strip_prefix('\u{203a}').unwrap_or(l)
            } else {
                l
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let next_prompt = lines
        .iter()
        .enumerate()
        .skip(answer_at + 1)
        .find(|&(_, &l)| {
            l.strip_prefix('\u{203a}')
                .or_else(|| l.strip_prefix('\u{00bb}'))
                .is_some_and(|rest| {
                    rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')
                })
        })
        .map(|(i, _)| i);
    let response_lines = match next_prompt {
        Some(np) => &lines[answer_at..np],
        None => &lines[answer_at..],
    };
    let footer_re = SHORT_FOOTER_RE
        .get_or_init(|| {
            Regex::new(
                r"^[ \t]*Worked for <?\d+(?:ms|s|m|h)(?: \d+(?:ms|s|m|h))*(?: \u{2022} \d{1,2}:\d{2}(?: [AP]M)?)?[ \t]*$",
            )
            .ok()
        })
        .as_ref();
    let footer = response_lines.iter().enumerate().position(|(idx, &line)| {
        idx > 0
            && is_js_blank(response_lines[idx - 1])
            && footer_re.is_some_and(|re| re.is_match(line))
            && response_lines[idx + 1..]
                .iter()
                .all(|after| is_js_blank(after))
    });
    let kept = if keep_completion_footer || footer.is_none() {
        response_lines
    } else {
        &response_lines[..footer.unwrap_or(response_lines.len())]
    };
    let assistant = kept
        .iter()
        .map(|&l| l.strip_prefix('\u{2022}').unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n");
    Some(CodexExchange { user, assistant })
}

fn is_bullet_line(line: &str) -> bool {
    line.strip_prefix('\u{2022}')
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t'))
}

fn is_prompt_with_space(line: &str) -> bool {
    line.strip_prefix('\u{203a}')
        .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('\t'))
}

pub(crate) fn matching_codex_exchanges<'a>(
    screen: &str,
    candidates: &'a [FirstExchangeCandidate],
    answer_floor: usize,
) -> Vec<(&'a FirstExchangeCandidate, usize)> {
    let Some(shown) = displayed_first_exchange(screen, false) else {
        return Vec::new();
    };
    let prompt = collapsed(&shown.user);
    let answer = collapsed(&shown.assistant);
    if prompt.is_empty() || utf16_len(&normalize_display(&answer)) < answer_floor {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for candidate in candidates {
        for (index, exchange) in codex_exchanges(&candidate.text).into_iter().enumerate() {
            let rec_prompt = collapsed(&exchange.user);
            let rec_answer = collapsed(&exchange.assistant);
            if rec_prompt == prompt
                && !rec_answer.is_empty()
                && (answer.contains(&rec_answer) || rec_answer.contains(&answer))
            {
                matches.push((candidate, index));
            }
        }
    }
    matches
}

/// Matches a fresh first exchange on screen to a unique newly-created candidate
/// (`matchCodexFirstExchange` in `ovis/server/codex.ts`).
#[must_use]
pub fn match_codex_first_exchange(
    screen: &str,
    candidates: &[FirstExchangeCandidate],
    started_at_ms: f64,
    excluded: &HashSet<String>,
) -> Option<String> {
    if !started_at_ms.is_finite() {
        return None;
    }
    let eligible_count = candidates
        .iter()
        .filter(|c| {
            c.created_at_ms.is_some_and(|ms| ms >= started_at_ms) && !excluded.contains(&c.path)
        })
        .count();
    if eligible_count != 1 {
        return None;
    }
    let matches = matching_codex_exchanges(screen, candidates, 1);
    if matches.len() != 1 {
        return None;
    }
    let (candidate, match_index) = matches[0];
    let exchanges = codex_exchanges(&candidate.text);
    let first = exchanges.first()?;
    let stored_prompt = collapsed(candidate.first_user_message.as_deref().unwrap_or(""));
    let shown = displayed_first_exchange(screen, false)?;
    let shown_with_footer = displayed_first_exchange(screen, true)?;
    let created_ms = candidate.created_at_ms?;
    if match_index != 0
        || stored_prompt.is_empty()
        || collapsed(&first.user) != stored_prompt
        || (collapsed(&first.assistant) != collapsed(&shown.assistant)
            && collapsed(&first.assistant) != collapsed(&shown_with_footer.assistant))
        || !created_ms.is_finite()
        || created_ms < started_at_ms
        || excluded.contains(&candidate.path)
    {
        return None;
    }
    Some(candidate.path.clone())
}

// ---------------------------------------------------------------------------
// Terminal title & resumed argv parsing
// ---------------------------------------------------------------------------

/// Extracts the thread id (or 29-char prefix) from Codex's terminal title (`titledThread`).
#[must_use]
pub fn titled_thread(title: Option<&str>) -> Option<String> {
    static TITLE_ID_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = TITLE_ID_RE
        .get_or_init(|| {
            Regex::new(
                r"(?i)^([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-(?:[0-9a-f]{12}|[0-9a-f]{5}\.\.\.))$",
            )
            .ok()
        })
        .as_ref()?;
    let mut ids = Vec::new();
    for (index, item) in title.unwrap_or("").split(" | ").enumerate() {
        let candidate = if index == 0 {
            strip_braille_spinner(item)
        } else {
            item
        };
        if let Some(caps) = re.captures(js_trim(candidate))
            && let Some(m) = caps.get(1)
        {
            ids.push(m.as_str().to_lowercase());
        }
    }
    if ids.len() == 1 {
        let id = ids.pop()?;
        Some(id.strip_suffix("...").unwrap_or(&id).to_string())
    } else {
        None
    }
}

fn strip_braille_spinner(item: &str) -> &str {
    let mut chars = item.chars();
    let Some(first) = chars.next() else {
        return item;
    };
    if ('\u{2800}'..='\u{28ff}').contains(&first) {
        let rest = chars.as_str();
        if rest.chars().next().is_some_and(is_js_whitespace) {
            return js_trim_start(rest);
        }
    }
    item
}

fn is_title_dropped(ch: char) -> bool {
    if js_blank::is_js_whitespace(ch) {
        return false;
    }
    let cp = ch as u32;
    ch.is_control()
        || matches!(
            cp,
            0x00AD
                | 0x034F
                | 0x061C
                | 0x180E
                | 0x200B..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x206F
                | 0xFE00..=0xFE0F
                | 0xFEFF
                | 0xFFF9..=0xFFFB
                | 0x1BCA0..=0x1BCA3
                | 0xE0100..=0xE01EF
        )
}

fn screen_title_char(ch: char) -> char {
    match ch {
        '\u{280b}' | '\u{283c}' | '\u{2807}' => '|',
        '\u{2819}' | '\u{2834}' | '\u{280f}' => '/',
        '\u{2839}' | '\u{2826}' => '-',
        '\u{2838}' | '\u{2827}' => '\\',
        '\u{25cf}' => '*',
        _ => '?',
    }
}

/// Formats `text` as Codex writes it into a terminal title (`asCodexTitle`).
#[must_use]
pub fn as_codex_title(text: &str, screen: bool) -> String {
    let mut collapsed_ws = String::with_capacity(text.len());
    let mut in_ws = false;
    for ch in text.chars() {
        if is_title_dropped(ch) {
            continue;
        }
        if js_blank::is_js_whitespace(ch) {
            if !in_ws {
                collapsed_ws.push(' ');
                in_ws = true;
            }
        } else {
            collapsed_ws.push(ch);
            in_ws = false;
        }
    }
    let shown = js_trim(&collapsed_ws);
    if !screen {
        return shown.to_string();
    }
    shown
        .chars()
        .map(|ch| {
            if (ch as u32) <= 0x7f {
                ch
            } else {
                screen_title_char(ch)
            }
        })
        .collect()
}

/// Extracts the UUID argument following `resume` in any process `argv` (`resumedThread`).
#[must_use]
pub fn resumed_thread<S: AsRef<str>>(argvs: &[Vec<S>]) -> Option<String> {
    for argv in argvs {
        if let Some(at) = argv.iter().position(|a| a.as_ref() == "resume")
            && let Some(thread) = argv.get(at + 1)
            && is_uuid(thread.as_ref())
        {
            return Some(thread.as_ref().to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Screen hashing for session binding
// ---------------------------------------------------------------------------

/// Extracts the screen text down to the last `›` composer line with JS whitespace removed (`shownScreen`).
#[must_use]
pub fn shown_screen(screen: &str, include_draft: bool) -> String {
    let lines: Vec<&str> = screen.split('\n').collect();
    let composer = lines.iter().rposition(|l| l.starts_with('\u{203a}'));
    let kept = match composer {
        Some(at) => {
            let end = at + usize::from(include_draft);
            &lines[..end.min(lines.len())]
        }
        None => &lines[..],
    };
    kept.iter()
        .flat_map(|l| l.chars())
        .filter(|&c| !is_js_whitespace(c))
        .collect()
}

/// SHA-256 hex digest of [`shown_screen`]`(screen, false)` (`bindingScreen`).
#[must_use]
pub fn binding_screen(screen: &str) -> String {
    let shown = shown_screen(screen, false);
    let digest = Sha256::digest(shown.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let hi = byte >> 4;
        let lo = byte & 0x0f;
        hex.push(char::from(if hi < 10 {
            b'0' + hi
        } else {
            b'a' + (hi - 10)
        }));
        hex.push(char::from(if lo < 10 {
            b'0' + lo
        } else {
            b'a' + (lo - 10)
        }));
    }
    hex
}

// Unused import suppression check: `codex_output_text` is available for Layer 3 / line text helpers.
#[allow(dead_code)]
pub(crate) fn _use_output_text(v: &Value) -> String {
    codex_output_text(v)
}
