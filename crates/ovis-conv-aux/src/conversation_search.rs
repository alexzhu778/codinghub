use std::sync::OnceLock;

use js_blank::{is_js_whitespace, js_trim, js_trim_end, js_trim_start};
use ovis_claude_transcript::stubs::{parse_iso_timestamp_ms, utf16_slice_prefix};
use ovis_conversation_and_ledgers::conversation_shared::{
    ConversationPage, HistoryChanged, RecognizedConversation,
};
use ovis_conversation_and_ledgers::protocol::{ConversationTurn, TurnRole};
pub use ovis_opencode_core::opencode::MAX_PAGE_PROMPTS;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{ConvAuxError, Result};

/// Maximum number of pages read in one search answer.
pub const SEARCH_PAGES: usize = 20;
/// Maximum wall-clock time budget (ms) for one search answer.
pub const SEARCH_MS: u64 = 1_000;
/// Maximum matches collected in one search answer.
pub const SEARCH_MATCHES: usize = 50;
/// Maximum accepted search query length in characters.
pub const MAX_SEARCH_QUERY: usize = 200;

const SNIPPET_BEFORE: usize = 32;
const SNIPPET_AFTER: usize = 160;
const WORD_CUT: usize = 16;

const JS_WS_CLASS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

/// Response returned by `search_conversation_pages`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSearchResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_id: Option<String>,
    pub matches: Vec<ConversationSearchMatch>,
    pub cursor: Option<String>,
}

/// One turn that holds the query, with the words around its first match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSearchMatch {
    pub turn: String,
    pub role: TurnRole,
    pub ts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<i64>,
    pub before: String,
    pub r#match: String,
    pub after: String,
}

/// Snippet parts extracted around a match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchSnippet {
    pub before: String,
    pub r#match: String,
    pub after: String,
}

/// Result of resolving which turn in a list corresponds to a search match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickedTurn {
    Index(usize),
    None,
    Several,
}

/// Options for [`search_conversation_pages`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchConversationOptions {
    pub before: Option<String>,
    pub history_id: Option<String>,
}

fn role_str(role: &TurnRole) -> &'static str {
    match role {
        TurnRole::User => "user",
        TurnRole::Assistant => "assistant",
    }
}

fn fence_line_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^ {0,3}(?:```|~~~).*$").ok())
        .as_ref()
}

fn md_prefix_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^ {0,3}(?:#{1,6}|>|[-*+]|\d{1,9}[.)])[ \t]+").ok())
        .as_ref()
}

fn bold_or_tick_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\*\*|`").ok()).as_ref()
}

fn js_ws_run_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!("{JS_WS_CLASS}+")).ok())
        .as_ref()
}

fn link_labels(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut pieces = String::new();
    let mut kept = 0usize;
    let mut open_opt = text.find('[');
    while let Some(open) = open_opt {
        let mut close = open + 1;
        while close < bytes.len() && bytes[close] != b']' && bytes[close] != b'\n' {
            close += 1;
        }
        if close == bytes.len() {
            break;
        }
        if bytes[close] == b'\n' || bytes.get(close + 1) != Some(&b'(') {
            open_opt = text[close + 1..].find('[').map(|rel| close + 1 + rel);
            continue;
        }
        let mut end = close + 2;
        while end < bytes.len() && bytes[end] != b')' && bytes[end] != b'\n' {
            end += 1;
        }
        if end == bytes.len() {
            break;
        }
        if bytes[end] == b'\n' {
            open_opt = text[end + 1..].find('[').map(|rel| end + 1 + rel);
            continue;
        }
        let prefix_end = if open > kept && bytes[open - 1] == b'!' {
            open - 1
        } else {
            open
        };
        pieces.push_str(&text[kept..prefix_end]);
        pieces.push_str(&text[open + 1..close]);
        kept = end + 1;
        open_opt = text[kept..].find('[').map(|rel| kept + rel);
    }
    if kept == 0 {
        text.to_string()
    } else {
        pieces.push_str(&text[kept..]);
        pieces
    }
}

fn plain_text(markdown: &str) -> String {
    let s1 = match fence_line_re() {
        Some(re) => re.replace_all(markdown, "").into_owned(),
        None => markdown.to_string(),
    };
    let s2 = match md_prefix_re() {
        Some(re) => re.replace_all(&s1, "").into_owned(),
        None => s1,
    };
    let s3 = link_labels(&s2);
    match bold_or_tick_re() {
        Some(re) => re.replace_all(&s3, "").into_owned(),
        None => s3,
    }
}

