//! Port of `server/acp/questions.ts`.
//!
//! Directly re-exports [`ovis_core_connections::acp::questions`] and adds a synchronous
//! [`respond_with`] helper matching `KeeperQuestions.respond` in TypeScript.

pub use ovis_acp_protocol::answers::AnswerOutcome;
pub use ovis_core_connections::acp::messages::Row;
pub use ovis_core_connections::acp::questions::{
    CurrentQuestion, KeeperQuestions, QUESTION_WINDOW_MS, QuestionInput, QuestionOutcome,
    QuestionReply, QuestionResponseStep,
};
use serde::{Deserialize, Serialize};

/// Result of attempting to answer a question (`"answered" | "changed" | "invalid"` in TS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionRespondResult {
    Answered,
    Changed,
    Invalid,
}

/// Validates and responds to the current question in `questions`, invoking `send` when the final
/// step (or cancel) needs to be dispatched to the keeper (`KeeperQuestions.respond` in TS).
pub fn respond_with<F>(
    questions: &mut KeeperQuestions,
    receipt: &str,
    parent_mode: Option<&str>,
    input: &QuestionInput,
    now_ms: i64,
    send: F,
) -> QuestionRespondResult
where
    F: FnOnce(&str, &QuestionReply, Option<&str>) -> AnswerOutcome,
{
    match questions.prepare_response(receipt, parent_mode, input, now_ms) {
        QuestionResponseStep::Changed => QuestionRespondResult::Changed,
        QuestionResponseStep::Invalid => QuestionRespondResult::Invalid,
        QuestionResponseStep::Advanced => QuestionRespondResult::Answered,
        QuestionResponseStep::Dispatch {
            keeper_id,
            reply,
            expected_mode,
        } => {
            if send(&keeper_id, &reply, expected_mode.as_deref()) == AnswerOutcome::Won {
                QuestionRespondResult::Answered
            } else {
                QuestionRespondResult::Changed
            }
        }
    }
}
