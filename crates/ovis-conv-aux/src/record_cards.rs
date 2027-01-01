use ovis_copilot_reader::{CopilotAskRecord, CopilotRecord, copilot_ask_record, copilot_record};
use ovis_devin_muse_pack::MUSE_RECORD;
use ovis_dialogs_core::shared::{InteractivePrompt, ParsedPrompt, RecordRequest, public_prompt};
use ovis_dialogs_registry_records::agy_record::{AGY_RECORD, AgyPendingStep};
use ovis_dialogs_registry_records::grok_record::GROK_RECORD;
use ovis_dialogs_registry_records::record::{AgentRecord, DialogShape, command_cut, with_record};

const COPILOT_REC: CopilotRecord = copilot_record();
const COPILOT_ASK_REC: CopilotAskRecord = copilot_ask_record();
use serde::{Deserialize, Serialize};

use crate::conversation_monitor::NativeTranscript;
use crate::error::{ConvAuxError, Result};

/// Default settle window in milliseconds when waiting for a record request to close.
pub const SETTLE_MS: u64 = 1_000;
/// Polling interval in milliseconds within [`record_settled`].
pub const LOOK_MS: u64 = 100;

/// What the record says of a request after its card's key was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordOutcome {
    Closed,
    Open,
    Unread,
}

/// Injectable I/O host for reading record-backed approval requests (supported engines: `grok`, `agy`).
pub trait RecordCardsHost {
    /// Resolves the pane's native transcript.
    fn pane_transcript(&mut self, pane_id: &str) -> Result<NativeTranscript>;
    /// Fallback held-open transcript lookup for Grok when `pane_transcript` is unavailable.
    fn grok_held_transcript(&mut self, _pane_id: &str) -> Result<Option<String>> {
        Ok(None)
    }
    /// Reads the tail lines of a session file.
    fn record_tail(&mut self, path: &str) -> Result<String>;
    /// Reads pending Agy approval steps from an Agy conversation database.
    fn agy_pending_steps(&mut self, path: &str) -> Result<Vec<AgyPendingStep>>;
}

/// Names a request by the record it was read from, so the same call ID in another session is distinct.
#[must_use]
pub fn within(record: &str, request: Option<RecordRequest>) -> Option<RecordRequest> {
    request.map(|mut req| {
        req.id = format!("{record}\0{}", req.id);
        req
    })
}

/// Returns the dialog shape for a supported record-backed agent (`grok`, `agy`, `copilot`, `muse`).
#[must_use]
pub fn record_for(agent: &str) -> Option<DialogShape<'static>> {
    match agent {
        "grok" => Some(GROK_RECORD.dialog_shape()),
        "agy" => Some(AGY_RECORD.dialog_shape()),
        "copilot" => Some(COPILOT_REC.shape()),
        "copilot-question" => Some(COPILOT_ASK_REC.shape()),
        "muse" => Some(MUSE_RECORD.dialog_shape()),
        _ => None,
    }
}

fn is_transient_record_error(err: &ConvAuxError) -> bool {
    match err {
        ConvAuxError::ConversationUnavailable(_)
        | ConvAuxError::ConversationNotStarted(_)
        | ConvAuxError::FileBusy
        | ConvAuxError::AgyUnavailable(_)
        | ConvAuxError::SnapshotUnavailable(_) => true,
        ConvAuxError::Io(io_err) => io_err.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    }
}

fn grok_session_file(pane_id: &str, host: &mut dyn RecordCardsHost) -> Result<Option<String>> {
    match host.pane_transcript(pane_id) {
        Ok(NativeTranscript::File { source, path }) if source == "grok-transcript" => {
            return Ok(Some(path));
        }
        Ok(_) => {}
        Err(ConvAuxError::ConversationUnavailable(_))
        | Err(ConvAuxError::ConversationNotStarted(_)) => {}
        Err(err) => return Err(err),
    }
    host.grok_held_transcript(pane_id)
}

