//! ACP keeper log line parsing and message types (`server/acp/messages.ts`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use ovis_acp_protocol::{AcpOption, AcpToolCall, AcpTurn};

/// A `session/request_permission` the agent asked and nobody answered yet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpApproval {
    pub keeper_id: String,
    pub seq: u64,
    pub raw: String,
    pub session_id: Option<String>,
    pub tool_call: AcpToolCall,
    pub options: Vec<AcpOption>,
}

/// What the agent announced for a tool call earlier in the session.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnouncedToolCall {
    pub kind: Value,
    pub raw_input: Value,
    pub content: Value,
}

/// One numbered log row from the ACP keeper stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub seq: u64,
    pub dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<u64>,
    pub raw: String,
}

/// Parsed JSON-RPC message body from `row.raw`.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub id: Option<Value>,
    pub method: Option<String>,
    pub params: Option<Map<String, Value>>,
    pub result: Option<Map<String, Value>>,
    pub error: Option<Map<String, Value>>,
}

/// Result of parsing one NDJSON line from the keeper socket.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedLine {
    /// Watermark line signaling replay completion and assigning `client` ID.
    Watermark { client: u64 },
    /// A numbered log row with an optional validated JSON-RPC message body.
    Row {
        row: Row,
        message: Option<Box<Message>>,
    },
}

/// Extracts a JSON object map if `value` is an object (delegated to `ovis-acp-protocol`).
#[must_use]
pub fn record(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(ovis_acp_protocol::messages::record)
}

/// Extracts a string slice if `value` is a JSON string (delegated to `ovis-acp-protocol`).
#[must_use]
pub fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(ovis_acp_protocol::messages::text)
}

fn f64_to_u64(v: f64) -> Option<u64> {
    if v.is_finite() && v >= 0.0 && v.fract() == 0.0 && v <= u64::MAX as f64 {
        Some(v as u64)
    } else {
        None
    }
}

/// Parses a single NDJSON line from the ACP keeper stream (`parseLine` in TS),
/// delegated to the canonical `ovis-acp-protocol` parser.
#[must_use]
pub fn parse_line(line: &str) -> Option<ParsedLine> {
    match ovis_acp_protocol::messages::parse_line(line)? {
        ovis_acp_protocol::messages::ParsedLine::Client { client } => {
            Some(ParsedLine::Watermark {
                client: f64_to_u64(client)?,
            })
        }
        ovis_acp_protocol::messages::ParsedLine::Row { row, message } => {
            let seq = f64_to_u64(row.seq)?;
            let ts = row
                .ts
                .filter(|&v| v.is_finite() && v.fract() == 0.0 && v >= i64::MIN as f64 && v <= i64::MAX as f64)
                .map(|v| v as i64);
            let client = row.client.and_then(f64_to_u64);
            let msg = message.map(|body| {
                Box::new(Message {
                    id: body.get("id").cloned(),
                    method: body
                        .get("method")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    params: body.get("params").and_then(Value::as_object).cloned(),
                    result: body.get("result").and_then(Value::as_object).cloned(),
                    error: body.get("error").and_then(Value::as_object).cloned(),
                })
            });
            Some(ParsedLine::Row {
                row: Row {
                    seq,
                    dir: row.dir,
                    ts,
                    client,
                    raw: row.raw,
                },
                message: msg,
            })
        }
    }
}

/// Builds an [`AcpApproval`] from a permission request row, filling missing tool-call fields
/// from an earlier `tool_call` announcement (`approval` in TS), delegated to `ovis-acp-protocol`.
#[must_use]
pub fn build_approval(
    row: &Row,
    keeper_id: &str,
    params: &Map<String, Value>,
    announced: Option<&AnnouncedToolCall>,
) -> AcpApproval {
    let proto_row = ovis_acp_protocol::messages::Row {
        seq: row.seq as f64,
        dir: row.dir.clone(),
        ts: row.ts.map(|v| v as f64),
        client: row.client.map(|v| v as f64),
        raw: row.raw.clone(),
    };
    let proto_announced = announced.map(|a| ovis_acp_protocol::messages::AnnouncedToolCall {
        kind: if a.kind.is_null() {
            None
        } else {
            Some(a.kind.clone())
        },
        raw_input: if a.raw_input.is_null() {
            None
        } else {
            Some(a.raw_input.clone())
        },
        content: if a.content.is_null() {
            None
        } else {
            Some(a.content.clone())
        },
    });
    let built = ovis_acp_protocol::messages::approval(
        &proto_row,
        keeper_id,
        params,
        proto_announced.as_ref(),
    );
    AcpApproval {
        keeper_id: built.keeper_id,
        seq: row.seq,
        raw: built.raw,
        session_id: built.session_id,
        tool_call: built.tool_call,
        options: built.options,
    }
}
