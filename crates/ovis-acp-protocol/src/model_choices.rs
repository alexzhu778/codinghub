use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::messages::{record, text};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneModelChoice {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectOption {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    pub choices: Vec<PaneModelChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelects {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<SelectOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<SelectOption>,
}

/// A select's options, its groups (ACP `SessionConfigSelectGroup`) flattened.
pub fn choices(options: &Value) -> Vec<PaneModelChoice> {
    let Some(items) = options.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in items {
        let Some(option) = record(entry) else {
            continue;
        };
        if let Some(nested @ Value::Array(_)) = option.get("options") {
            out.extend(choices(nested));
            continue;
        }
        if let Some(id) = option.get("value").and_then(text) {
            let label = option.get("name").and_then(text).unwrap_or(id);
            out.push(PaneModelChoice {
                id: id.to_owned(),
                label: label.to_owned(),
            });
        }
    }
    out
}

pub fn select_option(value: &Value) -> Option<SelectOption> {
    let option = record(value)?;
    let id = option.get("id").and_then(text)?;
    if let Some(ty) = option.get("type") {
        if ty.as_str() != Some("select") {
            return None;
        }
    }
    let category = option.get("category").and_then(text).map(ToOwned::to_owned);
    let current = option
        .get("currentValue")
        .and_then(text)
        .map(ToOwned::to_owned);
    let opts = option.get("options").map(choices).unwrap_or_default();
    Some(SelectOption {
        id: id.to_owned(),
        category,
        current,
        choices: opts,
    })
}

pub fn model_selects(config_options: Option<&[Value]>) -> ModelSelects {
    let options: Vec<SelectOption> = config_options
        .unwrap_or(&[])
        .iter()
        .filter_map(select_option)
        .collect();
    let model = options
        .iter()
        .find(|o| o.category.as_deref() == Some("model"))
        .cloned();
    let effort = options
        .iter()
        .find(|o| o.category.as_deref() == Some("thought_level"))
        .cloned();
    ModelSelects { model, effort }
}

pub fn listed_models(models: Option<&[Value]>) -> Vec<PaneModelChoice> {
    let Some(items) = models else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in items {
        let Some(model) = record(entry) else {
            continue;
        };
        if let Some(id) = model.get("modelId").and_then(text) {
            let label = model.get("name").and_then(text).unwrap_or(id);
            out.push(PaneModelChoice {
                id: id.to_owned(),
                label: label.to_owned(),
            });
        }
    }
    out
}
