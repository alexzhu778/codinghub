//! Port of `ovis/server/dialogs/muse-record.ts`.
//!
//! Extracts pending shell command approval requests from Muse Code's `session.jsonl` record.

use std::sync::OnceLock;

use ovis_dialogs_registry_records::core_compat::shared::{RecordRequest, cached_regex};
use ovis_dialogs_registry_records::record::{
    AgentRecord, DialogShape, OpenRequests, json_lines, json_object,
};
use regex::Regex;
use serde_json::Value;

#[must_use]
pub fn muse_dialog_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^Would you like to run the following command\?$")
}

#[must_use]
pub fn muse_lead_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^\$ ")
}

#[must_use]
pub fn muse_after_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^Stage [0-9]+/[0-9]+$")
}

/// Muse Code's session record approval reader.
#[derive(Debug, Clone, Copy, Default)]
pub struct MuseRecord;

pub const MUSE_RECORD: MuseRecord = MuseRecord;

impl MuseRecord {
    /// Parses a Muse `session.jsonl` text and returns the single pending shell approval, if any.
    #[must_use]
    pub fn pending_text(&self, text: &str) -> Option<RecordRequest> {
        let mut approvals = OpenRequests::new();
        for entry in json_lines(text) {
            let payload_type = entry.get("payload_type").and_then(Value::as_str);
            let payload = entry.get("payload").and_then(json_object);
            let event = payload.and_then(|p| p.get("event")).and_then(json_object);
            if payload_type == Some("approval_wait.effect.terminal") {
                let pending_id = payload
                    .and_then(|p| p.get("record"))
                    .and_then(json_object)
                    .and_then(|r| r.get("pending_action_id"))
                    .and_then(Value::as_str);
                approvals.close(pending_id);
            }
            if payload_type != Some("runtime.session") {
                continue;
            }
            let Some(event) = event else {
                continue;
            };
            let event_kind = event.get("kind").and_then(Value::as_str);
            if payload.and_then(|p| p.get("kind")).and_then(Value::as_str) == Some("approval")
                && event_kind == Some("requested")
                && let Some(id) = event.get("pending_action_id").and_then(Value::as_str)
            {
                let subject = event.get("approval_subject").and_then(json_object);
                let command = subject
                    .filter(|s| s.get("kind").and_then(Value::as_str) == Some("shell_command"))
                    .and_then(|s| s.get("raw_command"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                approvals.open(id, command);
            } else if event_kind == Some("decision_applied") {
                approvals.close(event.get("pending_action_id").and_then(Value::as_str));
            }
        }
        approvals.only()
    }

    /// Returns the screen dialog shape for Muse's shell approval prompt.
    #[must_use]
    pub fn dialog_shape(&self) -> DialogShape<'static> {
        DialogShape {
            dialog: muse_dialog_re(),
            lead: muse_lead_re(),
            after: muse_after_re(),
            ..Default::default()
        }
    }
}

impl AgentRecord<str> for MuseRecord {
    fn pending(&self, source: &str) -> Option<RecordRequest> {
        self.pending_text(source)
    }

    fn shape(&self) -> DialogShape<'_> {
        self.dialog_shape()
    }
}
