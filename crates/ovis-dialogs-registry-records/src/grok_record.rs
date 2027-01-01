use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::core_compat::shared::{RecordRequest, cached_regex};
use crate::record::{AgentRecord, DialogShape, OpenRequests, json_lines, json_object};

pub fn grok_dialog_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^┃\s+›\s")
}

pub fn grok_wrap_mark_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"·$")
}

pub fn grok_after_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^[←→] (?:widen|narrow) scope\b")
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GrokRecord;

pub const GROK_RECORD: GrokRecord = GrokRecord;

impl GrokRecord {
    pub fn pending_text(&self, text: &str) -> Option<RecordRequest> {
        let mut calls = OpenRequests::new();
        for entry in json_lines(text) {
            let Some(update) = entry
                .get("params")
                .and_then(json_object)
                .and_then(|p| p.get("update"))
                .and_then(json_object)
            else {
                continue;
            };
            let kind = update.get("sessionUpdate").and_then(Value::as_str);
            if kind == Some("tool_call") {
                if let Some(id) = update.get("toolCallId").and_then(Value::as_str) {
                    let command = update
                        .get("rawInput")
                        .and_then(json_object)
                        .and_then(|raw| raw.get("command"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    calls.open(id, command);
                }
            } else if kind == Some("tool_call_update")
                && update.get("status").and_then(Value::as_str).is_some()
            {
                calls.close(update.get("toolCallId").and_then(Value::as_str));
            } else if kind == Some("user_message_chunk") {
                calls.clear();
            }
        }
        calls.only()
    }

    pub fn dialog_shape(&self) -> DialogShape<'static> {
        DialogShape {
            dialog: grok_dialog_re(),
            wrap_mark: grok_wrap_mark_re(),
            after: grok_after_re(),
            ..Default::default()
        }
    }
}

impl AgentRecord<str> for GrokRecord {
    fn pending(&self, source: &str) -> Option<RecordRequest> {
        self.pending_text(source)
    }

    fn shape(&self) -> DialogShape<'_> {
        self.dialog_shape()
    }
}
