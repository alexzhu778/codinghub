//! Port of `server/approvals/codex-models.ts`.
//!
//! Parses a single page of Codex app-server's `model/list` response, filtering
//! hidden models and marking each model's default reasoning effort.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::js_blank::is_js_blank;
use crate::types::PaneModelEffort;

/// One model entry offered by a Codex app server (`CodexModel extends PaneModelChoice`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexModel {
    pub id: String,
    pub label: String,
    pub efforts: Vec<PaneModelEffort>,
}

/// One parsed page of `model/list`: visible models and optional pagination cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexModelPage {
    pub models: Vec<CodexModel>,
    pub next: Option<String>,
}

/// Returns the untrimmed string if `value` is a non-blank string under JS whitespace rules.
#[must_use]
fn text(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    (!is_js_blank(s)).then(|| s.to_owned())
}

/// One page of `model/list`: its models and the cursor of the next page, or `None` for another shape.
#[must_use]
pub fn model_page(result: &Value) -> Option<CodexModelPage> {
    let map = result.as_object()?;
    let data = map.get("data")?.as_array()?;

    let mut models = Vec::new();
    for entry in data {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if obj.get("hidden") == Some(&Value::Bool(true)) {
            continue;
        }
        let Some(id) = text(obj.get("model")).or_else(|| text(obj.get("id"))) else {
            continue;
        };

        let default_effort = obj.get("defaultReasoningEffort").and_then(Value::as_str);
        let efforts = match obj
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
        {
            Some(list) => list
                .iter()
                .filter_map(|option| {
                    let opt_obj = option.as_object()?;
                    let effort = text(opt_obj.get("reasoningEffort"))?;
                    let default = (default_effort == Some(effort.as_str())).then_some(true);
                    Some(PaneModelEffort {
                        id: effort.clone(),
                        label: effort,
                        default,
                    })
                })
                .collect(),
            None => Vec::new(),
        };

        let label = text(obj.get("displayName")).unwrap_or_else(|| id.clone());
        models.push(CodexModel { id, label, efforts });
    }

    Some(CodexModelPage {
        models,
        next: text(map.get("nextCursor")),
    })
}
