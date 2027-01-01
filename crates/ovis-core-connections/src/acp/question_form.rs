//! Structured elicitation question-form validation (`server/acp/question-form.ts`).
//!
//! Pruned to the 9 supported engines: `claude`, `codex`, `opencode`, `agy` (unsupported `gjc` removed).

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::js_blank::{is_js_whitespace, js_trim};

/// One selectable option in a [`QuestionField`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionChoice {
    pub label: String,
    pub value: String,
    pub description: Option<String>,
}

/// One validated question step inside an elicitation form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionField {
    pub key: String,
    pub prompt: String,
    pub choices: Vec<QuestionChoice>,
    pub multiple: bool,
    pub custom: Option<String>,
    pub optional: bool,
}

/// Target audience of a validated question form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionAudience {
    Person,
    Parent,
}

/// Validated elicitation form result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedQuestionForm {
    pub audience: QuestionAudience,
    pub fields: Vec<QuestionField>,
}

/// Returns `true` if `harness` supports structured question forms within the 9-engine allowlist.
#[must_use]
pub fn has_question_forms(harness: &str) -> bool {
    matches!(harness, "claude" | "codex" | "opencode" | "agy")
}

static DISALLOWED_UNICODE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").ok());

static FIELD_KEY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.\-]{1,128}$").ok());

/// Returns `true` if `text` is safe to render in a card/prompt (`showable` in `server/approvals/hub.ts`).
#[must_use]
pub fn showable(text: &str) -> bool {
    if let Some(re) = DISALLOWED_UNICODE.as_ref() {
        for ch in text.chars() {
            if ch != '\n' && ch != '\t' {
                let mut buf = [0u8; 4];
                if re.is_match(ch.encode_utf8(&mut buf)) {
                    return false;
                }
            }
        }
    }

    // Disallow 40+ consecutive non-newline JS whitespace characters.
    let mut run = 0usize;
    for ch in text.chars() {
        if ch != '\n' && is_js_whitespace(ch) {
            run += 1;
            if run >= 40 {
                return false;
            }
        } else {
            run = 0;
        }
    }

    // Disallow 3 consecutive blank lines (`(?:^|\n)(?:[^\S\n]*\n){3}`).
    let mut consecutive_blank_lines = 0usize;
    let mut line_has_non_ws = false;
    for ch in text.chars() {
        if ch == '\n' {
            if !line_has_non_ws {
                consecutive_blank_lines += 1;
                if consecutive_blank_lines >= 3 {
                    return false;
                }
            } else {
                consecutive_blank_lines = 0;
            }
            line_has_non_ws = false;
        } else if !is_js_whitespace(ch) {
            line_has_non_ws = true;
        }
    }

    true
}

fn words(val: Option<&Value>) -> Option<&str> {
    let s = val?.as_str()?;
    if js_trim(s).is_empty() || s.len() > 4096 || !showable(s) {
        return None;
    }
    Some(s)
}

fn cmp_numeric_en(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();
    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(&ca), Some(&cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(&c) = ia.peek() {
                    if c.is_ascii_digit() {
                        na.push(c);
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut nb = String::new();
                while let Some(&c) = ib.peek() {
                    if c.is_ascii_digit() {
                        nb.push(c);
                        ib.next();
                    } else {
                        break;
                    }
                }
                let sa = na.trim_start_matches('0');
                let sb = nb.trim_start_matches('0');
                let ord = sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(&ca), Some(&cb)) => {
                let ord = ca
                    .to_ascii_lowercase()
                    .cmp(&cb.to_ascii_lowercase())
                    .then_with(|| ca.cmp(&cb));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
                ia.next();
                ib.next();
            }
        }
    }
}

