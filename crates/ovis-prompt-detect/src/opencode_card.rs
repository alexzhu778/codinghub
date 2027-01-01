//! OpenCode question-form and permission card detection & construction.
//!
//! Produces exact `prompt.ts` (lines 1241–1352) [`ParsedPrompt`] cards backed by
//! `ovis-opencode-core` and `ovis-dialogs-core`, plus [`OpenCodeFormMeta`] for Crate 4
//! (`ovis-prompt-answer`).

use ovis_dialogs_core::shared::{
    finish_prompt, own, own_vars, CardTextVar, CardWords, HashedOverrides, ParsedPrompt,
    PromptDraft, PromptDraftOption, PromptDraftStep, PromptInternal, PromptKind,
};
use ovis_opencode_core::opencode_prompt::{
    OpenCodeFormAnswerValue, OpenCodeFormFieldOption, OpenCodeFormInfo, OpenCodePromptEntry,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Metadata attached to a parsed `opencode-question` card (`ParsedPrompt.openCodeForm` in `prompt.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCodeFormMeta {
    pub form_id: String,
    pub field_key: String,
    pub step_index: usize,
    pub total_steps: usize,
    pub options: Vec<OpenCodeFormFieldOption>,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub revision: u64,
    pub available: bool,
}

/// Computes the exact JSON identity string used by `prompt.ts` lines 1241–1247 to detect form
/// changes in [`OpenCodePromptEntry::form`].
#[must_use]
pub fn opencode_form_identity(form: &OpenCodeFormInfo) -> String {
    let fields: Vec<Value> = form
        .fields
        .iter()
        .map(|f| {
            let mut obj = Map::new();
            obj.insert("key".to_owned(), Value::String(f.key.clone()));
            obj.insert("type".to_owned(), Value::String(f.field_type.clone()));
            if let Some(ref title) = f.title {
                obj.insert("title".to_owned(), Value::String(title.clone()));
            }
            if let Some(ref desc) = f.description {
                obj.insert("description".to_owned(), Value::String(desc.clone()));
            }
            if let Some(req) = f.required {
                obj.insert("required".to_owned(), Value::Bool(req));
            }
            if let Some(custom) = f.custom {
                obj.insert("custom".to_owned(), Value::Bool(custom));
            }
            if let Some(ref opts) = f.options {
                let arr: Vec<Value> = opts
                    .iter()
                    .map(|o| {
                        let mut m = Map::new();
                        m.insert("value".to_owned(), Value::String(o.value.clone()));
                        m.insert("label".to_owned(), Value::String(o.label.clone()));
                        if let Some(ref d) = o.description {
                            m.insert("description".to_owned(), Value::String(d.clone()));
                        }
                        Value::Object(m)
                    })
                    .collect();
                obj.insert("options".to_owned(), Value::Array(arr));
            }
            Value::Object(obj)
        })
        .collect();
    let mut root = Map::new();
    root.insert("id".to_owned(), Value::String(form.id.clone()));
    root.insert("title".to_owned(), Value::String(form.title.clone()));
    root.insert("fields".to_owned(), Value::Array(fields));
    serde_json::to_string(&Value::Object(root)).unwrap_or_default()
}

/// Updates `state` for `form` and builds the exact `opencode-question` [`ParsedPrompt`] and
/// [`OpenCodeFormMeta`] matching `prompt.ts` lines 1241–1352.
///
/// Returns `None` if `form.fields` is empty.
pub fn build_opencode_form_parsed(
    form: &OpenCodeFormInfo,
    session_id: &str,
    state: &mut OpenCodePromptEntry,
    now_ms: i64,
) -> Option<(ParsedPrompt, OpenCodeFormMeta)> {
    if form.fields.is_empty() {
        return None;
    }
    let identity = opencode_form_identity(form);
    if state.form.as_deref() != Some(identity.as_str()) {
        state.draft = None;
        state.form = Some(identity.clone());
        state.revision += 1;
        state.updated_at = now_ms;
    }

    let step_index = match state.draft.as_ref() {
        Some(draft) if draft.form_id == form.id => draft.step_index.min(form.fields.len() - 1),
        _ => 0,
    };

    let field = form.fields.get(step_index)?;
    let multi_select = field.field_type == "multiselect";
    let raw_options = field.options.as_deref().unwrap_or(&[]);
    let custom_allowed = field.custom == Some(true) || raw_options.is_empty();

    let mut options: Vec<PromptDraftOption>;
    let mut custom_option_index: Option<usize> = None;

    if raw_options.is_empty() {
        options = vec![PromptDraftOption::new(own("Type your answer"), None)];
        custom_option_index = Some(0);
    } else {
        options = raw_options
            .iter()
            .map(|opt| {
                let label = if opt.label.is_empty() {
                    opt.value.clone()
                } else {
                    opt.label.clone()
                };
                PromptDraftOption::new(
                    CardWords::Plain(label),
                    opt.description.clone().map(CardWords::Plain),
                )
            })
            .collect();
        if custom_allowed {
            options.push(PromptDraftOption::new(own("Type your own answer"), None));
            custom_option_index = Some(options.len() - 1);
        }
    }

    let title = match field.title.as_deref().filter(|t| !t.is_empty()) {
        Some(t) if Some(t) != field.description.as_deref() => CardWords::Plain(t.to_owned()),
        _ => {
            if form.title.is_empty() {
                CardWords::Owned(own("Question"))
            } else {
                CardWords::Plain(form.title.clone())
            }
        }
    };

    let question = field
        .description
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| field.title.as_deref().filter(|s| !s.is_empty()))
        .or_else(|| (!form.title.is_empty()).then_some(form.title.as_str()))
        .unwrap_or("")
        .to_owned();

    let steps = (form.fields.len() > 1).then(|| {
        form.fields
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let label = match f.title.as_deref().filter(|t| !t.is_empty()) {
                    Some(t) => CardWords::Plain(t.to_owned()),
                    None => CardWords::Owned(own_vars(
                        "Question {n}",
                        vec![("n", CardTextVar::Num((i + 1) as i64))],
                    )),
                };
                PromptDraftStep {
                    label,
                    answered: i < step_index,
                    current: i == step_index,
                    can_navigate: None,
                }
            })
            .collect()
    });

    let mut default_option_index: Option<usize> = None;
    let mut default_option_indices: Option<Vec<usize>> = None;
    let mut default_custom_text: Option<String> = None;

    if let Some(saved) = state.draft.as_ref().and_then(|d| d.answers.get(&field.key)) {
        match saved {
            OpenCodeFormAnswerValue::Multi(vals) => {
                let indices: Vec<usize> = vals
                    .iter()
                    .filter_map(|val| raw_options.iter().position(|opt| opt.value == *val))
                    .collect();
                default_option_indices = Some(indices);
                if custom_allowed {
                    let custom_joined = vals
                        .iter()
                        .filter(|val| !raw_options.iter().any(|opt| opt.value == **val))
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !custom_joined.is_empty() {
                        default_custom_text = Some(custom_joined);
                    }
                }
            }
            OpenCodeFormAnswerValue::Single(val) => {
                if let Some(idx) = raw_options.iter().position(|opt| opt.value == *val) {
                    default_option_index = Some(idx);
                } else if custom_allowed {
                    default_custom_text = Some(val.clone());
                }
            }
        }
    }

    let draft = PromptDraft {
        kind: PromptKind::Question,
        title,
        question: CardWords::Plain(question),
        body: None,
        options,
        multi_select,
        optional: (field.required == Some(false)).then_some(true),
        custom_option_index,
        steps,
        can_step_back: Some(step_index > 0),
        default_option_index,
        default_option_index_explicit_null: default_option_index.is_none(),
        default_option_indices,
        default_custom_text,
        ..PromptDraft::default()
    };

    let internal = PromptInternal {
        responder: "opencode-question".to_owned(),
        menu_labels: Vec::new(),
        selected_index: 0,
        checked_option_indices: Vec::new(),
        custom_menu_index: custom_option_index,
        reject_with_escape_index: None,
        ..PromptInternal::default()
    };

    let hashed = HashedOverrides {
        call: Some(format!(
            "{session_id}:{identity}:{}:{step_index}",
            field.key
        )),
        ..HashedOverrides::default()
    };

    let parsed = finish_prompt("opencode", draft, internal, hashed);
    let form_meta = OpenCodeFormMeta {
        form_id: form.id.clone(),
        field_key: field.key.clone(),
        step_index,
        total_steps: form.fields.len(),
        options: raw_options.to_vec(),
        session_id: session_id.to_owned(),
        revision: state.revision,
        available: state.available,
    };

    Some((parsed, form_meta))
}