/// Reads the open record request for `pane_id` and `agent`.
///
/// Returns `None` if `agent` has no record source, no session was found, or the record could not be read;
/// `Some(None)` if the record was read cleanly and holds no open request;
/// `Some(Some(req))` if the record holds an open request.
pub fn read_record(
    pane_id: &str,
    agent: &str,
    host: &mut dyn RecordCardsHost,
) -> Option<Option<RecordRequest>> {
    let result: Result<Option<Option<RecordRequest>>> = match agent {
        "grok" => grok_session_file(pane_id, host).and_then(|opt_path| match opt_path {
            None => Ok(None),
            Some(path) => {
                let tail = host.record_tail(&path)?;
                Ok(Some(within(&path, GROK_RECORD.pending_text(&tail))))
            }
        }),
        "agy" => host.pane_transcript(pane_id).and_then(|found| match found {
            NativeTranscript::Agy { path } => {
                let steps = host.agy_pending_steps(&path)?;
                Ok(Some(within(&path, AGY_RECORD.pending_steps(&steps))))
            }
            _ => Ok(None),
        }),
        "copilot" => host.pane_transcript(pane_id).and_then(|found| match found {
            NativeTranscript::File { source, path } if source == "copilot-transcript" => {
                let tail = host.record_tail(&path)?;
                Ok(Some(within(&path, COPILOT_REC.pending(&tail))))
            }
            _ => Ok(None),
        }),
        "copilot-question" => host.pane_transcript(pane_id).and_then(|found| match found {
            NativeTranscript::File { source, path } if source == "copilot-transcript" => {
                let tail = host.record_tail(&path)?;
                Ok(Some(within(&path, COPILOT_ASK_REC.pending(&tail))))
            }
            _ => Ok(None),
        }),
        "muse" => host.pane_transcript(pane_id).and_then(|found| match found {
            NativeTranscript::File { source, path } if source == "muse-transcript" => {
                let tail = host.record_tail(&path)?;
                Ok(Some(within(&path, MUSE_RECORD.pending_text(&tail))))
            }
            _ => Ok(None),
        }),
        _ => return None,
    };

    match result {
        Ok(inner) => inner,
        Err(err) => {
            let _ = is_transient_record_error(&err);
            None
        }
    }
}

/// Returns the open record request for `pane_id` and `agent`, or `None` when none is proved.
pub fn record_request(
    pane_id: &str,
    agent: &str,
    host: &mut dyn RecordCardsHost,
) -> Option<RecordRequest> {
    read_record(pane_id, agent, host).flatten()
}

/// Checks whether request `id` is closed, still open, or unreadable within `settle_ms`.
///
/// Uses injectable `now_ms`, `sleep_ms`, and `read` callbacks for deterministic, zero-I/O execution.
pub fn record_settled<R, C, S>(
    pane_id: &str,
    agent: &str,
    id: &str,
    settle_ms: u64,
    mut read: R,
    mut now_ms: C,
    mut sleep_ms: S,
) -> RecordOutcome
where
    R: FnMut(&str, &str) -> Option<Option<RecordRequest>>,
    C: FnMut() -> u64,
    S: FnMut(u64),
{
    let deadline = now_ms().saturating_add(settle_ms);
    loop {
        let Some(request) = read(pane_id, agent) else {
            return RecordOutcome::Unread;
        };
        if now_ms() > deadline {
            return RecordOutcome::Unread;
        }
        if request.as_ref().map(|r| r.id.as_str()) != Some(id) {
            return RecordOutcome::Closed;
        }
        if now_ms().saturating_add(LOOK_MS) > deadline {
            return RecordOutcome::Open;
        }
        sleep_ms(LOOK_MS);
    }
}

/// Augments a fallback generic card with the exact command held in the agent's record,
/// or returns `None` when the screen dialog indicates the command was cut.
pub fn with_agent_record(
    pane_id: &str,
    agent: &str,
    parsed: &ParsedPrompt,
    card: &InteractivePrompt,
    screen: &str,
    host: &mut dyn RecordCardsHost,
) -> Option<InteractivePrompt> {
    let Some(shape) = record_for(agent) else {
        return Some(card.clone());
    };
    if !parsed.responder.starts_with("fallback") {
        return Some(card.clone());
    }
    if command_cut(screen, &shape) {
        return None;
    }
    let req = record_request(pane_id, agent, host);
    let shown = with_record(parsed, req.as_ref(), screen, &shape);
    if shown.prompt == parsed.prompt && shown.record == parsed.record {
        Some(card.clone())
    } else {
        Some(public_prompt(&shown))
    }
}