fn squash(text: &str) -> String {
    match js_ws_run_re() {
        Some(re) => re.replace_all(text, " ").into_owned(),
        None => text.to_string(),
    }
}

fn to_base36(mut n: u64) -> String {
    if n == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_else(|_| "0".to_string())
}

fn is_searchable_part(role: &TurnRole, part: &Value) -> bool {
    let Some(obj) = part.as_object() else {
        return false;
    };
    if obj.get("kind").and_then(Value::as_str) != Some("text") {
        return false;
    }
    *role == TurnRole::User || obj.get("phase").and_then(Value::as_str) != Some("commentary")
}

/// Computes the stable anchor identity for a conversation turn.
#[must_use]
pub fn conversation_turn_anchor(turn: &ConversationTurn) -> String {
    let first = turn
        .parts
        .iter()
        .find(|part| {
            let Some(obj) = part.as_object() else {
                return true;
            };
            let kind = obj.get("kind").and_then(Value::as_str);
            let ref_id = obj.get("ref").and_then(Value::as_str).unwrap_or("");
            kind != Some("image") || !ref_id.starts_with("codex-")
        })
        .or_else(|| turn.parts.first());

    let (kind, head) = match first {
        None => ("", String::new()),
        Some(part) => {
            let kind_str = part
                .as_object()
                .and_then(|o| o.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let head_str = if let Some(text) = part
                .as_object()
                .and_then(|o| o.get("text"))
                .and_then(Value::as_str)
            {
                utf16_slice_prefix(text, 80).to_string()
            } else {
                let json = serde_json::to_string(part).unwrap_or_default();
                utf16_slice_prefix(&json, 80).to_string()
            };
            (kind_str, head_str)
        }
    };
    format!(
        "{}|{}|{}|{}",
        role_str(&turn.role),
        turn.ts.as_deref().unwrap_or(""),
        kind,
        head
    )
}

/// Returns the plain-text searchable body of a turn.
#[must_use]
pub fn searchable_text(turn: &ConversationTurn) -> String {
    turn.parts
        .iter()
        .filter(|part| is_searchable_part(&turn.role, part))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .map(plain_text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn all_text(turn: &ConversationTurn) -> String {
    turn.parts
        .iter()
        .filter(|part| part.get("kind").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .map(plain_text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Computes the 32-bit FNV-1a digest over UTF-16 code units of the turn's searched text.
#[must_use]
pub fn text_digest(turn: &ConversationTurn) -> String {
    let text = turn
        .parts
        .iter()
        .filter(|part| is_searchable_part(&turn.role, part))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut hash: u32 = 0x811c_9dc5;
    let mut utf16_len: u64 = 0;
    for unit in text.encode_utf16() {
        hash = (hash ^ u32::from(unit)).wrapping_mul(0x0100_0193);
        utf16_len += 1;
    }
    format!("{}.{}", to_base36(utf16_len), to_base36(u64::from(hash)))
}

/// Builds a case-insensitive regex matching query words in order across any JS whitespace.
#[must_use]
pub fn search_pattern(query: &str) -> Option<Regex> {
    let trimmed = js_trim(query);
    if trimmed.is_empty() {
        return None;
    }
    let words: Vec<&str> = trimmed
        .split(is_js_whitespace)
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return None;
    }
    let pattern = format!(
        "(?i){}",
        words
            .iter()
            .map(|w| regex::escape(w))
            .collect::<Vec<_>>()
            .join(&format!("{JS_WS_CLASS}+"))
    );
    Regex::new(&pattern).ok()
}

/// Slices a string by UTF-16 code unit indices `[from, to)`, dropping unpaired halves (no-op for valid UTF-8).
fn slice_by_utf16_window(
    text: &str,
    byte_start: usize,
    byte_end: usize,
    before_units: usize,
    after_units: usize,
) -> (&str, &str, bool, bool) {
    // Walk backward from byte_start by up to before_units UTF-16 code units.
    let mut lead_start = byte_start;
    let mut units = 0usize;
    let mut truncated_before = false;
    for (idx, ch) in text[..byte_start].char_indices().rev() {
        let len16 = ch.len_utf16();
        if units + len16 > before_units {
            truncated_before = true;
            break;
        }
        units += len16;
        lead_start = idx;
    }
    if lead_start > 0 && !truncated_before {
        truncated_before = true;
    }

    // Walk forward from byte_end by up to after_units UTF-16 code units.
    let mut trail_end = byte_end;
    let mut after_count = 0usize;
    let mut truncated_after = false;
    for (rel, ch) in text[byte_end..].char_indices() {
        let len16 = ch.len_utf16();
        if after_count + len16 > after_units {
            truncated_after = true;
            break;
        }
        after_count += len16;
        trail_end = byte_end + rel + ch.len_utf8();
    }
    if trail_end < text.len() && !truncated_after {
        truncated_after = true;
    }

    (
        &text[lead_start..byte_start],
        &text[byte_end..trail_end],
        truncated_before,
        truncated_after,
    )
}

/// Extracts the before/match/after snippet for the first match of `pattern` in `text`.
#[must_use]
pub fn match_snippet(text: &str, pattern: &Regex) -> Option<MatchSnippet> {
    let found = pattern.find(text)?;
    let (raw_lead, raw_trail, start_past_window, end_before_eof) = slice_by_utf16_window(
        text,
        found.start(),
        found.end(),
        SNIPPET_BEFORE * 4,
        SNIPPET_AFTER * 4,
    );

    let lead_sq = squash(raw_lead);
    let lead_trimmed = js_trim_start(&lead_sq);
    let lead: Vec<char> = lead_trimmed.chars().collect();

    let trail_sq = squash(raw_trail);
    let trail_trimmed = js_trim_end(&trail_sq);
    let trail: Vec<char> = trail_trimmed.chars().collect();

    let kept: String = if lead.len() > SNIPPET_BEFORE {
        lead[lead.len() - SNIPPET_BEFORE..].iter().collect()
    } else {
        lead.iter().collect()
    };
    let before = if lead.len() > SNIPPET_BEFORE || start_past_window {
        match kept.find(' ') {
            Some(space) if space < WORD_CUT => format!("…{}", &kept[space + 1..]),
            _ => format!("…{kept}"),
        }
    } else {
        lead.iter().collect()
    };

    let shown: String = if trail.len() > SNIPPET_AFTER {
        trail[..SNIPPET_AFTER].iter().collect()
    } else {
        trail.iter().collect()
    };
    let after = if trail.len() > SNIPPET_AFTER || end_before_eof {
        match shown.rfind(' ') {
            Some(last) if last + WORD_CUT > shown.len() => format!("{}…", &shown[..last]),
            _ => format!("{shown}…"),
        }
    } else {
        trail.iter().collect()
    };

    Some(MatchSnippet {
        before,
        r#match: squash(found.as_str()),
        after,
    })
}

fn says_searched(turn: &ConversationTurn, m: &ConversationSearchMatch) -> bool {
    m.text_digest
        .as_deref()
        .is_some_and(|d| text_digest(turn) == d)
}

fn strip_md_marks(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '!' && chars.peek() == Some(&'[') {
            chars.next();
            continue;
        }
        if matches!(c, '[' | ']' | '*' | '`') {
            continue;
        }
        out.push(c);
    }
    out
}

/// Returns whether `turn` is a plausibly modified version of the turn that produced `m`.
#[must_use]
pub fn searched_turn_changed(turn: &ConversationTurn, m: &ConversationSearchMatch) -> bool {
    if turn.role != m.role || turn.ts != m.ts {
        return false;
    }
    let name = conversation_turn_anchor(turn);
    let prefix = format!(
        "{}|{}|",
        role_str(&turn.role),
        turn.ts.as_deref().unwrap_or("")
    );
    if !m.turn.starts_with(&prefix) {
        return false;
    }
    let began = &m.turn[prefix.len()..];
    let now = &name[prefix.len()..];
    let required = if began.starts_with("tool|") {
        match began.find("\"output\":") {
            Some(idx) => &began[..idx],
            None => began,
        }
    } else {
        began
    };
    if !now.starts_with(required) {
        return false;
    }
    let Some(pattern) = search_pattern(&m.r#match) else {
        return false;
    };
    let Some(snippet) = match_snippet(&searchable_text(turn), &pattern) else {
        return false;
    };
    if snippet.r#match != m.r#match {
        return false;
    }
    let was = strip_md_marks(m.before.strip_prefix('…').unwrap_or(&m.before));
    let after = strip_md_marks(snippet.before.strip_prefix('…').unwrap_or(&snippet.before));
    let same_before = if !m.before.starts_with('…') && !snippet.before.starts_with('…') {
        was == after
    } else {
        !was.is_empty() && !after.is_empty() && (after.ends_with(&was) || was.ends_with(&after))
    };
    let went = strip_md_marks(m.after.strip_suffix('…').unwrap_or(&m.after));
    let goes = strip_md_marks(snippet.after.strip_suffix('…').unwrap_or(&snippet.after));
    same_before && (goes.starts_with(&went) || went.starts_with(&goes))
}

/// Resolves which turn in `turns` corresponds to `m`.
#[must_use]
pub fn picked_turn(turns: &[Option<&ConversationTurn>], m: &ConversationSearchMatch) -> PickedTurn {
    if let Some(row) = m.row {
        if let Some(idx) = turns.iter().position(|t| {
            t.and_then(|turn| turn.text_rows.as_ref())
                .is_some_and(|rows| rows.contains(&row))
        }) {
            return PickedTurn::Index(idx);
        }
        let mut named = m.clone();
        named.row = None;
        let filtered: Vec<Option<&ConversationTurn>> = turns
            .iter()
            .map(|t| t.filter(|turn| turn.text_rows.is_none()))
            .collect();
        return picked_turn(&filtered, &named);
    }

    let names: Vec<usize> = turns
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            t.filter(|turn| conversation_turn_anchor(turn) == m.turn)
                .map(|_| i)
        })
        .collect();

    if m.ts.is_none() {
        if m.text_digest.is_none() {
            return names
                .first()
                .copied()
                .map_or(PickedTurn::None, PickedTurn::Index);
        }
        if let Some(&same) = names
            .iter()
            .find(|&&i| turns[i].is_some_and(|t| says_searched(t, m)))
        {
            return PickedTurn::Index(same);
        }
        let changed: Vec<usize> = names
            .into_iter()
            .filter(|&i| turns[i].is_some_and(|t| searched_turn_changed(t, m)))
            .collect();
        return match changed.len() {
            0 => PickedTurn::None,
            1 => PickedTurn::Index(changed[0]),
            _ => PickedTurn::Several,
        };
    }

    let pattern = search_pattern(&m.r#match);
    let mut holding: Vec<usize> = if names.len() > 1 {
        names
            .iter()
            .copied()
            .filter(|&i| {
                pattern
                    .as_ref()
                    .is_some_and(|p| turns[i].is_some_and(|t| p.is_match(&all_text(t))))
            })
            .collect()
    } else {
        names.clone()
    };

    if holding.len() > 1 {
        let same: Vec<usize> = holding
            .iter()
            .copied()
            .filter(|&i| turns[i].is_some_and(|t| says_searched(t, m)))
            .collect();
        let noted = |turn: &ConversationTurn| {
            turn.parts.iter().any(|part| {
                part.get("kind").and_then(Value::as_str) == Some("text")
                    && part.get("phase").and_then(Value::as_str) == Some("commentary")
            })
        };
        if same.len() == 1
            && turns.iter().enumerate().all(|(i, t)| {
                i == same[0]
                    || t.is_none_or(|turn| {
                        (turn.role != m.role || turn.ts != m.ts || !noted(turn))
                            && !searched_turn_changed(turn, m)
                    })
            })
        {
            holding = same;
        }
    }

    if holding.len() > 1 || (names.len() > 1 && holding.is_empty()) {
        return PickedTurn::Several;
    }

    let named = holding.first().copied();
    let limit = named.unwrap_or(turns.len());
    let mut changed: Option<usize> = None;
    for (index, slot) in turns.iter().enumerate().take(limit) {
        let Some(turn) = slot else { continue };
        if !searched_turn_changed(turn, m) {
            continue;
        }
        if changed.is_some() || named.is_some() {
            return PickedTurn::Several;
        }
        changed = Some(index);
    }
    match (named, changed) {
        (Some(n), _) => PickedTurn::Index(n),
        (None, Some(c)) => PickedTurn::Index(c),
        (None, None) => PickedTurn::None,
    }
}

/// Returns whether a pick has read far enough back to settle.
#[must_use]
pub fn pick_settled(turns: &[ConversationTurn], m: &ConversationSearchMatch) -> bool {
    if let Some(row) = m.row {
        let read: Vec<i64> = turns
            .iter()
            .filter_map(|t| t.text_rows.as_ref())
            .flatten()
            .copied()
            .collect();
        let mut named = m.clone();
        named.row = None;
        if read.is_empty() {
            return pick_settled(turns, &named);
        }
        if read.iter().any(|&each| each <= row) {
            return true;
        }
        let without_rows: Vec<ConversationTurn> = turns
            .iter()
            .filter(|t| t.text_rows.is_none())
            .cloned()
            .collect();
        return pick_settled(&without_rows, &named);
    }
    let Some(named) = turns
        .iter()
        .position(|turn| conversation_turn_anchor(turn) == m.turn)
    else {
        return false;
    };
    if m.text_digest.is_some()
        && !turns
            .iter()
            .any(|turn| conversation_turn_anchor(turn) == m.turn && says_searched(turn, m))
    {
        return false;
    }
    let Some(ts) = m.ts.as_deref() else {
        return true;
    };
    let Some(at) = parse_iso_timestamp_ms(ts) else {
        return false;
    };
    turns[..named].iter().any(|turn| {
        turn.ts
            .as_deref()
            .and_then(parse_iso_timestamp_ms)
            .is_some_and(|t| t < at)
    })
}

/// Returns whether `m.row` is newer than every row present in `turns`.
#[must_use]
pub fn pick_ahead(turns: &[Option<&ConversationTurn>], m: &ConversationSearchMatch) -> bool {
    let Some(row) = m.row else {
        return false;
    };
    let read: Vec<i64> = turns
        .iter()
        .filter_map(|t| t.and_then(|turn| turn.text_rows.as_ref()))
        .flatten()
        .copied()
        .collect();
    !read.is_empty() && read.iter().all(|&each| each < row)
}

/// Returns the part index within `turn.parts` where `pattern` first matches.
#[must_use]
pub fn match_part(turn: &ConversationTurn, pattern: &Regex) -> Option<usize> {
    let text = searchable_text(turn);
    let found = pattern.find(&text)?;
    let mut end = 0usize;
    for (index, part) in turn.parts.iter().enumerate() {
        if !is_searchable_part(&turn.role, part) {
            continue;
        }
        let part_text = part.get("text").and_then(Value::as_str).unwrap_or("");
        end += plain_text(part_text).len() + 2;
        if found.start() < end {
            return Some(index);
        }
    }
    None
}

fn match_row(turn: &ConversationTurn, pattern: &Regex) -> Option<i64> {
    let rows = turn.text_rows.as_ref()?;
    let index = match_part(turn, pattern)?;
    let text_idx = turn.parts[..index]
        .iter()
        .filter(|part| part.get("kind").and_then(Value::as_str) == Some("text"))
        .count();
    rows.get(text_idx).copied()
}

/// Searches `turns` newest-first for `pattern`, returning one match per matching turn.
#[must_use]
pub fn search_turns(turns: &[ConversationTurn], pattern: &Regex) -> Vec<ConversationSearchMatch> {
    let mut matches = Vec::new();
    for turn in turns.iter().rev() {
        let Some(snippet) = match_snippet(&searchable_text(turn), pattern) else {
            continue;
        };
        let row = match_row(turn, pattern);
        matches.push(ConversationSearchMatch {
            turn: conversation_turn_anchor(turn),
            role: turn.role.clone(),
            ts: turn.ts.clone(),
            text_digest: Some(text_digest(turn)),
            row,
            before: snippet.before,
            r#match: snippet.r#match,
            after: snippet.after,
        });
    }
    matches
}

/// Searches conversation pages backward until exhausting history or hitting page/match/time budgets.
pub fn search_conversation_pages<R, C>(
    mut read: R,
    pattern: &Regex,
    options: &SearchConversationOptions,
    mut now_ms: C,
) -> Result<ConversationSearchResponse>
where
    R: FnMut(ConversationPage) -> Result<RecognizedConversation>,
    C: FnMut() -> u64,
{
    let started = now_ms();
    let mut matches = Vec::new();
    let mut cursor = options.before.clone();
    let mut history = options.history_id.clone();

    let mut pages: usize = 0;
    loop {
        pages += 1;
        let page_req = ConversationPage {
            before: cursor.clone(),
            since: None,
            from: None,
            history_id: None,
            prompts: Some(MAX_PAGE_PROMPTS as f64),
        };
        let page = match read(page_req) {
            Ok(p) => p,
            Err(ConvAuxError::ConversationUnavailable(_)) if cursor.is_some() => {
                return Err(ConvAuxError::HistoryChanged(HistoryChanged));
            }
            Err(err) => return Err(err),
        };
        if let Some(ref expected) = history
            && expected != &page.history_id
        {
            return Err(ConvAuxError::HistoryChanged(HistoryChanged));
        }
        history = Some(page.history_id.clone());
        matches.extend(search_turns(&page.turns, pattern));
        let Some(next_cursor) = page.cursor else {
            return Ok(ConversationSearchResponse {
                history_id: history,
                matches,
                cursor: None,
            });
        };
        cursor = Some(next_cursor);
        if pages >= SEARCH_PAGES
            || matches.len() >= SEARCH_MATCHES
            || now_ms().saturating_sub(started) >= SEARCH_MS
        {
            return Ok(ConversationSearchResponse {
                history_id: history,
                matches,
                cursor,
            });
        }
    }
}
