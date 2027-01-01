#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod copilot;
pub mod copilot_store;
pub mod dialogs;
pub mod error;
pub mod hmac;

pub use copilot::{
    ASSET_RECORD_MAX, COPILOT_IMAGE_REF_PATTERN, CopilotImage, CopilotPicture,
    CopilotRecord as CopilotTranscriptRecord, RECORD_MAX, copilot_image, copilot_image_ref_re,
    copilot_offset_output, copilot_output, copilot_prompt_opens, copilot_prompt_pictures,
    copilot_records, copilot_root_record, copilot_set_aside, parse_copilot_transcript,
};
pub use copilot_store::{
    ForegroundLogStore, HandoffProcess, LinuxProcessOwnerHost, ProcessResolution, ProcessSession,
    ProcessSessionMode, UnwrittenSession, copilot_api_transcript, copilot_explicit_resume,
    copilot_handoff_session, copilot_process_session, copilot_terminal_owner,
    copilot_transcript_file, copilot_unwritten_session, forget_copilot_store_state, held_sessions,
    open_copilot_file, read_copilot_process_session, read_copilot_process_session_with,
};
pub use dialogs::copilot_question::{
    copilot_other_editor, copilot_question, copilot_question_command, readers,
};
pub use dialogs::copilot_record::{
    CopilotAskRecord, CopilotRecord, copilot_ask_record, copilot_record,
};
pub use error::CopilotReaderError;
