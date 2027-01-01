use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

/// One option of a permission request, as the agent offered it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpToolCall {
    pub title: Option<String>,
    pub kind: Option<String>,
    pub raw_input: Value,
    pub content: Value,
}

/// A `session/request_permission` the agent asked and nobody answered yet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpApproval {
    pub keeper_id: String,
    pub seq: f64,
    pub raw: String,
    pub session_id: Option<String>,
    pub tool_call: AcpToolCall,
    pub options: Vec<AcpOption>,
}

/// The last `session/prompt` any client sent: running until the agent answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpTurn {
    pub running: bool,
    pub stop_reason: Option<String>,
    pub text: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub seq: f64,
    pub dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<f64>,
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ParsedLine {
    Client {
        client: f64,
    },
    Row {
        row: Row,
        message: Option<Map<String, Value>>,
    },
}

/// What the agent announced for a tool call earlier in the session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnouncedToolCall {
    #[serde(default)]
    pub kind: Option<Value>,
    #[serde(default)]
    pub raw_input: Option<Value>,
    #[serde(default)]
    pub content: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum KeeperError {
    #[error("{message}")]
    Request { code: f64, message: String },
    #[error("the connection to the ACP keeper ended")]
    Disconnected,
}

pub fn record(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

pub fn text(value: &Value) -> Option<&str> {
    value.as_str()
}

fn parse_options(value: Option<&Value>) -> Vec<AcpOption> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in items {
        let Some(option) = record(entry) else {
            continue;
        };
        let option_id = option.get("optionId").and_then(text);
        let name = option.get("name").and_then(text);
        let kind = option.get("kind").and_then(text);
        if let (Some(option_id), Some(name), Some(kind)) = (option_id, name, kind) {
            out.push(AcpOption {
                option_id: option_id.to_owned(),
                name: name.to_owned(),
                kind: kind.to_owned(),
            });
        }
    }
    out
}

fn valid_message(body: &Map<String, Value>) -> bool {
    if let Some(method_val) = body.get("method") {
        if !method_val.is_string() {
            return false;
        }
    }
    if body.get("method").and_then(Value::as_str) != Some("session/update") {
        return true;
    }
    let update = body
        .get("params")
        .and_then(record)
        .and_then(|params| params.get("update"))
        .and_then(record);
    let Some(update) = update else {
        return false;
    };
    let Some(session_update) = update.get("sessionUpdate").and_then(Value::as_str) else {
        return false;
    };
    let nullable = session_update == "tool_call_update";
    for key in ["kind", "status"] {
        if let Some(val) = update.get(key) {
            if !(val.is_string() || nullable && val.is_null()) {
                return false;
            }
        }
    }
    match update.get("content") {
        Some(Value::Array(blocks)) => blocks.iter().all(valid_content_block),
        Some(single) => valid_content_block(single),
        None => true,
    }
}

fn valid_content_block(value: &Value) -> bool {
    let Some(block) = record(value) else {
        return true;
    };
    match block.get("type") {
        None => true,
        Some(v) => v.is_string(),
    }
}

pub fn parse_line(line: &str) -> Option<ParsedLine> {
    let parsed: Value = serde_json::from_str(line).ok()?;
    let object = record(&parsed)?;
    if let (Some(through), Some(client)) = (
        object.get("through").and_then(Value::as_f64),
        object.get("client").and_then(Value::as_f64),
    ) {
        let _ = through;
        return Some(ParsedLine::Client { client });
    }
    let seq = object.get("seq").and_then(Value::as_f64)?;
    let dir = object.get("dir").and_then(Value::as_str)?;
    let raw = object.get("raw").and_then(Value::as_str)?;
    let ts = object.get("ts").and_then(Value::as_f64);
    let client = object.get("client").and_then(Value::as_f64);

    let body = serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        });
    let message = body.filter(valid_message);

    Some(ParsedLine::Row {
        row: Row {
            seq,
            dir: dir.to_owned(),
            ts,
            client,
            raw: raw.to_owned(),
        },
        message,
    })
}

fn non_null(v: Option<&Value>) -> Option<&Value> {
    v.filter(|val| !val.is_null())
}

pub fn approval(
    row: &Row,
    keeper_id: &str,
    params: &Map<String, Value>,
    announced: Option<&AnnouncedToolCall>,
) -> AcpApproval {
    let empty = Map::new();
    let tool_call = params.get("toolCall").and_then(record).unwrap_or(&empty);
    let kind_val = non_null(tool_call.get("kind"))
        .or_else(|| announced.and_then(|a| non_null(a.kind.as_ref())));
    let raw_input = non_null(tool_call.get("rawInput"))
        .or_else(|| announced.and_then(|a| non_null(a.raw_input.as_ref())))
        .cloned()
        .unwrap_or(Value::Null);
    let content = non_null(tool_call.get("content"))
        .or_else(|| announced.and_then(|a| non_null(a.content.as_ref())))
        .cloned()
        .unwrap_or(Value::Null);

    AcpApproval {
        keeper_id: keeper_id.to_owned(),
        seq: row.seq,
        raw: row.raw.clone(),
        session_id: params
            .get("sessionId")
            .and_then(text)
            .map(ToOwned::to_owned),
        tool_call: AcpToolCall {
            title: tool_call.get("title").and_then(text).map(ToOwned::to_owned),
            kind: kind_val.and_then(text).map(ToOwned::to_owned),
            raw_input,
            content,
        },
        options: parse_options(params.get("options")),
    }
}
