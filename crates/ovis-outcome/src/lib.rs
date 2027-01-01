#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod outcome;
pub mod protocol;
pub mod time;

pub use outcome::{
    CommandInvocation, CommandReservations, CommandSend, CommandTranscriptRecord, ExternalEvidence,
    ExternalEvidenceKind, ObservedDialog, OutcomeObservation, PI_EVIDENCE_TYPES,
    RESULT_RESERVATION_CAP, SettledScreen, TranscriptEvidence, TranscriptInput, WINDOW_MS,
    command_invocations, command_outcome, command_transcript_records, dialog_settling_screen,
    owns_command_dialog, reserve_result_echoes,
};
pub use ovis_dialogs_core::shared::{SkillSyntax, default_skill_syntax, skill_syntax};
pub use protocol::{
    CommandEvidenceKind, CommandForm, CommandFormMatch, CommandInteraction, CommandOutcome,
    CommandOutcomeEvidence, CommandOutcomeState, CommandProvenance, CommandProvenanceTransport,
    CommandSource, CommandTrigger, CommandVisibility, SkillOrigin, SlashCommand,
};
pub use time::{format_iso_date, parse_iso_date};
