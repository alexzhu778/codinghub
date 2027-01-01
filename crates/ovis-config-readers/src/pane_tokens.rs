//! Port of `shared/pane-tokens.ts`.
//!
//! Token rules, token specs, and token value resolution for herdr's `[ui.sidebar.agents]`.

use std::collections::HashSet;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One of a `$name` token's `rules`, kept only for whether it hides the token.
/// Each rule has exactly one condition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PaneTokenRule {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equals: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_with: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gt: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lt: Option<f64>,
    /// ASCII letters only, as herdr matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignore_case: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneTokenSpec {
    /// The token's name, without its `$`.
    pub name: String,
    /// In herdr's order: the first rule that matches decides; absent when none of them hides the token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<PaneTokenRule>>,
}

/// The `$name` tokens of herdr's `[ui.sidebar.agents]`, in the order its rows name them;
/// a token named in two places is listed at each.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentRowTokens {
    /// From `rows`; `None` when the config sets none, and a row then draws every token.
    pub rows: Option<Vec<PaneTokenSpec>>,
    /// `rows_by_agent`: a canonical agent id's own rows, in place of `rows`.
    pub by_agent: IndexMap<String, Vec<PaneTokenSpec>>,
}

pub const ROLE_TOKEN: &str = "role";

/// Matches `^[A-Za-z0-9_-]{1,32}$` (`PANE_TOKEN_NAME`).
pub fn is_valid_pane_token_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

/// Matches `^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$` (`NUMBER`).
pub fn is_valid_number(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let has_int = i > int_start;
    let mut has_frac = false;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        has_frac = i > frac_start;
    }
    if !has_int && !has_frac {
        return false;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

/// ASCII-only lowercasing (`text.replace(/[A-Z]/g, ...)`).
pub fn ascii_lower(text: &str) -> String {
    text.to_ascii_lowercase()
}

pub fn is_background_role(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| ascii_lower(s.trim()) == "background")
}

/// Whether a rule's condition holds for a token's whole value, as herdr's sidebar tests it.
pub fn pane_token_rule_matches(rule: &PaneTokenRule, value: &str) -> bool {
    if rule.gt.is_some() || rule.lt.is_some() {
        if !is_valid_number(value) {
            return false;
        }
        let Ok(number) = value.parse::<f64>() else {
            return false;
        };
        if !number.is_finite() {
            return false;
        }
        if let Some(gt) = rule.gt {
            return number > gt;
        }
        if let Some(lt) = rule.lt {
            return number < lt;
        }
        return false;
    }

    let ignore_case = rule.ignore_case == Some(true);
    fn fold(text: &str, ignore_case: bool) -> std::borrow::Cow<'_, str> {
        if ignore_case {
            std::borrow::Cow::Owned(ascii_lower(text))
        } else {
            std::borrow::Cow::Borrowed(text)
        }
    }

    if let Some(equals) = &rule.equals {
        return fold(value, ignore_case) == fold(equals, ignore_case);
    }
    if let Some(contains) = &rule.contains {
        return fold(value, ignore_case).contains(fold(contains, ignore_case).as_ref());
    }
    if let Some(starts_with) = &rule.starts_with {
        return fold(value, ignore_case).starts_with(fold(starts_with, ignore_case).as_ref());
    }
    false
}

pub fn pane_token_specs<'a>(
    layout: Option<&'a AgentRowTokens>,
    agent: Option<&str>,
) -> Option<&'a [PaneTokenSpec]> {
    let layout = layout?;
    if let Some(agent) = agent
        && let Some(specs) = layout.by_agent.get(agent)
    {
        return Some(specs.as_slice());
    }
    layout.rows.as_deref()
}

/// Compare two strings in JavaScript's UTF-16 code unit order (`Array.prototype.sort`).
pub(crate) fn cmp_js_utf16(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// The values are text the row writes as it is, never markup.
pub fn pane_token_values(
    layout: Option<&AgentRowTokens>,
    agent: Option<&str>,
    tokens: Option<&IndexMap<String, Value>>,
) -> Vec<String> {
    let Some(tokens) = tokens else {
        return Vec::new();
    };
    let value_of = |name: &str| -> Option<&str> {
        tokens
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    };
    let Some(specs) = pane_token_specs(layout, agent) else {
        let mut names: Vec<&String> = tokens.keys().collect();
        names.sort_by(|a, b| cmp_js_utf16(a, b));
        let mut shown = Vec::new();
        for name in names {
            if name == ROLE_TOKEN && tokens.get(name).is_some_and(is_background_role) {
                continue;
            }
            if let Some(value) = value_of(name) {
                shown.push(value.trim().to_string());
            }
        }
        return shown;
    };

    let mut shown = Vec::new();
    let mut said: HashSet<&str> = HashSet::new();
    for spec in specs {
        if said.contains(spec.name.as_str()) {
            continue;
        }
        let Some(value) = value_of(&spec.name) else {
            continue;
        };
        let hidden = spec
            .rules
            .as_ref()
            .and_then(|rules| rules.iter().find(|r| pane_token_rule_matches(r, value)))
            .and_then(|r| r.hide)
            == Some(true);
        if hidden {
            continue;
        }
        said.insert(spec.name.as_str());
        shown.push(value.trim().to_string());
    }
    shown
}
