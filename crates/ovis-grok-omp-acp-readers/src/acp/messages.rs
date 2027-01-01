//! ACP archive row parsing (`server/acp/messages.ts`).

use crate::json_order::{JsonObject, JsonValue};
use serde::{Deserialize, Serialize};

/// One archive row envelope from `archive.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub seq: i64,
    pub dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<i64>,
    pub raw: String,
}

/// Parsed JSON-RPC message body inside `Row::raw`.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub body: JsonObject,
}

impl Message {
    /// Returns the `id` field as string if it is a JSON string.
    #[must_use]
    pub fn id_str(&self) -> Option<&str> {
        self.body.get("id").and_then(JsonValue::as_str)
    }

    /// Returns the `method` field as string if present and a JSON string.
    #[must_use]
    pub fn method_str(&self) -> Option<&str> {
        self.body.get("method").and_then(JsonValue::as_str)
    }

    /// Returns true if `method` key is absent or null/undefined.
    #[must_use]
    pub fn has_no_method(&self) -> bool {
        !self.body.contains_key("method")
    }

    /// Returns the `params` object if present and a JSON object.
    #[must_use]
    pub fn params(&self) -> Option<&JsonObject> {
        self.body.get("params").and_then(JsonValue::as_object)
    }

    /// Returns the `result` object if present and a JSON object.
    #[must_use]
    pub fn result(&self) -> Option<&JsonObject> {
        self.body.get("result").and_then(JsonValue::as_object)
    }

    /// Returns true if `error` is present and truthy (not null/false).
    #[must_use]
    pub fn has_error(&self) -> bool {
        match self.body.get("error") {
            None | Some(JsonValue::Null) | Some(JsonValue::Bool(false)) => false,
            Some(JsonValue::String(s)) => !s.is_empty(),
            Some(JsonValue::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
            Some(_) => true,
        }
    }
}

/// An archive entry consisting of a row and its optional validated message.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub row: Row,
    pub message: Option<Message>,
}

/// Result of parsing a single line of an ACP archive (`parseLine`).
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedLine {
    Client { client: i64 },
    Entry(Entry),
}

/// Parses one line of an ACP archive (`server/acp/messages.ts` `parseLine`),
/// delegated to the canonical `ovis-acp-protocol` parser.
#[must_use]
pub fn parse_line(line: &str) -> Option<ParsedLine> {
    match ovis_acp_protocol::messages::parse_line(line)? {
        ovis_acp_protocol::messages::ParsedLine::Client { client } => {
            if !client.is_finite() || client.fract() != 0.0 {
                return None;
            }
            Some(ParsedLine::Client {
                client: client as i64,
            })
        }
        ovis_acp_protocol::messages::ParsedLine::Row { row, message } => {
            if !row.seq.is_finite() || row.seq.fract() != 0.0 {
                return None;
            }
            let client = row
                .client
                .filter(|c| c.is_finite() && c.fract() == 0.0)
                .map(|c| c as i64);
            let msg = message.and_then(|_| {
                serde_json::from_str::<JsonValue>(&row.raw)
                    .ok()
                    .and_then(|v| match v {
                        JsonValue::Object(map) => Some(Message { body: map }),
                        _ => None,
                    })
            });
            Some(ParsedLine::Entry(Entry {
                row: Row {
                    seq: row.seq as i64,
                    dir: row.dir,
                    ts: row.ts,
                    client,
                    raw: row.raw,
                },
                message: msg,
            }))
        }
    }
}