/// Validates an `elicitation/create` params object into a [`ValidatedQuestionForm`].
#[must_use]
pub fn question_form(harness: &str, params: &Map<String, Value>) -> Option<ValidatedQuestionForm> {
    if !has_question_forms(harness) {
        return None;
    }
    if params.get("mode").and_then(Value::as_str) != Some("form") {
        return None;
    }
    let message = words(params.get("message"))?;
    let schema = params.get("requestedSchema")?.as_object()?;
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return None;
    }
    let properties = schema.get("properties")?.as_object()?;
    let mut entries: Vec<(&String, &Value)> = properties.iter().collect();
    if entries.is_empty() || entries.len() > 32 {
        return None;
    }

    let tool_call_id_is_null_or_missing = params.get("toolCallId").is_none_or(Value::is_null);
    let model_choice = harness == "claude"
        && tool_call_id_is_null_or_missing
        && entries.len() == 1
        && entries[0].0 == "choice";
    if !model_choice && words(params.get("toolCallId")).is_none() {
        return None;
    }

    let person_only = model_choice
        || (harness == "claude"
            && params
                .get("toolCallId")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with("confirm_")));

    if matches!(harness, "claude" | "opencode" | "agy") {
        entries.sort_by(|(a, _), (b, _)| cmp_numeric_en(a, b));
    }

    let mut required_set: HashSet<&str> = HashSet::new();
    if let Some(req_val) = schema.get("required") {
        let req_arr = req_val.as_array()?;
        for k in req_arr {
            let ks = k.as_str()?;
            if !properties.contains_key(ks) {
                return None;
            }
            required_set.insert(ks);
        }
    }

    let key_re = FIELD_KEY_RE.as_ref()?;
    let mut fields: Vec<QuestionField> = Vec::new();
    let mut consumed: HashSet<String> = HashSet::new();

    for &(key, field_val) in &entries {
        let field = field_val.as_object()?;
        if !key_re.is_match(key) {
            return None;
        }
        let codex = field
            .get("_meta")
            .and_then(Value::as_object)
            .and_then(|m| m.get("codex"))
            .and_then(Value::as_object);

        if harness == "codex" {
            if codex.and_then(|c| c.get("role")).and_then(Value::as_str) == Some("user_note") {
                continue;
            }
        } else {
            let suffix = if harness == "agy" {
                "_other"
            } else {
                "_custom"
            };
            if key.ends_with(suffix) {
                continue;
            }
        }

        let custom_key: Option<String>;
        let prompt_str: &str;
        match harness {
            "claude" => {
                if !model_choice && key != &format!("question_{}", fields.len()) {
                    return None;
                }
                prompt_str = match field.get("description") {
                    Some(v) if !v.is_null() => words(Some(v))?,
                    _ => message,
                };
                custom_key = Some(format!("{key}_custom"));
            }
            "opencode" => {
                if key != &format!("q{}", fields.len()) {
                    return None;
                }
                prompt_str = words(field.get("description"))?;
                custom_key = Some(format!("{key}_custom"));
            }
            "agy" => {
                if key != &format!("q{}", fields.len() + 1) {
                    return None;
                }
                prompt_str = words(field.get("title"))?;
                custom_key = Some(format!("{key}_other"));
            }
            "codex" => {
                let c = codex?;
                if c.get("isSecret").and_then(Value::as_bool) != Some(false)
                    || !c.get("isOther").is_some_and(Value::is_boolean)
                {
                    return None;
                }
                let p_codex = params
                    .get("_meta")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("codex"))
                    .and_then(Value::as_object)?;
                if !p_codex.contains_key("autoResolutionMs") {
                    return None;
                }
                prompt_str = words(field.get("title"))?;
                custom_key = entries
                    .iter()
                    .find(|(_, f)| {
                        f.as_object()
                            .and_then(|o| o.get("_meta"))
                            .and_then(Value::as_object)
                            .and_then(|m| m.get("codex"))
                            .and_then(Value::as_object)
                            .is_some_and(|fc| {
                                fc.get("role").and_then(Value::as_str) == Some("user_note")
                                    && fc.get("isSecret").and_then(Value::as_bool) == Some(false)
                                    && fc.get("questionId").and_then(Value::as_str)
                                        == Some(key.as_str())
                            })
                    })
                    .map(|(k, _)| (*k).clone());
            }
            _ => return None,
        }

        let multiple = field.get("type").and_then(Value::as_str) == Some("array");
        let options = if multiple {
            field
                .get("items")
                .and_then(Value::as_object)
                .and_then(|i| i.get("anyOf"))
        } else {
            field.get("oneOf")
        };
        let free_text = harness == "codex";
        if (!multiple && field.get("type").and_then(Value::as_str) != Some("string"))
            || (options.is_none() && (multiple || !free_text))
        {
            return None;
        }
        let mut choices = Vec::new();
        if let Some(opt_val) = options {
            let opt_arr = opt_val.as_array()?;
            if opt_arr.is_empty() || opt_arr.len() > 32 {
                return None;
            }
            for opt in opt_arr {
                let opt_obj = opt.as_object()?;
                let val_str = words(opt_obj.get("const"))?;
                let title_str = words(opt_obj.get("title"))?;
                let desc_str = match opt_obj.get("description") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(words(Some(v))?.to_owned()),
                };
                choices.push(QuestionChoice {
                    value: val_str.to_owned(),
                    label: title_str.to_owned(),
                    description: desc_str,
                });
            }
        }

        consumed.insert(key.clone());
        let mut custom = if choices.is_empty() {
            Some(key.clone())
        } else {
            None
        };
        if let Some(ck) = custom_key
            && let Some(other) = properties.get(&ck)
        {
            let other_obj = other.as_object()?;
            if other_obj.get("type").and_then(Value::as_str) != Some("string") {
                return None;
            }
            consumed.insert(ck.clone());
            custom = Some(ck);
        }

        fields.push(QuestionField {
            key: key.clone(),
            prompt: prompt_str.to_owned(),
            choices,
            multiple,
            custom,
            optional: harness == "claude" && !person_only && !required_set.contains(key.as_str()),
        });
    }

    if !fields.is_empty() && consumed.len() == entries.len() {
        Some(ValidatedQuestionForm {
            audience: if person_only {
                QuestionAudience::Person
            } else {
                QuestionAudience::Parent
            },
            fields,
        })
    } else {
        None
    }
}
