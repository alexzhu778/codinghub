//! Port of `ovis/server/dialogs/copilot-record.ts`.

use std::sync::OnceLock;

use js_blank::js_trim;
use ovis_dialogs_registry_records::record::{
    AgentRecord, DialogShape, OpenRequests, PendingRecordRequest, json_lines, json_object,
};
use regex::Regex;
use serde_json::Value;

use crate::copilot::copilot_root_record;

fn copilot_dialog_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^╭─+╮$").ok()).as_ref()
}

/// Copilot CLI approval-dialog session record parser (`permission.requested` / `permission.completed`).
#[derive(Debug, Clone, Copy, Default)]
pub struct CopilotRecord;

impl AgentRecord for CopilotRecord {
    fn pending(&self, text: &str) -> Option<PendingRecordRequest> {
        let mut requests = OpenRequests::new();
        for entry in json_lines(text) {
            let entry_type = entry.get("type").and_then(Value::as_str);
            let data = entry.get("data").and_then(json_object);
            if entry_type == Some("permission.requested") {
                if let Some(request_id) = data
                    .and_then(|d| d.get("requestId"))
                    .and_then(Value::as_str)
                {
                    let command = data
                        .and_then(|d| d.get("permissionRequest"))
                        .and_then(json_object)
                        .and_then(|pr| pr.get("fullCommandText"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    requests.open(request_id, command);
                }
            } else if entry_type == Some("permission.completed") {
                requests.close(
                    data.and_then(|d| d.get("requestId"))
                        .and_then(Value::as_str),
                );
            } else if entry_type == Some("user.message") {
                requests.clear();
            }
        }
        requests.only()
    }

    fn shape(&self) -> DialogShape<'_> {
        DialogShape {
            dialog: copilot_dialog_re(),
            ..DialogShape::default()
        }
    }
}

/// Copilot CLI `ask_user` tool-call session record parser.
#[derive(Debug, Clone, Copy, Default)]
pub struct CopilotAskRecord;

impl AgentRecord for CopilotAskRecord {
    fn pending(&self, text: &str) -> Option<PendingRecordRequest> {
        let mut calls = OpenRequests::new();
        for entry in json_lines(text) {
            let entry_value = Value::Object(entry);
            if !copilot_root_record(&entry_value)
                || entry_value.get("ephemeral") == Some(&Value::Bool(true))
            {
                continue;
            }
            let Some(entry_map) = entry_value.as_object() else {
                continue;
            };
            let entry_type = entry_map.get("type").and_then(Value::as_str);
            let data = entry_map.get("data").and_then(json_object);
            if entry_type == Some("tool.execution_start")
                && data.and_then(|d| d.get("toolName")).and_then(Value::as_str) == Some("ask_user")
                && let Some(tool_call_id) = data
                    .and_then(|d| d.get("toolCallId"))
                    .and_then(Value::as_str)
                && !is_truthy_json(data.and_then(|d| d.get("parentToolCallId")))
            {
                let args = data.and_then(|d| d.get("arguments")).and_then(json_object);
                let requested_schema = args.and_then(|a| a.get("requestedSchema"));
                let properties = requested_schema
                    .and_then(json_object)
                    .and_then(|s| s.get("properties"))
                    .and_then(json_object);
                let field = properties.and_then(|props| {
                    if props.len() == 1 {
                        props.values().next().and_then(json_object)
                    } else {
                        None
                    }
                });

                let choices: Option<Vec<String>> = if field
                    .and_then(|f| f.get("type"))
                    .and_then(Value::as_str)
                    == Some("string")
                {
                    let f = field;
                    let raw_choices = f
                        .and_then(|m| m.get("enumNames"))
                        .filter(|v| !v.is_null())
                        .or_else(|| f.and_then(|m| m.get("enum")).filter(|v| !v.is_null()));
                    if let Some(val) = raw_choices {
                        extract_string_array(val)
                    } else if let Some(one_of) =
                        f.and_then(|m| m.get("oneOf")).and_then(Value::as_array)
                    {
                        let mut out = Vec::with_capacity(one_of.len());
                        let mut all_strings = !one_of.is_empty();
                        for item in one_of {
                            let obj = json_object(item);
                            let label = obj
                                .and_then(|o| o.get("title"))
                                .filter(|v| !v.is_null())
                                .or_else(|| {
                                    obj.and_then(|o| o.get("const")).filter(|v| !v.is_null())
                                });
                            if let Some(s) = label.and_then(Value::as_str) {
                                out.push(s.to_string());
                            } else {
                                all_strings = false;
                                break;
                            }
                        }
                        all_strings.then_some(out)
                    } else {
                        None
                    }
                } else if requested_schema.is_none() {
                    args.and_then(|a| a.get("choices"))
                        .and_then(extract_string_array)
                } else {
                    None
                };

                let question = args
                    .and_then(|a| a.get("message"))
                    .filter(|v| !v.is_null())
                    .or_else(|| {
                        args.and_then(|a| a.get("question"))
                            .filter(|v| !v.is_null())
                    })
                    .and_then(Value::as_str);

                let command = match (question, choices) {
                    (Some(q), Some(ch)) if !ch.is_empty() => {
                        serde_json::to_string(&(js_trim(q), ch)).ok()
                    }
                    _ => None,
                };
                calls.open(tool_call_id, command);
            } else if entry_type == Some("tool.execution_complete")
                || entry_type == Some("human_response.recorded")
            {
                calls.close(
                    data.and_then(|d| d.get("toolCallId"))
                        .and_then(Value::as_str),
                );
            } else if entry_type == Some("user.message")
                || entry_type == Some("session.abort")
                || entry_type == Some("session.resume")
            {
                calls.clear();
            }
        }
        calls.only()
    }

    fn shape(&self) -> DialogShape<'_> {
        DialogShape::default()
    }
}

fn extract_string_array(value: &Value) -> Option<Vec<String>> {
    let arr = value.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(item.as_str()?.to_string());
    }
    Some(out)
}

/// JavaScript truthiness check for `!data.parentToolCallId`.
fn is_truthy_json(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0 && !v.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// Convenience constructor for [`CopilotRecord`].
#[must_use]
pub const fn copilot_record() -> CopilotRecord {
    CopilotRecord
}

/// Convenience constructor for [`CopilotAskRecord`].
#[must_use]
pub const fn copilot_ask_record() -> CopilotAskRecord {
    CopilotAskRecord
}
