use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::js_blank::{is_js_blank, is_js_whitespace};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedOption {
    pub label: String,
    pub description: Option<String>,
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedQuestion {
    pub header: Option<String>,
    pub question: String,
    pub multi: bool,
    pub recommended: Option<usize>,
    pub options: Vec<AskedOption>,
}

fn is_ask_tool(tool: &str) -> bool {
    matches!(
        tool,
        "ask"
            | "ask_user"
            | "ask_user_question"
            | "request_user_input"
            | "AskUserQuestion"
            | "ask_question"
    )
}

fn optional_text(value: Option<&Value>) -> Option<Option<&str>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.as_str())),
        _ => None,
    }
}

/// Strip leading `^\(recommended\)\s+` (ASCII case-insensitive, JS whitespace).
fn strip_recommended_prefix(s: &str) -> &str {
    const PREFIX: &str = "(recommended)";
    if s.len() <= PREFIX.len() {
        return s;
    }
    if let Some(head) = s.get(..PREFIX.len())
        && head.eq_ignore_ascii_case(PREFIX)
    {
        let rest = &s[PREFIX.len()..];
        let trimmed = rest.trim_start_matches(is_js_whitespace);
        if trimmed.len() < rest.len() {
            return trimmed;
        }
    }
    s
}

/// A question tool's questions, or `None` for another tool or arguments not in a shape it asks with.
#[must_use]
pub fn asked_questions(tool: &str, args: &Value) -> Option<Vec<AskedQuestion>> {
    if !is_ask_tool(tool) {
        return None;
    }
    let input = args.as_object()?;

    if tool == "ask_user" {
        let question = input.get("question")?.as_str()?;
        if is_js_blank(question) {
            return None;
        }
        let mut options = Vec::new();
        if let Some(choices_val) = input.get("choices") {
            let choices = choices_val.as_array()?;
            for choice in choices {
                let label = choice.as_str()?;
                if is_js_blank(label) {
                    return None;
                }
                options.push(AskedOption {
                    label: label.to_string(),
                    description: None,
                    preview: None,
                });
            }
        }
        return Some(vec![AskedQuestion {
            header: None,
            question: question.to_string(),
            multi: false,
            recommended: None,
            options,
        }]);
    }

    let questions = input.get("questions")?.as_array()?;
    if questions.is_empty() {
        return None;
    }

    let mut asked = Vec::with_capacity(questions.len());
    for value in questions {
        let q = value.as_object()?;
        let question_text = q.get("question")?.as_str()?;
        if is_js_blank(question_text) {
            return None;
        }
        let header_opt = optional_text(q.get("header"))?;
        let raw_options: &[Value] = match q.get("options") {
            None | Some(Value::Null) => &[],
            Some(Value::Array(arr)) => arr.as_slice(),
            _ => return None,
        };

        let mut options = Vec::with_capacity(raw_options.len());
        let mut recommended_index: Option<usize> = None;

        for item in raw_options {
            if tool == "ask_question"
                && let Some(item_str) = item.as_str()
            {
                let label = strip_recommended_prefix(item_str);
                if is_js_blank(label) {
                    return None;
                }
                if label.len() != item_str.len() && recommended_index.is_none() {
                    recommended_index = Some(options.len());
                }
                options.push(AskedOption {
                    label: label.to_string(),
                    description: None,
                    preview: None,
                });
                continue;
            }
            let opt = item.as_object()?;
            let label = opt.get("label")?.as_str()?;
            if is_js_blank(label) {
                return None;
            }
            let description = optional_text(opt.get("description"))?
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let preview = optional_text(opt.get("preview"))?
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            options.push(AskedOption {
                label: label.to_string(),
                description,
                preview,
            });
        }

        let multi = q.get("multi").and_then(Value::as_bool) == Some(true)
            || q.get("multiSelect").and_then(Value::as_bool) == Some(true)
            || q.get("is_multi_select").and_then(Value::as_bool) == Some(true);

        let explicit_rec = q.get("recommended").and_then(|v| {
            if let Some(n) = v.as_u64() {
                usize::try_from(n).ok().filter(|&idx| idx < options.len())
            } else if let Some(f) = v.as_f64() {
                if f.is_finite() && f.fract() == 0.0 && f >= 0.0 {
                    let idx = f as usize;
                    if idx < options.len() { Some(idx) } else { None }
                } else {
                    None
                }
            } else {
                None
            }
        });

        asked.push(AskedQuestion {
            header: header_opt.filter(|s| !s.is_empty()).map(str::to_string),
            question: question_text.to_string(),
            multi,
            recommended: explicit_rec.or(recommended_index),
            options,
        });
    }

    Some(asked)
}
